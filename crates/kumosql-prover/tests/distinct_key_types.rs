//! Dropping `DISTINCT` over a declared unique key needs key columns whose grouping is value
//! identity. `DISTINCT` groups `STRING` values under the column's collation (`'A'` and `'a'` merge
//! under `und:ci`), which the schema cannot declare, and a key of unknown type may be `STRING`.

use kumosql_prover::{prove_equivalent, ProveOptions, ProverSchema, TableSchema};

fn proven(ty: Option<&str>) -> bool {
    let mut table = TableSchema::new(["k", "v"]).with_unique_key(["k"]);
    if let Some(ty) = ty {
        table = table.with_types([("k", ty), ("v", ty)]);
    }
    let opts = ProveOptions::default().with_schema(ProverSchema::new().with_table("t", table));
    let r = prove_equivalent("SELECT DISTINCT k, v FROM t", "SELECT k, v FROM t", &opts);
    if r.proven() {
        assert!(
            r.assumptions.iter().any(|a| a.contains("is unique in t")),
            "{r:?}"
        );
    }
    r.proven()
}

#[test]
fn distinct_over_a_string_key_is_not_dropped() {
    assert!(!proven(Some("STRING")));
}

#[test]
fn distinct_over_a_float_or_untyped_key_is_not_dropped() {
    assert!(!proven(Some("FLOAT64")));
    assert!(!proven(None));
}

#[test]
fn distinct_over_an_exact_key_is_dropped() {
    assert!(proven(Some("INT64")));
    assert!(proven(Some("DATE")));
}
