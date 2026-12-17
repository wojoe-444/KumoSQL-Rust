//! Dropping `DISTINCT` over a declared unique key depends on how the key's columns compare (F-01).
//! `DISTINCT` groups `STRING` values under the column's collation (`'A'` and `'a'` merge under
//! `und:ci`) and `FLOAT64` values under their float classes (`0.0` and `-0.0`), while a key is
//! about values. An exact type proves; a key whose type does not say proves under a disclosed
//! premise that it compares by exact value; a type known to merge distinct values keeps `DISTINCT`.

use kumosql_prover::{
    prove_equivalent, EquivalenceResult, ProveOptions, ProverSchema, TableSchema,
    EXACT_VALUE_PREMISE,
};

fn prove(ty: Option<&str>) -> EquivalenceResult {
    let mut table = TableSchema::new(["k", "v"]).with_unique_key(["k"]);
    if let Some(ty) = ty {
        table = table.with_types([("k", ty)]);
    }
    let opts = ProveOptions::default().with_schema(ProverSchema::new().with_table("t", table));
    let r = prove_equivalent("SELECT DISTINCT k, v FROM t", "SELECT k, v FROM t", &opts);
    if r.proven() {
        assert!(
            r.assumptions.iter().any(|a| a.contains("is unique in t")),
            "{r:?}"
        );
    }
    r
}

fn assumes_exact_values(r: &EquivalenceResult) -> bool {
    r.assumptions
        .iter()
        .any(|a| a == &format!("t.k {EXACT_VALUE_PREMISE}"))
}

#[test]
fn distinct_over_an_exact_key_is_dropped() {
    for ty in ["INT64", "DATE", "BOOL", "TIMESTAMP"] {
        let r = prove(Some(ty));
        assert!(r.proven(), "{ty}");
        assert!(!assumes_exact_values(&r), "{ty}: {:?}", r.assumptions);
    }
}

#[test]
fn distinct_over_a_binary_string_key_is_dropped_and_says_so() {
    for ty in ["STRING", "STRING COLLATE ''"] {
        let r = prove(Some(ty));
        assert!(r.proven(), "{ty}");
        assert!(
            r.assumptions
                .iter()
                .any(|a| a.starts_with("t.k holds STRING values compared by binary collation")),
            "{ty}: {:?}",
            r.assumptions
        );
    }
}

#[test]
fn distinct_over_an_untyped_key_is_dropped_under_a_disclosed_premise() {
    let r = prove(None);
    assert!(r.proven());
    assert!(assumes_exact_values(&r), "{:?}", r.assumptions);
}

#[test]
fn distinct_over_a_collated_or_float_key_is_not_dropped() {
    for ty in ["STRING COLLATE 'und:ci'", "FLOAT64", "INTERVAL"] {
        assert!(!prove(Some(ty)).proven(), "{ty}");
    }
}

#[test]
fn a_collation_in_bigquery_metadata_keeps_distinct() {
    let mut schema = ProverSchema::new();
    schema.add_bigquery_table(
        "t",
        &serde_json::json!({
            "schema": {"fields": [
                {"name": "k", "type": "STRING", "mode": "REQUIRED", "collation": "und:ci"},
                {"name": "v", "type": "STRING"}
            ]},
            "tableConstraints": {"primaryKey": {"columns": ["k"]}}
        }),
    );
    let opts = ProveOptions::default().with_schema(schema.clone());
    let r = prove_equivalent("SELECT DISTINCT k, v FROM t", "SELECT k, v FROM t", &opts);
    assert!(!r.proven(), "{r:?}");
    // the same table without the collation proves
    let mut plain = ProverSchema::new();
    plain.add_bigquery_table(
        "t",
        &serde_json::json!({
            "schema": {"fields": [
                {"name": "k", "type": "STRING", "mode": "REQUIRED"},
                {"name": "v", "type": "STRING"}
            ]},
            "tableConstraints": {"primaryKey": {"columns": ["k"]}}
        }),
    );
    let opts = ProveOptions::default().with_schema(plain);
    assert!(prove_equivalent("SELECT DISTINCT k, v FROM t", "SELECT k, v FROM t", &opts).proven());
}
