//! A counterexample for two metric queries: source rows, within the declared constraints, on
//! which both queries evaluate and return different rows.

use std::collections::BTreeMap;

use kumosql_prover::eval::{bag, evaluate_query};
use kumosql_prover::search::{find_counterexample, infer_specs, satisfies, Comparison};
use kumosql_prover::{ProverSchema, SearchConfig};
use serde_json::Value as Json;

use super::types::{CounterexampleTable, KeyValues, MetricCounterexample};

/// What a search found or why it could not look.
pub(crate) enum Search {
    Found(MetricCounterexample),
    /// The search ran within its bound and found nothing.
    NotFound,
    /// The queries could not be read, or the evaluator cannot run them.
    CannotSearch(String),
}

pub(crate) fn search(
    left_sql: &str,
    right_sql: &str,
    schema: &ProverSchema,
    config: &SearchConfig,
    key_count: usize,
) -> Search {
    let (Ok(left), Ok(right)) = (
        kumosql_sql::parse_query(left_sql),
        kumosql_sql::parse_query(right_sql),
    ) else {
        return Search::CannotSearch("a metric query could not be parsed".into());
    };
    let schema = (!schema.is_empty()).then_some(schema);
    let Some(found) = find_counterexample(&left, &right, schema, config, Comparison::Equal) else {
        return Search::NotFound;
    };
    // The search evaluated both queries on this database; check it again here, outside the
    // search, and check the declared constraints hold in it.
    let db = &found.database;
    let (Ok(l), Ok(r)) = (evaluate_query(&left, db), evaluate_query(&right, db)) else {
        return Search::NotFound;
    };
    if bag(&l.rows) == bag(&r.rows) {
        return Search::NotFound;
    }
    let Ok((specs, _)) = infer_specs(&[&left, &right], schema) else {
        return Search::NotFound;
    };
    if !satisfies(db, &specs) {
        return Search::NotFound;
    }
    let mut tables: BTreeMap<String, CounterexampleTable> = BTreeMap::new();
    for (name, table) in &db.tables {
        tables.insert(
            name.clone(),
            CounterexampleTable {
                columns: table.columns.clone(),
                rows: table
                    .rows
                    .iter()
                    .map(|row| row.iter().map(|v| v.to_json()).collect())
                    .collect(),
            },
        );
    }
    let split =
        |rows: &[Vec<kumosql_prover::value::Value>]| -> BTreeMap<String, (Vec<Json>, Json)> {
            rows.iter()
                .filter(|row| row.len() > key_count)
                .map(|row| {
                    let key: Vec<Json> = row[..key_count].iter().map(|v| v.to_json()).collect();
                    let value = row[key_count].to_json();
                    (
                        serde_json::to_string(&key).unwrap_or_default(),
                        (key, value),
                    )
                })
                .collect()
        };
    let (lk, rk) = (split(&l.rows), split(&r.rows));
    let mut names: Vec<&String> = lk.keys().chain(rk.keys()).collect();
    names.sort();
    names.dedup();
    let values = names
        .into_iter()
        .map(|name| {
            let (left, right) = (lk.get(name), rk.get(name));
            let key = left
                .map(|(k, _)| k.clone())
                .or_else(|| right.map(|(k, _)| k.clone()))
                .unwrap_or_default();
            let (lv, rv) = (left.map(|(_, v)| v.clone()), right.map(|(_, v)| v.clone()));
            KeyValues {
                differs: lv != rv,
                key,
                left: lv,
                right: rv,
            }
        })
        .collect();
    Search::Found(MetricCounterexample {
        tables,
        values,
        inferred_columns: found.inferred,
        checked: "both metric queries were evaluated on exactly these rows and return different rows; the declared keys, NOT NULL columns and row conditions hold in them".into(),
    })
}
