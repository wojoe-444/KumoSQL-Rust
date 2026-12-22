//! The column types a `USING` join rests on.
//!
//! `USING (k)` reads as `ON l.k = r.k` only when both sides hold one type: otherwise the merged
//! column is their supertype, not `l.k`. Where the schema declares both sides, equal types
//! discharge that premise and unequal ones leave the query unmodeled. Where it does not, the
//! premise is recorded with the columns it is about.

use super::*;
use crate::schema::{base_type, using_type_fact};

/// One base-table column a `USING` side reads, with its declared type.
#[derive(Debug, Clone)]
struct Origin {
    table: String,
    column: String,
    ty: Option<String>,
}

/// What a source's column is read from.
enum Traced {
    /// The source certainly has no such column.
    Absent,
    /// The base-table columns it passes through.
    Columns(Vec<Origin>),
    /// The same, for a table whose columns are not declared.
    Maybe(Vec<Origin>),
    /// A computed value, or a source that is not followed.
    Unknown,
}

impl Traced {
    fn origins(self) -> Option<Vec<Origin>> {
        match self {
            Traced::Columns(origins) | Traced::Maybe(origins) => Some(origins),
            Traced::Absent | Traced::Unknown => None,
        }
    }
}

const MAX_DEPTH: usize = 32;

impl Canon<'_> {
    /// The premises `USING (column)` rests on, joining `left` (a column, or the `COALESCE` an
    /// earlier `FULL JOIN` merged) to `right`.
    pub(super) fn using_premises(
        &self,
        column: &str,
        left: &Expr,
        right: &Expr,
    ) -> CResult<Vec<String>> {
        let left = self.trace_expr(left, &[], 0).origins();
        let right = self.trace_expr(right, &[], 0).origins();
        let mut types: Vec<&str> = Vec::new();
        let mut all_typed = left.is_some() && right.is_some();
        for origin in left.iter().chain(right.iter()).flatten() {
            match &origin.ty {
                Some(ty) if !types.contains(&ty.as_str()) => types.push(ty),
                Some(_) => {}
                None => all_typed = false,
            }
        }
        if types.len() > 1 {
            return unsupported(format!(
                "USING ({column}) joins columns declared {}: the merged column is not the left one",
                types.join(" and ")
            ));
        }
        if all_typed {
            return Ok(left
                .iter()
                .chain(right.iter())
                .flatten()
                .filter_map(|o| {
                    let ty = o.ty.as_deref()?;
                    Some(using_type_fact(&format!("{}.{}", o.table, o.column), ty))
                })
                .collect());
        }
        let side = |origins: &Option<Vec<Origin>>, name: &str| match origins {
            Some(origins) => origins
                .iter()
                .map(|o| format!("{}.{}", o.table, o.column))
                .collect::<Vec<_>>()
                .join(", "),
            None => format!("[{name} side: not a table column]"),
        };
        Ok(vec![format!(
            "{USING_ASSUMPTION}: {column} ({}, {})",
            side(&left, "left"),
            side(&right, "right")
        )])
    }

    /// Where a resolved expression reads from. `sources` are the aliases a bare name can be of.
    fn trace_expr(&self, expr: &Expr, sources: &[String], depth: usize) -> Traced {
        let expr = expr.unnested();
        if let Some(parts) = column_parts(expr) {
            return match parts.as_slice() {
                [alias, column] if self.aliases.contains_key(alias.as_str()) => {
                    self.trace(alias, &column.to_lowercase(), depth)
                }
                [column] if sources.len() == 1 => {
                    self.trace(&sources[0], &column.to_lowercase(), depth)
                }
                _ => Traced::Unknown,
            };
        }
        match expr {
            Expr::Function(f) if f.upper_name() == "COALESCE" => {
                let mut origins = Vec::new();
                for arg in &f.args {
                    let FunctionArg::Expr(arg) = arg else {
                        return Traced::Unknown;
                    };
                    match self.trace_expr(arg, sources, depth).origins() {
                        Some(found) => origins.extend(found),
                        None => return Traced::Unknown,
                    }
                }
                Traced::Columns(origins)
            }
            _ => Traced::Unknown,
        }
    }

    fn trace(&self, alias: &str, column: &str, depth: usize) -> Traced {
        if depth > MAX_DEPTH {
            return Traced::Unknown;
        }
        if let Some(table) = self.aliases.get(alias).and_then(|a| a.table.as_ref()) {
            let declared = self.opts.schema.and_then(|s| s.tables.get(table));
            let ty = declared
                .and_then(|t| t.type_of(column))
                .filter(|ty| !ty.trim().is_empty())
                .map(|ty| {
                    base_type(ty)
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                });
            let origin = vec![Origin {
                table: table.clone(),
                column: column.to_string(),
                ty,
            }];
            return match declared.filter(|t| !t.columns.is_empty()) {
                Some(t) if t.columns.iter().any(|c| c.eq_ignore_ascii_case(column)) => {
                    Traced::Columns(origin)
                }
                Some(_) => Traced::Absent,
                None => Traced::Maybe(origin),
            };
        }
        match self.derived.get(alias) {
            Some(query) => self.trace_query(query, column, depth + 1),
            None => Traced::Unknown,
        }
    }

    fn trace_query(&self, query: &Query, column: &str, depth: usize) -> Traced {
        if depth > MAX_DEPTH || !query.pipes.is_empty() {
            return Traced::Unknown;
        }
        let select = match &query.body {
            SetExpr::Query(inner) => return self.trace_query(inner, column, depth + 1),
            SetExpr::Select(select) => select,
            _ => return Traced::Unknown,
        };
        // `SELECT AS STRUCT` and `AS VALUE` name their columns differently.
        if select.select_as.is_some() {
            return Traced::Unknown;
        }
        let mut sources = Vec::new();
        for twj in &select.from {
            if !collect_aliases(twj, &mut sources) {
                return Traced::Unknown;
            }
        }
        let mut named = select.projection.iter().filter_map(|item| match item {
            SelectItem::Expr { expr, .. }
                if item
                    .output_name()
                    .is_some_and(|n| n.eq_ignore_ascii_case(column)) =>
            {
                Some(expr)
            }
            _ => None,
        });
        if let Some(expr) = named.next() {
            return match named.next() {
                Some(_) => Traced::Unknown,
                None => self.trace_expr(expr, &sources, depth + 1),
            };
        }
        let mut found = Traced::Absent;
        for item in &select.projection {
            let (options, candidates) = match item {
                SelectItem::Expr { .. } => continue,
                SelectItem::Wildcard(options) => (options, sources.clone()),
                SelectItem::QualifiedWildcard { qualifier, options } => {
                    match column_parts(qualifier).as_deref() {
                        Some([alias]) => (options, vec![alias.clone()]),
                        _ => return Traced::Unknown,
                    }
                }
            };
            if options
                .except
                .iter()
                .any(|e| e.value.eq_ignore_ascii_case(column))
            {
                continue;
            }
            if options.replace.iter().any(|r| {
                r.alias
                    .as_ref()
                    .is_some_and(|a| a.value.eq_ignore_ascii_case(column))
            }) {
                return Traced::Unknown;
            }
            for alias in &candidates {
                let next = self.trace(alias, column, depth + 1);
                found = match (found, next) {
                    (found, Traced::Absent) => found,
                    (Traced::Absent, next @ Traced::Columns(_)) => next,
                    (Traced::Absent, next) if candidates.len() == 1 => next,
                    // two sources may both have it: which one is read is not certain
                    _ => return Traced::Unknown,
                };
            }
        }
        found
    }
}

/// The aliases of the tables and subqueries a `FROM` item reads; false for any other item.
fn collect_aliases(twj: &TableWithJoins, out: &mut Vec<String>) -> bool {
    std::iter::once(&twj.relation)
        .chain(twj.joins.iter().map(|j| &j.relation))
        .all(|factor| match factor {
            TableFactor::Table { alias, .. } | TableFactor::Derived { alias, .. } => {
                alias.as_ref().is_some_and(|a| {
                    out.push(a.value.clone());
                    true
                })
            }
            TableFactor::NestedJoin { table, .. } => collect_aliases(table, out),
            _ => false,
        })
}
