//! Aggregated variants that differ in their filters or HAVING.
//!
//! The shared model groups by the variants' keys and also by every column their own filters read.
//! A caller whose filters fix each of those extra columns to one value (`status = 'paid'`, or
//! `status IS NULL` when its aggregates cannot be combined) reads one shared row per group, so it
//! only filters. Any other caller filters and combines the finer groups again: SUM of SUM and of COUNT, MIN of MIN, MAX of MAX, and AVG
//! from a sum and a count. A group with no row left disappears, as it does in the variant, and a
//! variant without GROUP BY still returns its one row, with 0 (not NULL) for a count.
//! HAVING moves to the callers, over the combined groups.

use std::collections::BTreeSet;

use kumosql_pipeline::sqlutil::{has_aggregate, is_aggregate_call};
use kumosql_sql::ast::*;
use kumosql_sql::expr_walk::{expr_any, visit_expr_mut_top_down, TopDown};

use super::{has_subquery, literal_choice, text, PlanRefusal};

/// What a caller that sums finer groups rests on when its proof does not go through.
const SUM_NOTE: &str = "the caller adds up finer groups: exact for INT64 and NUMERIC sums, but a \
                        FLOAT64 sum added in another order can differ in its last digits";
const AVG_NOTE: &str = "AVG is rebuilt from a sum and a count, so its last digits can differ from \
                        AVG computed directly";

/// A column the shared model must return for one variant.
pub(super) struct Part {
    /// The name it would take.
    pub name: String,
    pub expr: Expr,
    /// Read only by HAVING: it takes the name of a returned column with the same expression.
    pub having: bool,
}

/// One variant's caller, written over placeholders for the shared model's columns.
#[derive(Default)]
pub(super) struct Regrouped {
    pub parts: Vec<Part>,
    /// The caller's columns: expression over placeholders, output name.
    pub outputs: Vec<(Expr, String)>,
    /// Placeholders the caller groups by (none when it reads one shared row per group).
    pub group_by: Vec<Expr>,
    /// HAVING over the combined groups.
    pub having: Option<Expr>,
    /// HAVING of a caller that reads one shared row per group: a filter on that row.
    pub filter: Option<Expr>,
    pub notes: BTreeSet<&'static str>,
}

/// The placeholder of the caller's `n`th [`Part`].
pub(super) fn part_name(n: usize) -> String {
    format!("__kumosql_part{n}")
}

/// The placeholder of the `n`th GROUP BY key.
pub(super) fn key_name(n: usize) -> String {
    format!("__kumosql_key{n}")
}

/// The GROUP BY keys (none for a single group).
pub(super) fn keys(s: &Select) -> Result<Vec<Expr>, PlanRefusal> {
    match &s.group_by {
        None => Ok(Vec::new()),
        Some(GroupBy::Items(items)) => items
            .iter()
            .map(|i| match i {
                GroupByItem::Expr(e) if !has_aggregate(e) && !has_subquery(e) => Ok(e.clone()),
                _ => Err(PlanRefusal::NotReaggregable),
            })
            .collect(),
        Some(GroupBy::All) => Err(PlanRefusal::NotReaggregable),
    }
}

/// The column references `filters` fix to one value.
pub(super) struct Pinned {
    /// By `col = literal`.
    pub values: BTreeSet<String>,
    /// By `col IS NULL`.
    pub nulls: BTreeSet<String>,
}

pub(super) fn pinned(filters: &[Expr]) -> Pinned {
    Pinned {
        values: filters
            .iter()
            .filter_map(|f| literal_choice(f.unnested()))
            .filter(|(_, values)| values.len() == 1)
            .map(|(column, _)| column)
            .collect(),
        nulls: filters
            .iter()
            .filter_map(|f| match f.unnested() {
                Expr::IsNull {
                    expr,
                    negated: false,
                } => Some(text(expr)),
                _ => None,
            })
            .collect(),
    }
}

fn reads_columns(e: &Expr) -> bool {
    expr_any(e, false, |x| {
        matches!(x, Expr::Identifier(_) | Expr::CompoundIdentifier(_))
    })
}

struct Rewrite<'a> {
    keys: &'a [String],
    /// One group over all rows: an empty input still returns a row.
    global: bool,
    /// Read one shared row per group instead of combining several.
    single_row: bool,
    /// Parts added from here on are read only by HAVING.
    in_having: bool,
    out: Regrouped,
}

impl Rewrite<'_> {
    fn part(&mut self, name: String, expr: Expr) -> Expr {
        let n = self.out.parts.len();
        let having = self.in_having;
        self.out.parts.push(Part { name, expr, having });
        Expr::ident(&part_name(n))
    }

    fn key(&self, e: &Expr) -> Option<Expr> {
        let printed = text(e);
        self.keys
            .iter()
            .position(|k| *k == printed)
            .map(|n| Expr::ident(&key_name(n)))
    }

    /// An aggregate call, combined again from the shared model's finer groups.
    fn combine(&mut self, call: &Expr, name: &str, whole: bool) -> Result<Expr, PlanRefusal> {
        let Expr::Function(f) = call else {
            return Err(PlanRefusal::NotReaggregable);
        };
        let named = |suffix: &str| {
            if whole {
                name.to_string()
            } else {
                format!("{name}_{suffix}")
            }
        };
        if self.single_row {
            return Ok(self.part(named("value"), call.clone()));
        }
        let plain = f.name.0.len() == 1
            && f.over.is_none()
            && f.order_by.is_empty()
            && f.limit.is_none()
            && f.having.is_none()
            && f.null_treatment.is_none();
        if !plain {
            return Err(PlanRefusal::NotReaggregable);
        }
        let function = f.upper_name();
        let apply =
            |name: &str, args: Vec<Expr>| Expr::Function(Box::new(Function::new(name, args)));
        match function.as_str() {
            // the same value whether or not the rows are deduplicated first
            "MIN" | "MAX" | "LOGICAL_AND" | "LOGICAL_OR" => {
                let part = self.part(named(&function.to_lowercase()), call.clone());
                Ok(apply(&function, vec![part]))
            }
            _ if f.distinct => Err(PlanRefusal::NotReaggregable),
            "SUM" => {
                self.out.notes.insert(SUM_NOTE);
                let part = self.part(named("sum"), call.clone());
                Ok(apply("SUM", vec![part]))
            }
            "COUNT" | "COUNTIF" => {
                let part = self.part(named("count"), call.clone());
                let sum = apply("SUM", vec![part]);
                Ok(if self.global {
                    apply(
                        "COALESCE",
                        vec![sum, Expr::Literal(Literal::Int("0".into()))],
                    )
                } else {
                    sum
                })
            }
            "AVG" => {
                let [argument] = f.args.as_slice() else {
                    return Err(PlanRefusal::NotReaggregable);
                };
                self.out.notes.insert(AVG_NOTE);
                let of = |name: &str| {
                    let mut other = f.clone();
                    other.name = ObjectName::new([name]);
                    other.args = vec![argument.clone()];
                    Expr::Function(other)
                };
                let sum = self.part(format!("{name}_sum"), of("SUM"));
                let count = self.part(format!("{name}_count"), of("COUNT"));
                Ok(apply(
                    "SAFE_DIVIDE",
                    vec![apply("SUM", vec![sum]), apply("SUM", vec![count])],
                ))
            }
            _ => Err(PlanRefusal::NotReaggregable),
        }
    }

    /// `e` with its aggregates combined and its keys read from the shared model.
    fn expr(&mut self, e: &Expr, name: &str) -> Result<Expr, PlanRefusal> {
        let mut out = e.clone();
        let whole = matches!(e, Expr::Function(f) if is_aggregate_call(f));
        let mut refused = None;
        let _ = visit_expr_mut_top_down::<()>(&mut out, false, &mut |x| {
            if let Some(key) = self.key(x) {
                *x = key;
                return TopDown::Skip;
            }
            match x {
                Expr::Function(f) if is_aggregate_call(f) => {
                    match self.combine(&x.clone(), name, whole) {
                        Ok(combined) => *x = combined,
                        Err(refusal) => refused = Some(refusal),
                    }
                    TopDown::Skip
                }
                Expr::Identifier(_)
                | Expr::CompoundIdentifier(_)
                | Expr::Subquery(_)
                | Expr::Exists(_)
                | Expr::ArraySubquery(_)
                | Expr::InSubquery { .. } => {
                    refused = Some(PlanRefusal::NotReaggregable);
                    TopDown::Skip
                }
                _ => TopDown::Descend,
            }
        });
        match refused {
            Some(refusal) => Err(refusal),
            None => Ok(out),
        }
    }
}

/// HAVING with the names of aggregated columns replaced by their expressions.
fn having_of(s: &Select) -> Option<Expr> {
    let mut having = s.having.clone()?;
    let _ = visit_expr_mut_top_down::<()>(&mut having, false, &mut |x| {
        let Expr::Identifier(i) = x else {
            return TopDown::Descend;
        };
        let named = s.projection.iter().find_map(|item| match item {
            SelectItem::Expr { expr, .. }
                if has_aggregate(expr)
                    && item
                        .output_name()
                        .is_some_and(|n| n.eq_ignore_ascii_case(&i.value)) =>
            {
                Some(expr.clone())
            }
            _ => None,
        });
        if let Some(expr) = named {
            *x = match expr {
                call @ Expr::Function(_) => call,
                other => Expr::Nested(Box::new(other)),
            };
        }
        TopDown::Skip
    });
    Some(having)
}

/// The caller of the aggregated variant `s`, given the printed keys and whether its filters fix
/// every extra group column (`single_row`).
pub(super) fn variant(
    s: &Select,
    keys: &[String],
    single_row: bool,
) -> Result<Regrouped, PlanRefusal> {
    let mut rewrite = Rewrite {
        keys,
        global: keys.is_empty(),
        single_row,
        in_having: false,
        out: Regrouped::default(),
    };
    for item in &s.projection {
        let SelectItem::Expr { expr, .. } = item else {
            return Err(PlanRefusal::UnnamedColumn);
        };
        let Some(name) = item.output_name().filter(|n| !n.is_empty()) else {
            return Err(PlanRefusal::UnnamedColumn);
        };
        let aggregated = has_aggregate(expr);
        let output = if aggregated && !single_row {
            rewrite.expr(expr, &name)?
        } else if !aggregated && !reads_columns(expr) && !has_subquery(expr) {
            // a constant needs no shared column
            expr.clone()
        } else {
            if keys.is_empty() && !aggregated {
                return Err(PlanRefusal::NotReaggregable);
            }
            let part = rewrite.part(name.clone(), expr.clone());
            if !aggregated && !single_row {
                rewrite.out.group_by.push(part.clone());
            }
            part
        };
        rewrite.out.outputs.push((output, name));
    }
    rewrite.in_having = true;
    let having = match having_of(s) {
        Some(h) => Some(rewrite.expr(&h, "having")?),
        None => None,
    };
    if single_row {
        rewrite.out.filter = having;
    } else {
        rewrite.out.having = having;
        for n in 0..keys.len() {
            rewrite.out.group_by.push(Expr::ident(&key_name(n)));
        }
    }
    Ok(rewrite.out)
}
