//! Diamond filter drift compared by meaning, for [`crate::untangle`].
//!
//! A diamond is a model that reads two branches of one shared ancestor. Each branch applies
//! row-dropping predicates to the ancestor's columns. [`classify_branches`] compares the two
//! conjunctions with the predicate prover (`kumosql_prover::logic`), not as text:
//!
//! * `equivalent`: each implies the other (proven). Alias, formatting and conjunct-order
//!   differences land here and produce no finding.
//! * `subset`: one implies the other and not the reverse (the narrower side is named).
//! * `disjoint`: no row satisfies both (proven).
//! * `conflicting`: the predicates overlap but neither implies the other.
//! * `undecided`: the prover could not decide, or a claimed example failed its check.
//!
//! Soundness: `equivalent` and the `holds` side of `subset` and `disjoint` are prover proofs.
//! The prover's failure answers are only candidate counterexamples, so `subset` and
//! `conflicting` are reported only when every needed example row was evaluated with
//! `kumosql_eval` and behaves as claimed. Otherwise the pair is `undecided`. An example is never
//! invented. The evaluation is local and offline.
//!
//! Branch filters are the model's `WHERE`, `HAVING`, `QUALIFY`, `EXISTS` and `IN (subquery)`
//! conjuncts along the branch, with table aliases removed. Where a branch passes through
//! several models, same-named columns are treated as the same term.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_eval::{evaluate, Database, EvalOptions, Value as EvalValue};
use kumosql_pipeline::sqlutil::{and_all, column_parts, columns_of};
use kumosql_prover::logic::{disjoint, implies};
use kumosql_prover::{PredicateFacts, RowAxiom};
use kumosql_sql::ast::{Expr, Literal};
use kumosql_sql::parse_expr;
use kumosql_sql::printer::expr_to_sql;
use serde::{Deserialize, Serialize};

/// How two branches' filters relate.
pub const RELATIONS: [&str; 5] = [
    "equivalent",
    "subset",
    "disjoint",
    "conflicting",
    "undecided",
];

/// A concrete row: column values (as SQL literals) one branch admits and the other drops.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriftExample {
    /// The branch model whose filters keep this row.
    pub admitted_by: String,
    /// The branch model whose filters drop it.
    pub dropped_by: String,
    /// Ancestor column -> value as a SQL literal (`NULL` for NULL).
    pub values: BTreeMap<String, String>,
}

/// One pair of branches whose filters are not equivalent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriftPair {
    pub first: String,
    pub second: String,
    /// `subset`, `disjoint`, `conflicting` or `undecided`.
    pub relation: String,
    /// For `subset`: the branch whose rows are all kept by the other.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub narrower: Option<String>,
    /// Predicates only the first branch applies (empty: it applies nothing extra).
    pub first_only: Vec<String>,
    /// Predicates only the second branch applies.
    pub second_only: Vec<String>,
    /// Checked example rows (`subset`: one, `conflicting`: one per direction).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub examples: Vec<DriftExample>,
    /// Why there is no example or no verdict, when that is so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// The drift found for one model and shared ancestor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiamondDrift {
    pub model: String,
    pub ancestor: String,
    /// Branch pairs of this model that meet at this ancestor and could be compared.
    pub branch_pairs: usize,
    /// Of those, pairs whose filters are not provably equivalent (the entries of `pairs`).
    pub drifted_pairs: usize,
    pub pairs: Vec<DriftPair>,
}

/// The verdict for one pair, before it is named.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Verdict {
    pub relation: &'static str,
    /// `true`: the first branch is the narrower one.
    pub first_narrower: bool,
    /// Rows the first branch admits and the second drops.
    pub first_not_second: Option<BTreeMap<String, String>>,
    /// Rows the second branch admits and the first drops.
    pub second_not_first: Option<BTreeMap<String, String>>,
    pub note: Option<String>,
}

impl Verdict {
    fn plain(relation: &'static str) -> Self {
        Verdict {
            relation,
            first_narrower: false,
            first_not_second: None,
            second_not_first: None,
            note: None,
        }
    }
    fn undecided(note: impl Into<String>) -> Self {
        Verdict {
            note: Some(note.into()),
            ..Verdict::plain("undecided")
        }
    }
}

/// Drop parentheses around a column or literal: the prover keys terms by their SQL text, so
/// `(status)` and `status` would otherwise be two terms.
fn unwrap_atoms(mut e: Expr) -> Expr {
    kumosql_pipeline::sqlutil::transform_bottom_up(&mut e, &mut |n| {
        if let Expr::Nested(inner) = n {
            if column_parts(inner.unnested()).is_some()
                || matches!(inner.unnested(), Expr::Literal(_))
            {
                *n = inner.unnested().clone();
            }
        }
    });
    e
}

/// Parse a branch's normalized conjuncts into one predicate (`TRUE` when there are none).
/// `None` when a conjunct is not parseable SQL (incremental markers, fallback text).
fn conjunction(conjuncts: &BTreeSet<String>) -> Option<Expr> {
    let mut parts = Vec::new();
    for c in conjuncts {
        parts.push(unwrap_atoms(parse_expr(c).ok()?));
    }
    Some(and_all(parts).unwrap_or_else(|| parse_expr("TRUE").expect("TRUE parses")))
}

/// What the prover may assume: nothing about the data. The always-true row condition only
/// switches on the prover's reading of equality with lowercase words (`status = 'paid'`), which
/// holds under any collation. Other string comparisons stay undecided.
fn drift_facts() -> PredicateFacts {
    PredicateFacts {
        row_axioms: vec![RowAxiom {
            label: None,
            scope: None,
            predicate: parse_expr("TRUE").expect("TRUE parses"),
            unknown_permitted: false,
            present_when: None,
        }],
        ..PredicateFacts::default()
    }
}

/// Compare two branches' normalized filter conjuncts.
pub(crate) fn classify_branches(first: &BTreeSet<String>, second: &BTreeSet<String>) -> Verdict {
    if first == second {
        return Verdict::plain("equivalent");
    }
    let (Some(a), Some(b)) = (conjunction(first), conjunction(second)) else {
        return Verdict::undecided("a filter could not be read as a plain predicate");
    };
    let facts = drift_facts();
    let a_in_b = implies(&a, &b, &facts).holds();
    let b_in_a = implies(&b, &a, &facts).holds();
    if a_in_b && b_in_a {
        return Verdict::plain("equivalent");
    }
    if disjoint(&a, &b, &facts).holds() {
        return Verdict::plain("disjoint");
    }
    let Some(scan) = scan_rows(&a, &b) else {
        return Verdict::undecided(
            "no example row could be built from the filters' literals, so no claim is made",
        );
    };
    match (a_in_b, b_in_a) {
        (true, false) => match scan.b_not_a {
            Some(row) => Verdict {
                first_narrower: true,
                second_not_first: Some(row),
                ..Verdict::plain("subset")
            },
            None => no_example(),
        },
        (false, true) => match scan.a_not_b {
            Some(row) => Verdict {
                first_narrower: false,
                first_not_second: Some(row),
                ..Verdict::plain("subset")
            },
            None => no_example(),
        },
        _ => match (scan.a_not_b, scan.b_not_a, scan.both) {
            (Some(x), Some(y), true) => Verdict {
                first_not_second: Some(x),
                second_not_first: Some(y),
                ..Verdict::plain("conflicting")
            },
            _ => no_example(),
        },
    }
}

fn no_example() -> Verdict {
    Verdict::undecided(
        "the prover could not relate the filters and no example row was found, so nothing is claimed",
    )
}

/// What the checked candidate rows showed.
struct Scan {
    /// A row the first filter keeps and the second drops.
    a_not_b: Option<BTreeMap<String, String>>,
    b_not_a: Option<BTreeMap<String, String>>,
    /// Some row both keep.
    both: bool,
}

/// A candidate value of a column: its SQL literal and a type tag (`num`, `str`, `bool`, `date`).
type Cand = (&'static str, String);

/// Candidate values per column, from the literals the filters compare the column with.
fn candidates(exprs: [&Expr; 2]) -> Option<BTreeMap<String, Vec<Cand>>> {
    let mut cols: BTreeMap<String, Vec<Cand>> = BTreeMap::new();
    for e in exprs {
        for c in columns_of(e) {
            let parts = column_parts(c)?;
            if parts.len() != 1 {
                return None;
            }
            cols.entry(parts[0].clone()).or_default();
        }
    }
    let add = |col: &Expr, lit: &Expr, cols: &mut BTreeMap<String, Vec<Cand>>| {
        let Some(parts) = column_parts(col.unnested()) else {
            return;
        };
        let Expr::Literal(l) = lit.unnested() else {
            return;
        };
        let Some(slot) = parts.first().and_then(|p| cols.get_mut(p)) else {
            return;
        };
        match l {
            Literal::Int(s) | Literal::Float(s) => {
                if let Ok(x) = s.parse::<f64>() {
                    for d in [-1.0, -0.5, 0.0, 0.5, 1.0] {
                        let v = x + d;
                        if (v - v.trunc()).abs() > 0.0 && matches!(l, Literal::Int(_)) {
                            continue;
                        }
                        slot.push(("num", format!("{v:?}")));
                    }
                }
            }
            Literal::String(s) => slot.push(("str", quote(&s.value))),
            Literal::Bool(b) => slot.push(("bool", b.to_string().to_uppercase())),
            Literal::Date(s) => slot.push(("date", format!("DATE '{s}'"))),
            _ => {}
        }
    };
    for e in exprs {
        kumosql_pipeline::sqlutil::walk(e, &mut |n| match n {
            Expr::BinaryOp { left, right, .. } => {
                add(left, right, &mut cols);
                add(right, left, &mut cols);
            }
            Expr::InList { expr, list, .. } => {
                for item in list {
                    add(expr, item, &mut cols);
                }
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                add(expr, low, &mut cols);
                add(expr, high, &mut cols);
            }
            Expr::Like { expr, pattern, .. } => {
                if let Expr::Literal(Literal::String(s)) = pattern.unnested() {
                    // A value the pattern matches: the pattern without wildcards.
                    let plain: String =
                        s.value.chars().filter(|c| *c != '%' && *c != '_').collect();
                    add(expr, &Expr::Literal(Literal::String(s.clone())), &mut cols);
                    if let Some(parts) = column_parts(expr.unnested()) {
                        if let Some(slot) = parts.first().and_then(|p| cols.get_mut(p)) {
                            slot.push(("str", quote(&plain)));
                        }
                    }
                }
            }
            _ => {}
        });
    }
    for list in cols.values_mut() {
        // One type per column; mixed types give no candidates (the column stays NULL-only).
        let tag = list.first().map(|c| c.0);
        if list.iter().any(|c| Some(c.0) != tag) {
            list.clear();
        }
        match tag {
            Some("str") => list.push(("str", "'other_value'".into())),
            Some("num") => list.push(("num", "0".into())),
            _ => {}
        }
        list.sort();
        list.dedup();
        list.insert(0, ("null", "NULL".into()));
    }
    Some(cols)
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// The most candidate rows evaluated for one pair of filters.
const MAX_ROWS: usize = 512;

/// Evaluate both filters on candidate rows built from their literals (one local query).
fn scan_rows(a: &Expr, b: &Expr) -> Option<Scan> {
    let cols = candidates([a, b])?;
    let names: Vec<&String> = cols.keys().collect();
    let total = cols
        .values()
        .try_fold(1usize, |acc, v| acc.checked_mul(v.len()))?;
    let n = total.min(MAX_ROWS);
    let mut rows: Vec<Vec<&Cand>> = Vec::new();
    for k in 0..n {
        // Spread a capped sample over the whole product, deterministically.
        let mut idx = if total <= MAX_ROWS {
            k
        } else {
            k * (total / MAX_ROWS)
        };
        let mut row = Vec::new();
        for name in &names {
            let list = &cols[*name];
            row.push(&list[idx % list.len()]);
            idx /= list.len();
        }
        rows.push(row);
    }
    let union: Vec<String> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let mut items = vec![format!("{i} AS idx")];
            items.extend(
                names
                    .iter()
                    .zip(row)
                    .map(|(name, c)| format!("{} AS `{name}`", c.1)),
            );
            format!("SELECT {}", items.join(", "))
        })
        .collect();
    let sql = format!(
        "SELECT idx, COALESCE({}, FALSE) AS a, COALESCE({}, FALSE) AS b FROM ({})",
        expr_to_sql(a),
        expr_to_sql(b),
        union.join(" UNION ALL ")
    );
    let result = evaluate(&sql, &Database::new(), &EvalOptions::default()).ok()?;
    let mut scan = Scan {
        a_not_b: None,
        b_not_a: None,
        both: false,
    };
    for out in &result.rows {
        let [EvalValue::Int64(i), EvalValue::Bool(x), EvalValue::Bool(y)] = out.as_slice() else {
            return None;
        };
        let row = rows.get(usize::try_from(*i).ok()?)?;
        let shown = || -> BTreeMap<String, String> {
            names
                .iter()
                .zip(row)
                .map(|(n, c)| ((*n).clone(), c.1.clone()))
                .collect()
        };
        match (*x, *y) {
            (true, false) if scan.a_not_b.is_none() => scan.a_not_b = Some(shown()),
            (false, true) if scan.b_not_a.is_none() => scan.b_not_a = Some(shown()),
            (true, true) => scan.both = true,
            _ => {}
        }
    }
    Some(scan)
}

/// Name a verdict's pair. `None` for an equivalent pair (no finding).
pub(crate) fn drift_pair(
    first: (&str, &BTreeSet<String>),
    second: (&str, &BTreeSet<String>),
    verdict: Verdict,
) -> Option<DriftPair> {
    if verdict.relation == "equivalent" {
        return None;
    }
    let only = |x: &BTreeSet<String>, y: &BTreeSet<String>| -> Vec<String> {
        x.difference(y).cloned().collect()
    };
    let mut examples = Vec::new();
    if let Some(values) = verdict.first_not_second {
        examples.push(DriftExample {
            admitted_by: first.0.to_string(),
            dropped_by: second.0.to_string(),
            values,
        });
    }
    if let Some(values) = verdict.second_not_first {
        examples.push(DriftExample {
            admitted_by: second.0.to_string(),
            dropped_by: first.0.to_string(),
            values,
        });
    }
    let narrower = (verdict.relation == "subset").then(|| {
        if verdict.first_narrower {
            first.0
        } else {
            second.0
        }
        .to_string()
    });
    Some(DriftPair {
        first: first.0.to_string(),
        second: second.0.to_string(),
        relation: verdict.relation.to_string(),
        narrower,
        first_only: only(first.1, second.1),
        second_only: only(second.1, first.1),
        examples,
        note: verdict.note,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn same_meaning_is_equivalent() {
        let v = classify_branches(
            &set(&["status = 'a'", "amount > 0"]),
            &set(&["0 < amount", "'a' = status"]),
        );
        assert_eq!(v.relation, "equivalent");
    }

    #[test]
    fn strict_subset_names_narrower_and_a_checked_example() {
        let v = classify_branches(&set(&["status IN ('a', 'b')"]), &set(&["status = 'a'"]));
        assert_eq!(v.relation, "subset");
        assert!(!v.first_narrower);
        let row = v.first_not_second.expect("example");
        assert_eq!(row.get("status").map(String::as_str), Some("'b'"));
    }

    #[test]
    fn unfiltered_against_filtered_is_subset() {
        let v = classify_branches(&set(&[]), &set(&["amount > 0"]));
        assert_eq!(v.relation, "subset");
        assert!(!v.first_narrower);
        assert!(v.first_not_second.is_some());
    }

    #[test]
    fn contradictory_filters_are_disjoint() {
        let v = classify_branches(&set(&["status = 'a'"]), &set(&["status = 'b'"]));
        assert_eq!(v.relation, "disjoint");
        assert!(v.first_not_second.is_none());
    }

    #[test]
    fn overlapping_ranges_conflict_with_two_examples() {
        let v = classify_branches(&set(&["amount > 5"]), &set(&["amount < 10"]));
        assert_eq!(v.relation, "conflicting");
        assert!(v.first_not_second.is_some() && v.second_not_first.is_some());
    }

    #[test]
    fn unreadable_filter_is_undecided() {
        let v = classify_branches(&set(&["[incremental] amount > 0"]), &set(&["amount > 0"]));
        assert_eq!(v.relation, "undecided");
        assert!(v.note.is_some());
    }

    #[test]
    fn opaque_predicates_are_not_claimed() {
        let v = classify_branches(&set(&["name LIKE 'a%'"]), &set(&["name LIKE 'b%'"]));
        assert_ne!(v.relation, "equivalent");
        assert_ne!(v.relation, "subset");
    }
}
