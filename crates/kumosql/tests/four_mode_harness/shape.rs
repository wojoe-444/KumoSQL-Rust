//! Evidence read from the text of the two queries alone, independent of any prover verdict: the
//! shape of their output (arity and exposed names), whether both are closed (read no table) and
//! the table names they use.
//!
//! A refutation that carries no counterexample is called structural. Nothing in the prover's
//! answer makes it so: this module has to find the difference itself, or the refutation is
//! reported as unsupported, never as checked.

use std::collections::{BTreeMap, BTreeSet};

use kumosql::prover::schema::normalize_table_key;
use kumosql::prover::{evaluate_sql, Database};
use kumosql::sql::parser::parse_query;
use kumosql::sql::{Query, TableFactor};

use crate::score::Witness;

/// How the output labels of two queries compare, from their text alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Labels {
    /// Same arity and the same names, case included.
    Same,
    /// Same arity and names that differ only by case. The prover compares names lower-cased, and
    /// a name written without an alias may not be the case the table declares, so this cannot be
    /// certified either way.
    CaseOnly(String),
    /// A different arity, or names that differ beyond case: the shapes provably differ.
    Differ(String),
    /// The text does not settle it: a `*`, an unnamed expression, or a side that does not parse.
    Unknown(String),
}

impl Labels {
    pub fn name(&self) -> &'static str {
        match self {
            Labels::Same => "same",
            Labels::CaseOnly(_) => "case_only",
            Labels::Differ(_) => "differ",
            Labels::Unknown(_) => "unknown",
        }
    }
}

struct Shape {
    arity: Option<usize>,
    names: Option<Vec<String>>,
}

fn parsed(sql: &str) -> Result<Query, String> {
    parse_query(sql).map_err(|e| format!("a side does not parse: {e}"))
}

fn shape(q: &Query) -> Shape {
    if !q.pipes.is_empty() {
        return Shape {
            arity: None,
            names: None,
        };
    }
    let mut copy = q.clone();
    let arity = copy.first_select_mut().and_then(|s| {
        s.projection
            .iter()
            .all(|item| !item.is_star())
            .then_some(s.projection.len())
    });
    Shape {
        arity,
        names: q.output_names(),
    }
}

/// How the output labels of the two sides compare.
pub fn labels(left_sql: &str, right_sql: &str) -> Labels {
    let (l, r) = match (parsed(left_sql), parsed(right_sql)) {
        (Ok(l), Ok(r)) => (shape(&l), shape(&r)),
        (Err(e), _) | (_, Err(e)) => return Labels::Unknown(e),
    };
    if let (Some(a), Some(b)) = (l.arity, r.arity) {
        if a != b {
            return Labels::Differ(format!("the left query has {a} column(s), the right {b}"));
        }
    }
    let (Some(a), Some(b)) = (l.names, r.names) else {
        return Labels::Unknown("an output name cannot be read from the text".into());
    };
    if a.len() != b.len() {
        return Labels::Differ(format!(
            "the left query has {} column(s), the right {}",
            a.len(),
            b.len()
        ));
    }
    if let Some((i, (x, y))) = a
        .iter()
        .zip(&b)
        .enumerate()
        .find(|(_, (x, y))| x.to_lowercase() != y.to_lowercase())
    {
        return Labels::Differ(format!("column {} is named {x:?} and {y:?}", i + 1));
    }
    match a.iter().zip(&b).enumerate().find(|(_, (x, y))| x != y) {
        Some((i, (x, y))) => Labels::CaseOnly(format!(
            "column {} is named {x:?} and {y:?}, which differ only by case",
            i + 1
        )),
        None => Labels::Same,
    }
}

/// Look for the difference of a refutation that has no counterexample, in the text itself:
///
/// 1. the output shapes differ (arity or names beyond case): `Structural`;
/// 2. both queries read no table, so they run on an empty database and the results differ:
///    `Confirmed` (agreement is `Failed`, the refutation does not hold);
/// 3. otherwise nothing independent supports it: `Unsupported`, never a checked refutation.
pub fn structural(left_sql: &str, right_sql: &str) -> Witness {
    let (l, r) = match (parsed(left_sql), parsed(right_sql)) {
        (Ok(l), Ok(r)) => (l, r),
        (Err(e), _) | (_, Err(e)) => return Witness::Unsupported(e),
    };
    if let Labels::Differ(why) = labels(left_sql, right_sql) {
        return Witness::Structural(why);
    }
    if l.referenced_tables().is_empty() && r.referenced_tables().is_empty() {
        let db = Database::new();
        return match (evaluate_sql(left_sql, &db), evaluate_sql(right_sql, &db)) {
            (Ok(a), Ok(b)) => {
                if a.columns != b.columns || !kumosql::prover::eval::same_bag(&a, &b) {
                    Witness::Confirmed
                } else {
                    Witness::Failed("both closed queries return the same result".into())
                }
            }
            (Err(e), _) | (_, Err(e)) => Witness::Unevaluable(e.to_string()),
        };
    }
    Witness::Unsupported(
        "no counterexample, and the text shows no difference in output shape".into(),
    )
}

/// Table names the prover and the evaluator cannot tell apart, though BigQuery can: two
/// spellings of one table that differ only by case, or a name that fits two declared tables.
/// A case with such a gap is unsupported in every mode, because a verdict about it would answer
/// a different question than the SQL asks.
pub fn table_name_gaps(sqls: &[&str], known: &[String]) -> Vec<String> {
    let mut spellings: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for sql in sqls {
        // text that does not parse names no table; the run reports it as unreadable
        let Ok(mut q) = parse_query(sql) else {
            continue;
        };
        // every reference as written: `referenced_tables` keeps one name per folded key, which
        // would hide `Orders` next to `orders` in a single query
        q.visit_tables_mut(&mut |factor, is_cte| {
            if let TableFactor::Table { name, .. } = factor {
                let table = name.table_name();
                if !is_cte {
                    spellings
                        .entry(table.key())
                        .or_default()
                        .insert(table.to_string());
                }
            }
        });
    }
    let mut gaps = Vec::new();
    for (key, written) in &spellings {
        if written.len() > 1 {
            gaps.push(format!(
                "case-conflated table names: {} are one table once names are case-folded, which BigQuery does not do",
                written
                    .iter()
                    .map(|w| format!("{w:?}"))
                    .collect::<Vec<_>>()
                    .join(" and ")
            ));
        }
        let fits: BTreeSet<&String> = known
            .iter()
            .filter(|k| {
                let k = normalize_table_key(k);
                k == *key || k.ends_with(&format!(".{key}")) || key.ends_with(&format!(".{k}"))
            })
            .collect();
        let exact = known.iter().any(|k| normalize_table_key(k) == *key);
        if !exact && fits.len() > 1 {
            gaps.push(format!(
                "ambiguous table name {key}: it fits {}",
                fits.iter()
                    .map(|k| k.as_str())
                    .collect::<Vec<_>>()
                    .join(" and ")
            ));
        }
    }
    gaps
}
