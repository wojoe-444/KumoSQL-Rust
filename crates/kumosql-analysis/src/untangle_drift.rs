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

use std::collections::{BTreeMap, BTreeSet, HashMap};

use kumosql_eval::{
    datetime, evaluate_query, Database, EvalOptions, EvalType, Table, Value as EvalValue,
};
use kumosql_pipeline::sqlutil::{and_all, column_parts, columns_of};
use kumosql_prover::logic::{disjoint, implies};
use kumosql_prover::{PredicateFacts, RowAxiom};
use kumosql_sql::ast::{
    Expr, Ident, Literal, ObjectName, Query, Select, SelectItem, SetExpr, TableWithJoins,
};
use kumosql_sql::parse_expr;
use kumosql_sql::quote_string_literal;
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
    Some(and_all(parts).unwrap_or(Expr::Literal(Literal::Bool(true))))
}

/// What the prover may assume: nothing about the data. The always-true row condition only
/// switches on the prover's reading of equality with lowercase words (`status = 'paid'`), which
/// holds under any collation. Other string comparisons stay undecided.
fn drift_facts() -> &'static PredicateFacts {
    static FACTS: std::sync::OnceLock<PredicateFacts> = std::sync::OnceLock::new();
    FACTS.get_or_init(|| PredicateFacts {
        row_axioms: vec![RowAxiom {
            label: None,
            scope: None,
            predicate: parse_expr("TRUE").expect("TRUE parses"),
            unknown_permitted: false,
            present_when: None,
        }],
        ..PredicateFacts::default()
    })
}

impl Verdict {
    /// The same verdict seen from the other side: the branches swap places.
    fn swapped(&self) -> Verdict {
        Verdict {
            relation: self.relation,
            first_narrower: self.relation == "subset" && !self.first_narrower,
            first_not_second: self.second_not_first.clone(),
            second_not_first: self.first_not_second.clone(),
            note: self.note.clone(),
        }
    }
}

/// Verdicts already reached in one scoring run, so a pair of filter sets is never proven twice.
///
/// Diamonds that share an ancestor, or branches built from the same few filters, meet the same
/// pair again and again. A pair is keyed without regard to order: the verdict is stored for the
/// order it was first asked in and turned around for the other. Identical filter sets are
/// equivalent without any lookup or proof.
#[derive(Default)]
pub(crate) struct DriftMemo {
    /// Each filter set seen, numbered in order of first sight.
    ids: HashMap<BTreeSet<String>, usize>,
    /// Parsed conjunction AST per filter set id, so each set is parsed and unwrapped once.
    exprs: Vec<Option<Expr>>,
    /// `(lower id, higher id)` to the verdict with the lower-numbered set as `first`.
    verdicts: HashMap<(usize, usize), Verdict>,
}

impl DriftMemo {
    /// Number of distinct pairs decided so far.
    #[cfg(test)]
    fn decided(&self) -> usize {
        self.verdicts.len()
    }

    fn id_of(&mut self, set: &BTreeSet<String>) -> usize {
        if let Some(&id) = self.ids.get(set) {
            return id;
        }
        let id = self.ids.len();
        self.ids.insert(set.clone(), id);
        self.exprs.push(conjunction(set));
        id
    }

    /// [`classify_branches`], remembered (and reusing cached conjunction ASTs).
    pub(crate) fn classify(
        &mut self,
        first: &BTreeSet<String>,
        second: &BTreeSet<String>,
    ) -> Verdict {
        if first == second {
            return Verdict::plain("equivalent");
        }
        let (a, b) = (self.id_of(first), self.id_of(second));
        let key = (a.min(b), a.max(b));
        if let Some(found) = self.verdicts.get(&key) {
            return if a < b {
                found.clone()
            } else {
                found.swapped()
            };
        }
        let verdict = classify_conjunctions(self.exprs[a].as_ref(), self.exprs[b].as_ref());
        let stored = if a < b {
            verdict.clone()
        } else {
            verdict.swapped()
        };
        self.verdicts.insert(key, stored);
        verdict
    }

    /// The memo around any `decide` (the tests count its calls).
    #[cfg(test)]
    fn classify_with(
        &mut self,
        first: &BTreeSet<String>,
        second: &BTreeSet<String>,
        decide: impl FnOnce(&BTreeSet<String>, &BTreeSet<String>) -> Verdict,
    ) -> Verdict {
        if first == second {
            return Verdict::plain("equivalent");
        }
        let (a, b) = (self.id_of(first), self.id_of(second));
        let key = (a.min(b), a.max(b));
        if let Some(found) = self.verdicts.get(&key) {
            return if a < b {
                found.clone()
            } else {
                found.swapped()
            };
        }
        let verdict = decide(first, second);
        let stored = if a < b {
            verdict.clone()
        } else {
            verdict.swapped()
        };
        self.verdicts.insert(key, stored);
        verdict
    }
}

/// Compare two branches' normalized filter conjuncts.
#[cfg(test)]
pub(crate) fn classify_branches(first: &BTreeSet<String>, second: &BTreeSet<String>) -> Verdict {
    if first == second {
        return Verdict::plain("equivalent");
    }
    let a = conjunction(first);
    let b = conjunction(second);
    classify_conjunctions(a.as_ref(), b.as_ref())
}

fn classify_conjunctions(a: Option<&Expr>, b: Option<&Expr>) -> Verdict {
    let (Some(a), Some(b)) = (a, b) else {
        return Verdict::undecided("a filter could not be read as a plain predicate");
    };
    let facts = drift_facts();
    let a_in_b = implies(a, b, facts).holds();
    let b_in_a = implies(b, a, facts).holds();
    if a_in_b && b_in_a {
        return Verdict::plain("equivalent");
    }
    if disjoint(a, b, facts).holds() {
        return Verdict::plain("disjoint");
    }
    let Some(scan) = scan_rows(a, b) else {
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

/// A candidate value of a column: its type tag (`null`, `num`, `str`, `bool`, `date`), SQL literal,
/// and raw value so row evaluation never builds or parses a giant `UNION ALL` query.
#[derive(Clone)]
struct Cand {
    tag: &'static str,
    sql: String,
    raw: RawCand,
}

#[derive(Clone)]
enum RawCand {
    Null,
    Num,
    Str(String),
    Bool(bool),
    Date(String),
}

impl Cand {
    fn null() -> Self {
        Cand {
            tag: "null",
            sql: "NULL".into(),
            raw: RawCand::Null,
        }
    }
    fn num(sql: String) -> Self {
        Cand {
            tag: "num",
            sql,
            raw: RawCand::Num,
        }
    }
    fn str(sql: String, raw: String) -> Self {
        Cand {
            tag: "str",
            sql,
            raw: RawCand::Str(raw),
        }
    }
    fn bool(b: bool) -> Self {
        Cand {
            tag: "bool",
            sql: b.to_string().to_uppercase(),
            raw: RawCand::Bool(b),
        }
    }
    fn date(s: String) -> Self {
        Cand {
            tag: "date",
            sql: format!("DATE '{s}'"),
            raw: RawCand::Date(s),
        }
    }
}

impl PartialEq for Cand {
    fn eq(&self, other: &Self) -> bool {
        self.tag == other.tag && self.sql == other.sql
    }
}
impl Eq for Cand {}
impl PartialOrd for Cand {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Cand {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.tag
            .cmp(other.tag)
            .then_with(|| self.sql.cmp(&other.sql))
    }
}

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
                        slot.push(Cand::num(format!("{v:?}")));
                    }
                }
            }
            Literal::String(s) => {
                slot.push(Cand::str(quote_string_literal(&s.value), s.value.clone()))
            }
            Literal::Bool(b) => slot.push(Cand::bool(*b)),
            Literal::Date(s) => slot.push(Cand::date(s.clone())),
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
                            slot.push(Cand::str(quote_string_literal(&plain), plain));
                        }
                    }
                }
            }
            _ => {}
        });
    }
    for list in cols.values_mut() {
        // One type per column; mixed types give no candidates (the column stays NULL-only).
        let tag = list.first().map(|c| c.tag);
        if list.iter().any(|c| Some(c.tag) != tag) {
            list.clear();
        }
        match tag {
            Some("str") => list.push(Cand::str("'other_value'".into(), "other_value".into())),
            Some("num") => list.push(Cand::num("0".into())),
            _ => {}
        }
        list.sort();
        list.dedup();
        list.insert(0, Cand::null());
    }
    Some(cols)
}

/// Convert one column's deduplicated candidate list into its `kumosql_eval` supertype and values,
/// matching the types `UNION ALL` literal widening would produce.
fn cand_column(list: &[Cand]) -> Option<(EvalType, Vec<EvalValue>)> {
    let col_type = match list.iter().find(|c| c.tag != "null").map(|c| c.tag) {
        Some("num") => EvalType::Float64,
        Some("str") => EvalType::String,
        Some("bool") => EvalType::Bool,
        Some("date") => EvalType::Date,
        _ => EvalType::Int64,
    };
    let mut vals = Vec::with_capacity(list.len());
    for c in list {
        let v = match &c.raw {
            RawCand::Null => EvalValue::Null,
            RawCand::Num => {
                let x: f64 = c.sql.parse().ok()?;
                if !x.is_finite() {
                    return None;
                }
                EvalValue::Float64(x)
            }
            RawCand::Str(s) => EvalValue::String(s.clone()),
            RawCand::Bool(b) => EvalValue::Bool(*b),
            RawCand::Date(s) => EvalValue::Date(datetime::parse_date(s).ok()?),
        };
        vals.push(v);
    }
    Some((col_type, vals))
}

/// The most candidate rows evaluated for one pair of filters.
const MAX_ROWS: usize = 512;

/// Internal table name used when evaluating candidate rows in memory.
const DRIFT_TABLE: &str = "__kumosql_drift_rows";

/// Evaluate both filters on candidate rows built from their literals (one local query over an
/// in-memory table, avoiding SQL formatting and parsing of up to 512 `UNION ALL` branches).
fn scan_rows(a: &Expr, b: &Expr) -> Option<Scan> {
    let cols = candidates([a, b])?;
    let names: Vec<&String> = cols.keys().collect();
    let total = cols
        .values()
        .try_fold(1usize, |acc, v| acc.checked_mul(v.len()))?;
    let n = total.min(MAX_ROWS);
    let stride = if total <= MAX_ROWS {
        1
    } else {
        total / MAX_ROWS
    };
    let mut table_cols: Vec<(String, EvalType)> = Vec::with_capacity(names.len());
    let mut col_vals: Vec<Vec<EvalValue>> = Vec::with_capacity(names.len());
    let mut radices: Vec<usize> = Vec::with_capacity(names.len());
    for name in &names {
        let list = &cols[*name];
        let (ty, vals) = cand_column(list)?;
        table_cols.push(((*name).clone(), ty));
        col_vals.push(vals);
        radices.push(list.len());
    }
    if table_cols.is_empty() {
        table_cols.push(("__kumosql_drift_dummy".to_string(), EvalType::Int64));
    }
    let mut table_rows: Vec<Vec<EvalValue>> = Vec::with_capacity(n);
    if names.is_empty() {
        for _ in 0..n {
            table_rows.push(vec![EvalValue::Null]);
        }
    } else {
        for k in 0..n {
            let mut idx = k * stride;
            let mut row = Vec::with_capacity(names.len());
            for (vals, &radix) in col_vals.iter().zip(&radices) {
                row.push(vals[idx % radix].clone());
                idx /= radix;
            }
            table_rows.push(row);
        }
    }
    let mut db = Database::new();
    db.add(DRIFT_TABLE, Table::new(table_cols, table_rows));

    let coalesce_false = |e: &Expr, alias: &str| SelectItem::Expr {
        expr: Expr::function(
            "COALESCE",
            vec![e.clone(), Expr::Literal(Literal::Bool(false))],
        ),
        alias: Some(Ident::new(alias)),
    };
    let mut select = Select::new(vec![coalesce_false(a, "a"), coalesce_false(b, "b")]);
    select
        .from
        .push(TableWithJoins::table(ObjectName::new([DRIFT_TABLE])));
    let query = Query::from_body(SetExpr::Select(Box::new(select)));
    let result = evaluate_query(&query, &db, &EvalOptions::default()).ok()?;
    if result.rows.len() != n {
        return None;
    }
    let shown = |k: usize| -> BTreeMap<String, String> {
        let mut idx = k * stride;
        let mut map = BTreeMap::new();
        for (name, &radix) in names.iter().zip(&radices) {
            map.insert((*name).clone(), cols[*name][idx % radix].sql.clone());
            idx /= radix;
        }
        map
    };
    let mut scan = Scan {
        a_not_b: None,
        b_not_a: None,
        both: false,
    };
    for (i, out) in result.rows.iter().enumerate() {
        let [EvalValue::Bool(x), EvalValue::Bool(y)] = out.as_slice() else {
            return None;
        };
        match (*x, *y) {
            (true, false) if scan.a_not_b.is_none() => scan.a_not_b = Some(shown(i)),
            (false, true) if scan.b_not_a.is_none() => scan.b_not_a = Some(shown(i)),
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

    fn pool() -> Vec<BTreeSet<String>> {
        [
            &[][..],
            &["status = 'paid'"],
            &["status = 'open'"],
            &["status IN ('paid', 'open')"],
            &["amount > 0"],
            &["amount > 10"],
            &["amount < 10"],
            &["status = 'paid'", "amount > 0"],
            &["amount > 0", "status = 'paid'", "region = 'north'"],
            &["amount BETWEEN 0 AND 100"],
            &["name LIKE 'a%'"],
            &["[incremental] amount > 0"],
        ]
        .iter()
        .map(|items| set(items))
        .collect()
    }

    #[test]
    fn swapping_a_verdict_turns_it_around() {
        let subset = classify_branches(&set(&["status IN ('a', 'b')"]), &set(&["status = 'a'"]));
        assert_eq!(subset.relation, "subset");
        let turned = subset.swapped();
        assert_eq!(turned.relation, "subset");
        assert_eq!(turned.first_narrower, !subset.first_narrower);
        assert_eq!(turned.first_not_second, subset.second_not_first);
        assert_eq!(turned.second_not_first, subset.first_not_second);
        assert_eq!(turned.swapped(), subset);

        let conflicting = classify_branches(&set(&["amount > 5"]), &set(&["amount < 10"]));
        let turned = conflicting.swapped();
        assert!(!turned.first_narrower);
        assert_eq!(turned.first_not_second, conflicting.second_not_first);
        assert_eq!(turned.second_not_first, conflicting.first_not_second);
    }

    #[test]
    fn the_memoized_verdict_is_the_one_the_prover_gives_in_either_order() {
        let sets = pool();
        let mut memo = DriftMemo::default();
        for (i, a) in sets.iter().enumerate() {
            for (j, b) in sets.iter().enumerate() {
                // Ask in both orders, interleaved, so each pair is first seen either way round.
                let (x, y) = if (i + j) % 2 == 0 { (a, b) } else { (b, a) };
                assert_eq!(
                    memo.classify(x, y),
                    classify_branches(x, y),
                    "{x:?} / {y:?}"
                );
                assert_eq!(
                    memo.classify(y, x),
                    classify_branches(y, x),
                    "{y:?} / {x:?}"
                );
            }
        }
    }

    #[test]
    fn a_pair_is_decided_once_in_either_order() {
        let (a, b) = (set(&["amount > 5"]), set(&["amount < 10"]));
        let mut memo = DriftMemo::default();
        let mut calls = 0;
        let mut ask = |memo: &mut DriftMemo, x: &BTreeSet<String>, y: &BTreeSet<String>| {
            memo.classify_with(x, y, |p, q| {
                calls += 1;
                classify_branches(p, q)
            })
        };
        let first = ask(&mut memo, &a, &b);
        let again = ask(&mut memo, &a, &b);
        let reversed = ask(&mut memo, &b, &a);
        assert_eq!(calls, 1);
        assert_eq!(memo.decided(), 1);
        assert_eq!(first, again);
        assert_eq!(reversed, first.swapped());
        assert_eq!(reversed, classify_branches(&b, &a));
    }

    #[test]
    fn identical_filters_skip_the_prover_and_the_memo() {
        let mut memo = DriftMemo::default();
        for filters in pool() {
            let verdict = memo.classify_with(&filters, &filters.clone(), |_, _| {
                panic!("identical filters must not be proven")
            });
            assert_eq!(verdict.relation, "equivalent");
            assert!(verdict.note.is_none());
        }
        assert_eq!(memo.decided(), 0);
        assert!(memo.ids.is_empty());
    }

    #[test]
    fn empty_and_unreadable_filters_are_remembered_like_any_other() {
        let mut memo = DriftMemo::default();
        let (none, some, broken) = (
            set(&[]),
            set(&["amount > 0"]),
            set(&["[incremental] amount > 0"]),
        );
        let v = memo.classify(&none, &some);
        assert_eq!(v.relation, "subset");
        assert_eq!(memo.classify(&some, &none), v.swapped());
        let v = memo.classify(&broken, &some);
        assert_eq!(v.relation, "undecided");
        assert!(v.note.is_some());
        assert_eq!(memo.classify(&some, &broken), v);
        assert_eq!(memo.decided(), 2);
    }

    #[test]
    fn distinct_pairs_do_not_share_a_verdict() {
        let (a, b, c) = (
            set(&["status = 'a'"]),
            set(&["status = 'b'"]),
            set(&["amount > 0"]),
        );
        let mut memo = DriftMemo::default();
        let mut calls = 0;
        for (x, y) in [(&a, &b), (&a, &c), (&b, &c), (&c, &a), (&b, &a)] {
            memo.classify_with(x, y, |p, q| {
                calls += 1;
                classify_branches(p, q)
            });
        }
        assert_eq!(calls, 3);
        assert_eq!(memo.decided(), 3);
    }
}
