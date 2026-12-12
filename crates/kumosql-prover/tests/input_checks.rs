use kumosql_prover::canonical::FLOAT_AGGREGATION_ASSUMPTION;
use kumosql_prover::*;
use std::sync::Arc;

fn options(ty: &str) -> ProveOptions {
    let table = TableSchema::new(["a", "k"]).with_types([("a", ty), ("k", "INT64")]);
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
fn masked_identity_discloses_aggregation_order() {
    let sql = r#"SELECT SUM(a) FROM t ${when(incremental(), "WHERE a > 1")}"#;
    for prove in [prove_equivalent, prove_statements] {
        let result = prove(sql, sql, &options("FLOAT64"));
        assert_float_proof(&result);
        assert!(prove(sql, sql, &options("INT64")).proven());
    }
}

#[test]
fn sqlx_output_keys_keep_float_guards_and_block_unconstrained_witnesses() {
    let sql = r#"config { assertions: { uniqueKey: ["k"] } }
SELECT k, LAG(a) OVER(ORDER BY k) AS prev, SUM(a) OVER() AS total FROM ${ref("t")}"#;
    for prove in [prove_equivalent, prove_statements] {
        for ty in ["FLOAT64", "INT64"] {
            let opts = options(ty);
            let same = prove(sql, sql, &opts);
            assert!(same.proven(), "{same:?}");
            assert!(
                same.assumptions
                    .iter()
                    .any(|a| a.contains("assertions.uniqueKey")),
                "{same:?}"
            );
            if ty == "FLOAT64" {
                assert_float_proof(&same);
            }
            let changed = prove(sql, &sql.replace("LAG", "LEAD"), &opts);
            assert_eq!(changed.status, EquivalenceStatus::Unknown, "{changed:?}");
            assert!(changed.counterexample.is_none());
        }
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
    assert_float_proof(&result);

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

fn assert_float_proof(result: &EquivalenceResult) {
    assert!(result.proven(), "{result:?}");
    assert_eq!(
        result
            .assumptions
            .iter()
            .filter(|a| *a == FLOAT_AGGREGATION_ASSUMPTION)
            .count(),
        1,
        "{result:?}"
    );
}

#[test]
fn same_float_reduction_survives_aliases_group_ordinals_and_filter_proofs() {
    for aggregate in ["SUM", "AVG"] {
        let left = format!("SELECT k, {aggregate}(a) AS v FROM t WHERE k > 2 GROUP BY 1");
        let right = format!(
            "SELECT x.k, {aggregate}(x.a) AS v FROM t x WHERE x.k > 1 AND x.k > 2 GROUP BY x.k"
        );
        for ty in ["FLOAT64", "DOUBLE"] {
            let opts = options(ty);
            assert_float_proof(&prove_equivalent(&left, &right, &opts));
            let ordered = format!("SELECT {aggregate}(d.a) FROM (SELECT a FROM t ORDER BY a) d");
            assert_float_proof(&prove_equivalent(&ordered, &ordered, &opts));
            let cte = format!("WITH d AS (SELECT a FROM t) SELECT {aggregate}(a) FROM d");
            assert_float_proof(&prove_equivalent(&cte, &cte, &opts));
        }
        for ty in ["INT64", "NUMERIC", "BIGNUMERIC"] {
            let result = prove_equivalent(&left, &right, &options(ty));
            assert!(result.proven(), "{result:?}");
            assert!(!result
                .assumptions
                .iter()
                .any(|a| a == FLOAT_AGGREGATION_ASSUMPTION));
        }
    }
}

#[test]
fn changed_float_reductions_do_not_reach_evaluators() {
    let opts = options("FLOAT64");
    for aggregate in ["SUM", "AVG"] {
        let direct = format!("SELECT {aggregate}(a) AS v FROM t");
        let ordered = format!("SELECT {aggregate}(a) AS v FROM (SELECT a FROM t ORDER BY a)");
        let union = format!(
            "SELECT {aggregate}(a) AS v FROM (SELECT a FROM t UNION ALL SELECT a FROM u) d"
        );
        for (left, right) in [
            (&direct, ordered.clone()),
            (&ordered, ordered.replace("ORDER BY a", "ORDER BY a DESC")),
            (&direct, format!("WITH d AS (SELECT a FROM t ORDER BY a) SELECT {aggregate}(a) AS v FROM d")),
            (&direct, format!("SELECT {aggregate}(x) AS v FROM (SELECT {aggregate}(a) AS x FROM t GROUP BY k) d")),
            (&direct, format!("SELECT {aggregate}(DISTINCT a) AS v FROM t")),
            (&union, format!("SELECT {aggregate}(a) AS v FROM (SELECT a FROM u UNION ALL SELECT a FROM t) d")),
            (&union, format!("SELECT {aggregate}(x) AS v FROM (SELECT {aggregate}(a) AS x FROM t UNION ALL SELECT {aggregate}(a) AS x FROM u) d")),
        ] {
            let result = prove_equivalent(left, &right, &opts);
            assert_eq!(result.status, EquivalenceStatus::Unknown, "{left} vs {right}: {result:?}");
            assert!(result.reason.contains("aggregation order"), "{result:?}");
            assert!(result.assumptions.is_empty());
            assert!(result.counterexample.is_none());
        }
    }
}

#[test]
fn arithmetic_opt_in_cannot_reassociate_float_inputs_behind_a_projection() {
    let opts = options("FLOAT64");
    let smt = SmtOptions {
        schema: opts.schema.as_ref(),
        exact_arithmetic: true,
        ..Default::default()
    };
    let from = "FROM (SELECT a FROM t UNION ALL SELECT a FROM u) d";
    let result = prove_equivalent_smt(
        &format!("SELECT SUM((a + 1) + 2) AS v {from}"),
        &format!("SELECT SUM(a + (1 + 2)) AS v {from}"),
        &smt,
    );
    assert_eq!(result.status, SmtStatus::Unknown, "{result:?}");
    assert!(result.reason.contains("aggregation order"));
}

#[test]
fn input_order_is_distinct_from_presentation_order() {
    let plain = "SELECT SUM(a) AS v FROM t";
    let ordered = "SELECT SUM(a) AS v FROM (SELECT a FROM t ORDER BY a)";
    let result = prove_equivalent(plain, ordered, &ProveOptions::default());
    assert_eq!(result.status, EquivalenceStatus::Unknown, "{result:?}");
    assert!(result.reason.contains("aggregation order"));
    assert!(prove_equivalent(plain, ordered, &options("INT64")).proven());
    assert_float_proof(&prove_equivalent(
        plain,
        &format!("{plain} ORDER BY v"),
        &options("FLOAT64"),
    ));
}
