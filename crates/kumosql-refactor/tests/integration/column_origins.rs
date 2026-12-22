//! The columns of a table the search reads but does not rewrite come from the caller's schema
//! first, then the compiled graph, then what the project's SQL implies, and are counted by origin.
//! Only names move from the last two: never a unique key or a NOT NULL column.

use kumosql_pipeline::{Model, ModelKind, Pipeline, SourceSchema, Target};
use kumosql_prover::admission::AdmissionPolicy;
use kumosql_refactor::column_origins::{ColumnOrigin, ColumnSources};
use kumosql_refactor::project_reduction::{
    reduce_pipeline, reduce_queries, ProjectReduction, ReduceOptions,
};
use kumosql_refactor::table_minimizer::{minimize_tables, MinimizeOptions};
use serde_json::{json, Map, Value};

const STAGE: &str = "SELECT * FROM p.raw.events WHERE amount > 0";
const REPORT: &str = "SELECT * FROM p.d.stage";

fn models() -> [Model; 2] {
    [
        Model::new(Target::new("p", "d", "stage"), ModelKind::View, STAGE),
        Model::new(Target::new("p", "d", "report"), ModelKind::Table, REPORT),
    ]
}

/// `p.raw.events` has no declaration; an upstream script's `CREATE TABLE` lists its columns when
/// `defined` says so.
fn project(defined: bool) -> Pipeline {
    let mut pipeline = Pipeline::new(models(), vec![], SourceSchema::new());
    if defined {
        pipeline
            .script_columns
            .insert("p.raw.events".into(), vec!["id".into(), "amount".into()]);
        pipeline.invalidate();
    }
    pipeline
}

fn options() -> ReduceOptions {
    ReduceOptions {
        max_seconds: 120.0,
        ..ReduceOptions::default()
    }
}

fn reduce(pipeline: &Pipeline) -> ProjectReduction {
    reduce_pipeline(pipeline, &["p.d.report".to_string()], &options()).unwrap()
}

fn code_count(result: &ProjectReduction, code: &str) -> usize {
    result
        .rejections
        .by_reason
        .iter()
        .find(|r| r.code == code)
        .map_or(0, |r| r.count)
}

#[test]
fn a_fold_that_needed_a_schema_goes_through_on_columns_an_upstream_script_defines() {
    // nothing says what `p.raw.events` holds: the report's columns are not known to stay the same
    let without = reduce(&project(false));
    assert!(without.moves.is_empty(), "{:?}", without.moves);
    assert_eq!(without.actions_after, 2);
    assert!(code_count(&without, "output_columns_changed") > 0);
    assert_eq!(
        without.column_sources,
        ColumnSources {
            unknown: 1,
            ..ColumnSources::default()
        }
    );
    // the same project with the columns the script defines: no schema was given
    let with = reduce(&project(true));
    assert_eq!(with.moves, ["fold p.d.stage into p.d.report"]);
    assert_eq!(with.actions_after, 1);
    assert!(with.verified, "{:?}", with.notes);
    assert_eq!(
        with.column_sources,
        ColumnSources {
            inferred: 1,
            ..ColumnSources::default()
        }
    );
    assert_eq!(
        with.to_json()["column_sources"],
        json!({"declared": 0, "compiled": 0, "inferred": 1, "unknown": 0})
    );
    assert!(
        with.notes.iter().any(|n| n.contains("no declared columns")),
        "{:?}",
        with.notes
    );
    // it is the patch a declared schema gives
    let mut schema = SourceSchema::new();
    schema.insert(
        "p.raw.events".into(),
        [("id", "INT64"), ("amount", "INT64")]
            .iter()
            .map(|(c, t)| (c.to_string(), t.to_string()))
            .collect(),
    );
    let declared = reduce_queries(
        [("p.d.stage", STAGE), ("p.d.report", REPORT)],
        &["p.d.report".to_string()],
        Some(schema),
        &options(),
    )
    .unwrap();
    assert_eq!(declared.moves, with.moves);
    assert_eq!(declared.patch(), with.patch());
    assert_eq!(
        declared.column_sources,
        ColumnSources {
            declared: 1,
            ..ColumnSources::default()
        }
    );
    assert!(declared.notes.is_empty());
}

#[test]
fn an_action_the_compiled_graph_resolved_gives_compiled_columns() {
    let mut pipeline = project(true);
    pipeline.compiled_keys.insert("p.d.stage".into());
    let result = reduce(&pipeline);
    assert_eq!(result.moves, ["fold p.d.stage into p.d.report"]);
    assert_eq!(
        result.column_sources,
        ColumnSources {
            compiled: 1,
            ..ColumnSources::default()
        }
    );
}

fn keyed() -> Vec<(String, String)> {
    [
        ("d", "SELECT DISTINCT id, amount FROM raw.orders"),
        ("g", "SELECT id, amount FROM raw.orders"),
        (
            "report",
            "SELECT d.id, g.amount FROM d JOIN g ON g.id = d.id",
        ),
    ]
    .iter()
    .map(|(n, s)| (n.to_string(), s.to_string()))
    .collect()
}

/// `(moves, assumptions of the proofs, why moves were rejected)` of minimizing `keyed()` over
/// `raw.orders` described by `spec`, under the default admission (a declared fact is not
/// authorized). `d` and `g` hold the same rows only when `id` is a key.
fn minimize_with(spec: Value) -> (Vec<String>, Vec<String>, Vec<String>) {
    let sources: Map<String, Value> = [("raw.orders".to_string(), spec)].into_iter().collect();
    let options = MinimizeOptions {
        sources,
        max_seconds: Some(120.0),
        admission: AdmissionPolicy::default(),
        ..MinimizeOptions::default()
    };
    let result = minimize_tables(&keyed(), &["report".into()], &options).unwrap();
    let assumptions = result
        .proofs
        .values()
        .flat_map(|p| {
            p.to_json()["assumptions"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .filter_map(|a| a.as_str().map(str::to_string))
        .collect();
    let reasons = result.rejected_moves.iter().map(Value::to_string);
    (result.moves, assumptions, reasons.collect())
}

#[test]
fn names_that_were_not_declared_never_become_a_key_or_a_not_null_column() {
    let columns = json!({"id": "INT64", "amount": "INT64"});
    let on_key = |reasons: &[String]| reasons.iter().any(|why| why.contains("(id) is unique"));
    // a declared key is a premise the default admission refuses: it rejects the move that needs
    // it, and leaves the others as they are without it
    let declared = minimize_with(json!({"columns": columns, "key": ["id"]}));
    assert!(on_key(&declared.2), "{:?}", declared.2);
    let plain = minimize_with(json!({"columns": columns}));
    assert!(!on_key(&plain.2), "{:?}", plain.2);
    assert_eq!((&declared.0, &declared.1), (&plain.0, &plain.1));
    for origin in [ColumnOrigin::Compiled, ColumnOrigin::Inferred] {
        // even a spec that says it has a key and NOT NULL columns, once it is marked as not
        // declared, gives the search exactly the names: the result of a spec with no facts
        let marked = minimize_with(json!({
            "columns": columns, "key": ["id"], "not_null": ["id"], "origin": origin.as_str(),
        }));
        assert_eq!(marked, plain, "{}", origin.as_str());
        assert!(
            marked
                .1
                .iter()
                .all(|a| !a.contains("declared key") && !a.contains("NOT NULL")),
            "{:?}",
            marked.1
        );
    }
}
