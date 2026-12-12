use kumosql_sql::ast::*;

use crate::exact::{class_of, Class};
use crate::schema::{ProverSchema, TableSchema};

// The shared parser accepts other dialects too. Check before normalization can
// erase the difference between implicit and explicit DISTINCT.
fn invalid_set(body: &SetExpr) -> bool {
    let SetExpr::SetOperation {
        op,
        quantifier,
        left,
        right,
        ..
    } = body
    else {
        return false;
    };
    matches!(quantifier, SetQuantifier::None)
        || (*op != SetOperator::Union && *quantifier == SetQuantifier::All)
        || invalid_set(left)
        || invalid_set(right)
}

// Only resolve direct base-table reads. A derived column, a field path or
// an incomplete table declaration is not evidence of a missing column.
fn source<'a>(
    s: &Select,
    parts: &[&str],
    schema: Option<&'a ProverSchema>,
    is_cte: &dyn Fn(&str) -> bool,
) -> Option<&'a TableSchema> {
    let schema = schema?;
    let mut factors = s
        .from
        .iter()
        .flat_map(|t| std::iter::once(&t.relation).chain(t.joins.iter().map(|j| &j.relation)));
    let factor = match parts {
        [_] => {
            let first = factors.next()?;
            if factors.next().is_some() {
                return None;
            }
            first
        }
        [qualifier, _] => factors.find(|f| match f {
            TableFactor::Table { name, alias, .. } => alias.as_ref().map_or_else(
                || name.base_name().eq_ignore_ascii_case(qualifier),
                |a| a.value.eq_ignore_ascii_case(qualifier),
            ),
            _ => false,
        })?,
        _ => return None,
    };
    let TableFactor::Table { name, .. } = factor else {
        return None;
    };
    let table = name.dotted();
    if !table.contains('.') && is_cte(&table) {
        return None;
    }
    schema.table(&table)
}

fn defines(q: &Query, name: &str) -> bool {
    q.with.as_ref().is_some_and(|with| {
        with.ctes
            .iter()
            .any(|cte| cte.name.value.eq_ignore_ascii_case(name))
    })
}

// Follow a simple projected column through an inline view. An ORDER BY
// alone does not make a declared integer SUM unsafe.
fn column_type(
    s: &Select,
    arg: &Expr,
    schema: Option<&ProverSchema>,
    is_cte: &dyn Fn(&str) -> bool,
) -> Option<String> {
    let schema = schema?;
    let parts = arg.unnested().column_parts()?;
    let column = parts.last()?;
    if let Some(table) = source(s, &parts, Some(schema), is_cte) {
        return table.base_type_of(column);
    }
    let [t] = s.from.as_slice() else { return None };
    let TableFactor::Derived {
        subquery, alias, ..
    } = &t.relation
    else {
        return None;
    };
    if !t.joins.is_empty() || !subquery.pipes.is_empty() {
        return None;
    }
    match parts.as_slice() {
        [_] => {}
        [q, _] if alias.as_ref()?.value.eq_ignore_ascii_case(q) => {}
        _ => return None,
    }
    let SetExpr::Select(inner) = &subquery.body else {
        return None;
    };
    let mut outputs = inner.projection.iter().filter(|item| {
        item.output_name()
            .is_some_and(|name| name.eq_ignore_ascii_case(column))
    });
    let SelectItem::Expr { expr, .. } = outputs.next()? else {
        return None;
    };
    if outputs.next().is_some() {
        return None;
    }
    column_type(inner, expr, Some(schema), &|name| {
        defines(subquery, name) || is_cte(name)
    })
}

/// Classify reductions in this scope only. A nested SELECT has its own inputs.
/// Keep unknown operands distinct from declared exact types even without a schema.
pub(super) fn reductions(
    s: &Select,
    schema: Option<&ProverSchema>,
    is_cte: &dyn Fn(&str) -> bool,
) -> Class {
    let mut class = Class::Exact;
    let column = |e: &Expr| match column_type(s, e, schema, is_cte).as_deref() {
        Some("INT64" | "NUMERIC" | "BIGNUMERIC") => Class::Exact,
        Some("FLOAT64") => Class::Reject,
        _ => Class::Assumed,
    };
    let projection = s.projection.iter().filter_map(|item| match item {
        SelectItem::Expr { expr, .. } => Some(expr),
        _ => None,
    });
    for expr in projection.chain(&s.having).chain(&s.qualify) {
        expr.walk_shallow(&mut |node| {
            if let Expr::Function(f) = node {
                if matches!(f.upper_name().as_str(), "SUM" | "AVG") {
                    if let Some(FunctionArg::Expr(arg)) = f.args.first() {
                        class = class.max(class_of(arg, &column));
                    }
                }
            }
            true
        });
    }
    class
}

#[derive(Default)]
struct Scan<'a> {
    schema: Option<&'a ProverSchema>,
    visible: Vec<String>,
    invalid_set: bool,
    missing: bool,
    non_exact: bool,
    unresolved: bool,
    seen_root: bool,
    sensitive_input: bool,
}

impl Visitor for Scan<'_> {
    fn visit_query(&mut self, q: &Query) {
        self.invalid_set |= invalid_set(&q.body);
        // Only nested orders and set operations can feed a reduction.
        // A final ORDER BY changes presentation, not the order of additions.
        if self.seen_root {
            self.sensitive_input |=
                !q.order_by.is_empty() || matches!(q.body, SetExpr::SetOperation { .. });
        }
        self.seen_root = true;
        // WITH RECURSIVE makes all names visible even in the first definition.
        if let Some(with) = &q.with {
            if with.recursive {
                self.visible
                    .extend(with.ctes.iter().map(|cte| cte.name.value.clone()));
            }
        }
    }

    fn leave_cte(&mut self, with: &With, cte: &Cte) {
        if !with.recursive {
            self.visible.push(cte.name.value.clone());
        }
    }

    fn leave_query(&mut self, q: &Query) {
        if let Some(with) = &q.with {
            self.visible.truncate(self.visible.len() - with.ctes.len());
        }
    }

    fn visit_table_factor(&mut self, factor: &TableFactor) {
        // A CTE or a computed projection may hide the type of its output.
        // Do not let such a wrapper re-enable a numeric or external fallback.
        let TableFactor::Table { name, .. } = factor else {
            return;
        };
        let table = name.dotted();
        if !table.contains('.') && self.visible.iter().any(|c| c.eq_ignore_ascii_case(&table)) {
            return;
        }
        if let Some(t) = self.schema.and_then(|schema| schema.table(&table)) {
            self.sensitive_input |= t
                .types
                .values()
                .any(|ty| crate::schema::base_type(ty) == "FLOAT64");
        }
    }

    fn visit_select(&mut self, s: &Select) {
        let is_cte = |name: &str| {
            self.visible
                .iter()
                .any(|cte| cte.eq_ignore_ascii_case(name))
        };
        match reductions(s, self.schema, &is_cte) {
            Class::Exact => {}
            Class::Assumed => self.unresolved = true,
            Class::Reject => self.non_exact = true,
        }
        for item in &s.projection {
            let SelectItem::Expr { expr, .. } = item else {
                continue;
            };
            expr.walk_shallow(&mut |node| {
                if let Some(parts) = node.column_parts() {
                    if let [_, column] = parts.as_slice() {
                        self.missing |= source(s, &parts, self.schema, &is_cte)
                            .and_then(|t| t.has_column(column))
                            == Some(false);
                    }
                }
                true
            });
        }
    }
}

/// Return whether only a structure-preserving proof can establish equivalence.
pub(super) fn check(q: &Query, schema: Option<&ProverSchema>, side: &str) -> Result<bool, String> {
    let mut scan = Scan {
        schema,
        ..Scan::default()
    };
    walk_query(q, &mut scan);
    if scan.invalid_set {
        return Err(format!(
            "the {side} query has a GoogleSQL parse error: invalid set operator quantifier"
        ));
    }
    if scan.missing {
        return Err(format!(
            "the {side} query references a column absent from its declared table"
        ));
    }
    Ok(scan.non_exact || (scan.unresolved && scan.sensitive_input))
}

// A spelling difference between two implicit labels may itself be a
// resolution error. Explicit aliases still establish a shape difference.
pub(super) fn unresolved_label(q: &Query, index: usize, schema: Option<&ProverSchema>) -> bool {
    let SetExpr::Select(s) = &q.body else {
        return false;
    };
    let Some(SelectItem::Expr { expr, alias: None }) = s.projection.get(index) else {
        return false;
    };
    let Some(parts) = expr.unnested().column_parts() else {
        return false;
    };
    source(s, &parts, schema, &|name| defines(q, name)).and_then(|t| t.has_column(parts.last()?))
        != Some(true)
}
