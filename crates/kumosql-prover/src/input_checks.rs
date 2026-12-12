use kumosql_sql::ast::*;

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
    let TableFactor::Derived { subquery, .. } = &t.relation else {
        return None;
    };
    if !t.joins.is_empty() || !subquery.pipes.is_empty() || parts.len() != 1 {
        return None;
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

// An ordered input can be flattened by bag normalization. Without a type
// we cannot assume that changing reduction order is exact.
fn ordered_input(s: &Select) -> bool {
    s.from
        .iter()
        .flat_map(|t| std::iter::once(&t.relation).chain(t.joins.iter().map(|j| &j.relation)))
        .any(
            |f| matches!(f, TableFactor::Derived { subquery, .. } if !subquery.order_by.is_empty()),
        )
}

#[derive(Default)]
struct Scan<'a> {
    schema: Option<&'a ProverSchema>,
    visible: Vec<String>,
    invalid_set: bool,
    missing: bool,
    unstable: bool,
}

impl Visitor for Scan<'_> {
    fn visit_query(&mut self, q: &Query) {
        self.invalid_set |= invalid_set(&q.body);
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

    fn visit_select(&mut self, s: &Select) {
        let is_cte = |name: &str| {
            self.visible
                .iter()
                .any(|cte| cte.eq_ignore_ascii_case(name))
        };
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
                if let Expr::Function(f) = node {
                    if matches!(f.upper_name().as_str(), "SUM" | "AVG") {
                        if let Some(FunctionArg::Expr(arg)) = f.args.first() {
                            let ty = column_type(s, arg, self.schema, &is_cte);
                            self.unstable |= ty.as_deref() == Some("FLOAT64")
                                || (ty.is_none() && ordered_input(s));
                        }
                    }
                }
                true
            });
        }
    }
}

pub(super) fn check(q: &Query, schema: Option<&ProverSchema>, side: &str) -> Result<(), String> {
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
    if scan.unstable {
        return Err("aggregation order may affect a floating-point result".into());
    }
    Ok(())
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
