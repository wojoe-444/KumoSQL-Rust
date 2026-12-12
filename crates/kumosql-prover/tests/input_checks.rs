use kumosql_prover::*;
use std::sync::Arc;

fn options(ty: &str) -> ProveOptions {
    let table = TableSchema::new(["a"]).with_types([("a", ty)]);
    ProveOptions {
        schema: Some(
            ProverSchema::new()
                .with_table("u", table.clone())
                .with_table("ds.t", table.clone())
                .with_table("t", table),
        ),
        oracle: Some(Arc::new(|_: &str, _: &SyntheticDataset| {
            panic!("unexpected oracle fallback")
        })),
        ..Default::default()
    }
}

#[test]
fn cte_shadowing_is_lexical() {
    let opts = options("FLOAT64");
    for sql in [
        "WITH u AS (SELECT 1 AS x) SELECT t.missing AS x FROM t",
        "WITH t AS (SELECT 1 AS x) SELECT p.missing AS x FROM ds.t p",
        "WITH t AS (SELECT t.missing AS x FROM t) SELECT x FROM t",
        "WITH u AS (SELECT t.missing AS x FROM t), t AS (SELECT 1 AS x) SELECT x FROM u",
        "SELECT v.x FROM (WITH t AS (SELECT 1 AS x) SELECT x FROM t) q CROSS JOIN (SELECT t.missing AS x FROM t) v",
    ] {
        let result = prove_equivalent(sql, "SELECT a AS y FROM t", &opts);
        assert_eq!(result.status, EquivalenceStatus::Unknown, "{sql}: {result:?}");
        assert!(result.reason.contains("absent"), "{sql}: {result:?}");
    }
}

#[test]
fn masked_identity_checks_aggregation_order() {
    let sql = r#"SELECT SUM(a) FROM t ${when(incremental(), "WHERE a > 1")}"#;
    for prove in [prove_equivalent, prove_statements] {
        let result = prove(sql, sql, &options("FLOAT64"));
        assert_eq!(result.status, EquivalenceStatus::Unknown, "{result:?}");
        assert!(result.reason.contains("aggregation order"));
        assert!(prove(sql, sql, &options("INT64")).proven());
    }
}

#[test]
fn cte_reads_do_not_inherit_physical_columns_or_types() {
    let opts = options("FLOAT64");
    for sql in [
        "WITH T AS (SELECT 1 AS x) SELECT t.x FROM t",
        "WITH t AS (SELECT 1 AS x), u AS (SELECT t.x FROM t) SELECT u.x FROM u",
        "WITH t AS (SELECT 1 AS x) SELECT v.x FROM (SELECT t.x FROM t) v",
        "WITH t AS (SELECT 1 AS a) SELECT SUM(a) FROM t",
        "SELECT SUM(a) FROM (WITH t AS (SELECT 1 AS a) SELECT a FROM t)",
    ] {
        let result = prove_equivalent(sql, sql, &opts);
        assert!(result.proven(), "{sql}: {result:?}");
    }
    let sql = "WITH t AS (SELECT 1 AS x) SELECT t.a FROM t";
    let result = prove_equivalent(sql, "SELECT a AS y FROM t", &opts);
    assert_eq!(result.status, EquivalenceStatus::Unknown, "{result:?}");
}

#[test]
fn valid_ctes_preserve_checks_on_other_relations_and_explicit_labels() {
    let opts = options("FLOAT64");
    let sql = "WITH u AS (SELECT 1 AS x) SELECT SUM(a) FROM t";
    let result = prove_equivalent(sql, sql, &opts);
    assert_eq!(result.status, EquivalenceStatus::Unknown);
    assert!(result.reason.contains("aggregation order"));

    for sql in [
        "WITH u AS (SELECT 1 AS x) SELECT t.a AS x FROM t",
        // RECURSIVE permits forward references. Check labels before canonicalization,
        // which does not support recursive WITH.
        "WITH RECURSIVE u AS (SELECT t.x FROM t), t AS (SELECT 1 AS x) SELECT u.x AS x FROM u",
    ] {
        assert_eq!(
            prove_equivalent(sql, "SELECT a AS y FROM t", &opts).status,
            EquivalenceStatus::NotEquivalent
        );
    }
}
