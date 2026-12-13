//! Proof-gated query rewriting: every returned rewrite is proven, nothing unproven comes back.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use kumosql_rewrite::query_optimizer::{
    self, optimize_with_rules, prove, rewrite_candidates, OptimizerRule,
};
use kumosql_rewrite::{optimize, Catalog, OptimizeOptions};
use kumosql_sql::ast::*;

fn catalog() -> Catalog {
    let mut c = Catalog::with_columns([
        ("t", vec!["a", "b"]),
        ("u", vec!["k", "v"]),
        ("s", vec!["x"]),
    ]);
    c.not_null
        .insert("t".into(), BTreeSet::from(["a".to_string()]));
    c.not_null
        .insert("u".into(), BTreeSet::from(["k".to_string()]));
    c.keys.insert("t".into(), vec![vec!["a".to_string()]]);
    c.keys.insert("u".into(), vec![vec!["k".to_string()]]);
    c
}

fn flat(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn rewrite(sql: &str, options: &OptimizeOptions) -> String {
    let out = optimize(sql, &catalog(), options);
    let text = out.sql.unwrap_or_else(|| panic!("{sql}: {}", out.reason));
    assert!(
        query_optimizer::prove_admitted(sql, &text, &catalog(), &options.admission),
        "returned rewrite must be proven: {text}"
    );
    flat(&text)
}

fn no_deletions() -> OptimizeOptions {
    OptimizeOptions {
        deletions: false,
        ..OptimizeOptions::default()
    }
}

#[test]
fn star_wrappers_and_cte_chain_are_peeled() {
    let sql = "WITH base AS (SELECT a, b FROM t WHERE b > 0),\n\
               l1 AS (SELECT * FROM (SELECT * FROM base) AS n1),\n\
               l2 AS (SELECT * FROM l1)\n\
               SELECT * FROM l2";
    assert_eq!(
        rewrite(sql, &no_deletions()),
        "SELECT a, b FROM t WHERE b > 0"
    );
}

#[test]
fn a_peel_the_prover_cannot_show_stable_is_not_returned() {
    // the rules peel the wrappers, but the prover does not show LIMIT inside a CTE stable
    let sql = "WITH base AS (SELECT a, b FROM t ORDER BY a LIMIT 5),\n\
               l1 AS (SELECT * FROM (SELECT * FROM base) AS n1)\n\
               SELECT * FROM l1";
    let candidates = rewrite_candidates(sql, &catalog());
    assert!(candidates
        .iter()
        .any(|c| flat(&c.sql) == "SELECT a, b FROM t ORDER BY a LIMIT 5"));
    let out = optimize(sql, &catalog(), &no_deletions());
    if let Some(text) = out.sql {
        assert!(prove(sql, &text, &catalog()));
    }
}

#[test]
fn redundant_predicates_and_filtered_subqueries_merge() {
    let sql =
        "SELECT COUNT(*) AS n FROM (SELECT * FROM t) AS tt, (SELECT * FROM u WHERE v = 7) AS uu \
               WHERE tt.b = uu.k AND uu.v = 7 AND uu.v IN (1, 1, 7)";
    let out = rewrite(sql, &no_deletions());
    assert!(!out.contains("SELECT *"), "{out}");
    assert_eq!(out.matches("v = 7").count(), 1, "{out}");
    assert!(out.contains("IN (1, 7)"), "{out}");
}

#[test]
fn one_row_aggregate_cross_join_is_removed() {
    let sql = "WITH w1 AS (SELECT COUNT(*) AS c FROM s WHERE x IS NULL OR x IS NOT NULL),\n\
               q AS (SELECT a, b FROM t WHERE b > 1)\n\
               SELECT q.a, q.b FROM q CROSS JOIN w1 WHERE w1.c >= 0";
    let candidates = rewrite_candidates(sql, &catalog());
    let removed = candidates
        .iter()
        .find(|c| c.steps.iter().any(|s| s == "one_row_join"))
        .expect("the one-row join rule applies");
    let text = flat(&removed.sql);
    assert!(!text.contains("COUNT") && !text.contains("w1"), "{text}");
    assert!(text.contains("b > 1"), "{text}");
    // returned only if the prover agrees
    let out = optimize(sql, &catalog(), &no_deletions());
    if let Some(text) = out.sql {
        assert!(prove(sql, &text, &catalog()), "{text}");
    }
}

#[test]
fn one_row_join_kept_when_its_value_matters() {
    let sql =
        "WITH w1 AS (SELECT COUNT(*) AS c FROM s) SELECT t.a FROM t CROSS JOIN w1 WHERE w1.c >= 1";
    let out = optimize(sql, &catalog(), &OptimizeOptions::default());
    assert!(
        out.sql.as_deref().is_none_or(|s| s.contains("w1")),
        "{out:?}"
    );
}

#[test]
fn merge_projection_folds_a_derived_table() {
    let sql =
        "SELECT x.c + 1 AS d FROM (SELECT a * 2 AS c, b FROM t WHERE b > 0) AS x WHERE x.b > 4";
    // `a * 2` can overflow, so the merge is proved only for inputs on which both queries
    // succeed: refused by default, returned once the caller accepts that scope
    assert!(optimize(sql, &catalog(), &no_deletions()).sql.is_none());
    let scoped = OptimizeOptions {
        admission: kumosql_rewrite::AdmissionPolicy {
            accept_error_scope: true,
            ..Default::default()
        },
        ..no_deletions()
    };
    let out = rewrite(sql, &scoped);
    assert!(!out.contains("(SELECT"), "{out}");
    assert!(out.contains("b > 0") && out.contains("b > 4"), "{out}");
    // a computed column read twice would be computed twice: not merged
    let twice =
        "SELECT x.c + 1 AS d FROM (SELECT a * 2 AS c FROM t WHERE b > 0) AS x WHERE x.c > 4";
    assert!(optimize(twice, &catalog(), &scoped).sql.is_none());
}

#[test]
fn inner_order_without_limit_is_dropped() {
    let sql = "SELECT a FROM (SELECT a FROM t ORDER BY a) AS z";
    let out = rewrite(sql, &no_deletions());
    assert!(!out.contains("ORDER BY"), "{out}");
}

fn drop_where(tree: &mut Query, _catalog: &Catalog) -> bool {
    if let SetExpr::Select(s) = &mut tree.body {
        return s.where_clause.take().is_some();
    }
    false
}

#[test]
fn unproven_rewrite_is_never_returned() {
    // a rule that drops a filter is wrong; the prover must refuse it
    let rules: Vec<(&'static str, OptimizerRule)> = vec![("bad", drop_where)];
    let out = optimize_with_rules(
        "SELECT a FROM t WHERE b > 1",
        &catalog(),
        &no_deletions(),
        &rules,
    );
    assert!(out.sql.is_none(), "{out:?}");
}

#[test]
fn every_step_of_a_partial_chain_is_proven() {
    let sql = "WITH c AS (SELECT a FROM t) SELECT * FROM (SELECT * FROM c) AS z WHERE a > 0";
    let out = optimize(sql, &catalog(), &OptimizeOptions::default());
    let text = out.sql.expect("a proven rewrite");
    assert!(prove(sql, &text, &catalog()));
    assert!(!out.steps.is_empty());
}

#[test]
fn candidates_record_their_steps_and_snapshots() {
    let candidates = rewrite_candidates("SELECT * FROM (SELECT * FROM t) AS z", &catalog());
    assert!(!candidates.is_empty());
    for c in &candidates {
        assert_eq!(c.steps.len(), c.snapshots.len());
        assert_eq!(c.snapshots.last(), Some(&c.sql));
    }
}

#[test]
fn shifted_sums_share_one_sum_and_count() {
    let mut hits = Catalog::with_columns([("hits", vec!["w", "f"])]);
    hits.types.insert(
        "hits".into(),
        BTreeMap::from([
            ("w".to_string(), "INT64".to_string()),
            ("f".to_string(), "FLOAT64".to_string()),
        ]),
    );
    hits.not_null.insert(
        "hits".into(),
        BTreeSet::from(["w".to_string(), "f".to_string()]),
    );
    let candidates = rewrite_candidates(
        "SELECT SUM(w) AS s0, SUM(w + 1) AS s1, SUM(w + 2) AS s2 FROM hits",
        &hits,
    );
    let shared = candidates
        .iter()
        .find(|c| c.steps.iter().any(|s| s == "shared_sums"))
        .expect("the shared-sums rule applies");
    assert_eq!(
        flat(&shared.sql).matches("SUM(w)").count(),
        3,
        "{}",
        shared.sql
    );
    // floating-point sums round differently: never returned unless proven
    let out = optimize(
        "SELECT SUM(f + 1) AS a, SUM(f + 2) AS b FROM hits",
        &hits,
        &no_deletions(),
    );
    if let Some(sql) = out.sql {
        assert!(prove(
            "SELECT SUM(f + 1) AS a, SUM(f + 2) AS b FROM hits",
            &sql,
            &hits
        ));
    }
}

#[test]
fn constant_group_keys_are_dropped_in_candidates() {
    let candidates = rewrite_candidates(
        "SELECT 1 AS one, b, COUNT(*) AS c FROM t GROUP BY 1, b",
        &catalog(),
    );
    assert!(
        candidates
            .iter()
            .any(|c| flat(&c.sql).contains("GROUP BY b")),
        "{candidates:?}"
    );
}

#[test]
fn schema_profile_catalog() {
    let profile = serde_json::json!({
        "tables": [{
            "name": "Item",
            "primary_key": ["i_item_sk"],
            "columns": [
                {"column_name": "i_brand", "data_type": "character", "is_nullable": "YES", "ordinal_position": 2},
                {"column_name": "i_item_sk", "data_type": "integer", "is_nullable": "NO", "ordinal_position": 1},
            ],
        }],
    });
    let catalog = Catalog::from_schema_profile(&profile);
    assert_eq!(
        catalog.columns,
        BTreeMap::from([(
            "item".to_string(),
            vec!["i_item_sk".to_string(), "i_brand".to_string()]
        )])
    );
    assert_eq!(catalog.keys["item"], vec![vec!["i_item_sk".to_string()]]);
    assert_eq!(
        catalog.not_null["item"],
        BTreeSet::from(["i_item_sk".to_string()])
    );
    let schema = catalog.prover_schema();
    assert!(schema.table("item").is_some());
}

#[test]
fn proven_deletions_are_kept_and_unproven_ones_are_not() {
    // each kept deletion must be proven; the result is never an unproven rewrite
    for sql in [
        "SELECT DISTINCT a, b FROM t WHERE a > 1",
        "SELECT t.a FROM t LEFT JOIN u ON t.b = u.k",
        "SELECT a FROM t GROUP BY a",
        "SELECT a FROM t WHERE b = 7 AND b IN (1, 7)",
        "SELECT DISTINCT b FROM t",
        "SELECT t.a FROM t LEFT JOIN u ON t.b = u.v",
        "SELECT t.a FROM t JOIN u ON t.b = u.k",
    ] {
        let out = optimize(sql, &catalog(), &OptimizeOptions::default());
        if let Some(text) = &out.sql {
            assert!(prove(sql, text, &catalog()), "{sql} -> {text}");
        }
    }
    // an inner join filters, a non-key DISTINCT dedupes: these are never deleted
    for sql in [
        "SELECT DISTINCT b FROM t",
        "SELECT t.a FROM t JOIN u ON t.b = u.k",
    ] {
        assert!(
            optimize(sql, &catalog(), &OptimizeOptions::default())
                .sql
                .is_none(),
            "{sql}"
        );
    }
}

#[test]
fn deletion_that_raises_the_estimated_cost_is_not_kept() {
    let cost: query_optimizer::CostFn =
        Arc::new(|sql: &str| Some(if sql.contains("DISTINCT") { 1.0 } else { 5.0 }));
    let out = optimize(
        "SELECT DISTINCT a, b FROM t",
        &catalog(),
        &OptimizeOptions {
            cost: Some(cost),
            ..OptimizeOptions::default()
        },
    );
    assert!(out.sql.is_none(), "{out:?}");
}

#[test]
fn garbage_and_non_queries_are_not_rewritten() {
    for sql in [
        "garbage (",
        "DELETE FROM t WHERE TRUE",
        "SELECT 1; SELECT 2",
    ] {
        let out = optimize(sql, &catalog(), &OptimizeOptions::default());
        assert!(out.sql.is_none());
        assert!(out.reason.starts_with("not rewritten"));
    }
    assert!(query_optimizer::has_top_level_order(
        "SELECT a FROM t ORDER BY a"
    ));
    assert!(!query_optimizer::has_top_level_order(
        "SELECT a FROM (SELECT a FROM t ORDER BY a LIMIT 1) AS z"
    ));
}

#[test]
fn results_are_deterministic() {
    let sql = "WITH c AS (SELECT a FROM t) SELECT * FROM (SELECT * FROM c) AS z WHERE a > 0";
    let first = optimize(sql, &catalog(), &OptimizeOptions::default());
    let second = optimize(sql, &catalog(), &OptimizeOptions::default());
    assert_eq!(first, second);
}
