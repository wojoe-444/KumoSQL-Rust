//! Soundness of fact propagation against the #55 conditional-proof fixtures.
//!
//! For every fixture query and every fixture database that satisfies the premises the fixture
//! declares to the prover (unique keys, NOT NULL, foreign keys), the facts propagated to the
//! query's result must hold on the rows the in-repo evaluator actually returns. A fact the rules
//! derive but the data refutes fails the test.

#[path = "../../../kumosql-prover/tests/conditional_fixtures/mod.rs"]
mod conditional_fixtures;

use conditional_fixtures::{load_corpus, Case};
use indexmap::IndexMap;
use kumosql_facts::propagation::Propagator;
use kumosql_facts::{Fact, FactGraph, Instance, Row, Value};
use kumosql_pipeline::fact_propagation::propagate_pipeline;
use kumosql_pipeline::{Pipeline, SourceSchema};
use kumosql_prover::eval::{evaluate_sql, Database};
use kumosql_prover::Value as SqlValue;

fn to_value(v: &SqlValue) -> Option<Value> {
    Some(match v {
        SqlValue::Null => Value::Null,
        SqlValue::Bool(b) => Value::Bool(*b),
        SqlValue::Int(i) => Value::Int(*i),
        SqlValue::Str(s) => Value::Str(s.clone()),
        _ => return None,
    })
}

fn rows_of(columns: &[String], rows: &[Vec<SqlValue>]) -> Option<Vec<Row>> {
    rows.iter()
        .map(|r| {
            columns
                .iter()
                .zip(r)
                .map(|(c, v)| to_value(v).map(|v| (c.as_str().into(), v)))
                .collect::<Option<Row>>()
        })
        .collect()
}

/// The facts a case's `prover_schema` declares.
fn declared_facts(case: &Case) -> Vec<Fact> {
    let mut out = Vec::new();
    let Some(schema) = &case.prover_schema else {
        return out;
    };
    let Some(tables) = schema["tables"].as_object() else {
        return out;
    };
    let names = |v: &serde_json::Value| -> Vec<String> {
        v.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    for (table, t) in tables {
        for key in t["unique_keys"].as_array().into_iter().flatten() {
            out.push(
                Fact::unique(table.as_str())
                    .columns(names(key))
                    .build()
                    .unwrap(),
            );
        }
        for c in names(&t["not_null"]) {
            out.push(Fact::not_null(table.as_str(), c.as_str()).build().unwrap());
        }
        for fk in t["foreign_keys"].as_array().into_iter().flatten() {
            let Some(parent) = fk["parent"].as_str() else {
                continue;
            };
            out.push(
                Fact::inclusion(table.as_str(), names(&fk["columns"]))
                    .references(parent, names(&fk["parent_columns"]))
                    .build()
                    .unwrap(),
            );
        }
    }
    out
}

fn source_schema(case: &Case) -> SourceSchema {
    case.tables
        .iter()
        .map(|(t, d)| {
            (
                t.clone(),
                d.columns
                    .iter()
                    .map(|c| (c.clone(), "INT64".to_string()))
                    .collect::<IndexMap<_, _>>(),
            )
        })
        .collect()
}

fn instance_of(case: &Case, db: &Database) -> Option<Instance> {
    let mut inst = Instance::new();
    for (name, decl) in &case.tables {
        let table = db.tables.get(name)?;
        inst = inst.with_rows(name.as_str(), rows_of(&decl.columns, &table.rows)?);
    }
    Some(inst)
}

#[derive(Default)]
struct Tally {
    queries: usize,
    instances_checked: usize,
    instances_skipped: usize,
    derived_facts_checked: usize,
}

#[test]
fn propagated_facts_hold_on_the_results_of_every_fixture_query() {
    let corpus = load_corpus();
    let mut tally = Tally::default();
    for case in &corpus.cases {
        let facts = declared_facts(case);
        if facts.is_empty() {
            continue;
        }
        for (label, sql) in [
            ("original", &case.rewrite.original),
            ("proposed", &case.rewrite.proposed),
        ] {
            let p = Pipeline::from_queries([("result", sql.as_str())], Some(source_schema(case)));
            let mut graph = FactGraph::new();
            for f in &facts {
                graph.assume(f.clone()).unwrap();
            }
            let (_, report) = propagate_pipeline(&p, &mut graph, &Propagator::new());
            assert_eq!(
                report.refused().count(),
                0,
                "{} {label}: refused derivation",
                case.id
            );
            let columns = p.output_columns("result");
            let claimed: Vec<Fact> = graph
                .supported()
                .into_iter()
                .filter_map(|id| graph.fact(&id).cloned())
                .filter(|f| f.relations().iter().all(|r| r.as_str() == "result"))
                .collect();
            tally.queries += 1;
            for instance in &case.instances {
                let db = case.database(instance).unwrap();
                let Some(mut inst) = instance_of(case, &db) else {
                    tally.instances_skipped += 1;
                    continue;
                };
                // Only databases satisfying the declared premises are in scope.
                let premises_hold = facts
                    .iter()
                    .all(|f| matches!(f.check(&inst), Ok(v) if v.is_empty()));
                if !premises_hold || columns.is_empty() {
                    tally.instances_skipped += 1;
                    continue;
                }
                let Ok(result) = evaluate_sql(sql, &db) else {
                    tally.instances_skipped += 1;
                    continue;
                };
                let Some(rows) = rows_of(&columns, &result.rows) else {
                    tally.instances_skipped += 1;
                    continue;
                };
                inst = inst.with_rows("result", rows);
                tally.instances_checked += 1;
                for f in &claimed {
                    let violations = f.check(&inst).unwrap_or_else(|e| {
                        panic!(
                            "{} {label}/{}: cannot check {f:?}: {e:?}",
                            case.id, instance.id
                        )
                    });
                    assert!(
                        violations.is_empty(),
                        "{} {label} on `{}`: derived fact {f:?} is refuted by the executed result",
                        case.id,
                        instance.id
                    );
                    tally.derived_facts_checked += 1;
                }
            }
        }
    }
    eprintln!(
        "fixtures: {} queries, {} databases checked ({} skipped), {} derived-fact checks",
        tally.queries,
        tally.instances_checked,
        tally.instances_skipped,
        tally.derived_facts_checked
    );
    assert!(
        tally.instances_checked >= 10,
        "the corpus must exercise propagation"
    );
    assert!(
        tally.derived_facts_checked >= 10,
        "propagation must derive something to check"
    );
}
