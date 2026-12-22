use std::collections::{BTreeMap, BTreeSet};

use kumosql_analysis::model_reuse::*;
use kumosql_analysis::view_candidates;

fn options() -> ReuseOptions {
    ReuseOptions {
        schema: BTreeMap::from([
            (
                "orders".to_string(),
                vec![
                    "id".to_string(),
                    "amount".to_string(),
                    "region".to_string(),
                    "customer".to_string(),
                ],
            ),
            (
                "customers".to_string(),
                vec![
                    "customer".to_string(),
                    "name".to_string(),
                    "country".to_string(),
                ],
            ),
        ]),
        ..ReuseOptions::default()
    }
}

#[test]
fn reuse_does_not_merge_distinct_table_paths() {
    for table in ["Orders", "other.orders", "other.sales.orders"] {
        let query = format!("SELECT id FROM {table}");
        let reuse = rewrite_over_model(&query, "SELECT id FROM orders", &options());
        assert!(!reuse.rewritten(), "{table}: {reuse:#?}");
    }
}

#[test]
fn the_model_itself_answers_the_same_query() {
    let model = "SELECT id, amount FROM orders WHERE region = 1";
    let reuse = rewrite_over_model(
        "select ID, Amount from orders where region = 1",
        model,
        &options(),
    );
    assert!(reuse.rewritten(), "{reuse:#?}");
    assert_eq!(reuse.strategy.as_deref(), Some("same-as-model"));
    assert!(reuse.inlined_sql.as_ref().unwrap().contains("mv0"));
}

#[test]
fn extra_filter_and_column_subset_over_a_filtered_model() {
    let model = "SELECT id, amount, region FROM orders WHERE amount > 0";
    let query = "SELECT id FROM orders WHERE amount > 0 AND region = 3";
    let reuse = rewrite_over_model(query, model, &options());
    assert!(reuse.rewritten(), "{reuse:#?}");
    assert!(
        reuse.strategy.as_deref().unwrap().starts_with("spj"),
        "{reuse:?}"
    );
    let sql = reuse.sql.unwrap();
    assert!(sql.contains("mv0.region = 3"), "{sql}");
}

#[test]
fn a_model_that_drops_rows_the_query_needs_is_not_used() {
    let model = "SELECT id, amount FROM orders WHERE amount > 100";
    let query = "SELECT id FROM orders WHERE amount > 0";
    let reuse = rewrite_over_model(query, model, &options());
    assert!(!reuse.rewritten(), "{reuse:#?}");
    assert_eq!(reuse.status, "no_rewrite");
    assert!(reuse.candidates_tried >= 1);
}

#[test]
fn aggregate_query_at_the_models_grain_reads_its_columns() {
    let model = "SELECT region, customer, SUM(amount) AS total, COUNT(*) AS n FROM orders GROUP BY region, customer";
    let query =
        "SELECT region, customer, SUM(amount) AS total FROM orders GROUP BY region, customer";
    // a SUM can overflow, so the reuse is proved only where both queries succeed: reported, not
    // returned, unless the caller accepts that scope
    let strict = rewrite_over_model(query, model, &options());
    assert_eq!(strict.status, "proven_not_admitted", "{strict:#?}");
    let scoped = ReuseOptions {
        admission: kumosql_prover::admission::AdmissionPolicy {
            authorized_facts: false,
            accept_error_scope: true,
            authorized_column_types: false,
        },
        ..options()
    };
    let reuse = rewrite_over_model(query, model, &scoped);
    assert!(reuse.rewritten(), "{reuse:#?}");
    assert_eq!(reuse.strategy.as_deref(), Some("aggregate-same-grain"));
    let sql = reuse.sql.unwrap();
    assert!(sql.contains("mv0.total") && !sql.contains("SUM("), "{sql}");
}

#[test]
fn a_rollup_is_only_returned_when_proven() {
    // The proposer offers SUM(mv0.total) GROUP BY mv0.region; accepting it is the prover's call.
    let model = "SELECT region, customer, SUM(amount) AS total, COUNT(*) AS n FROM orders GROUP BY region, customer";
    let query = "SELECT region, SUM(amount) AS total FROM orders GROUP BY region";
    let reuse = rewrite_over_model(query, model, &options());
    assert!(reuse.candidates_tried >= 1);
    match reuse.status.as_str() {
        "rewritten" => {
            assert_eq!(reuse.strategy.as_deref(), Some("aggregate-rollup"));
            assert!(reuse.sql.unwrap().contains("SUM(mv0.total)"));
        }
        // the roll-up is proven, but rests on the undeclared column types
        "proven_not_admitted" => {
            assert_eq!(reuse.strategy.as_deref(), Some("aggregate-rollup"));
            assert!(reuse.sql.is_none(), "{reuse:#?}");
        }
        other => assert_eq!(other, "no_rewrite", "{reuse:#?}"),
    }
    // A wrong roll-up (MAX of partial sums) is never accepted.
    let wrong = check_replacement(
        query,
        model,
        "SELECT mv0.region, MAX(mv0.total) AS total FROM mv0 GROUP BY mv0.region",
        &options(),
    );
    assert_ne!(wrong.status, "proven");
}

#[test]
fn name_clash_and_bad_input_are_unsupported() {
    let reuse = rewrite_over_model("SELECT id FROM mv0", "SELECT id FROM orders", &options());
    assert_eq!(reuse.status, "unsupported");
    let reuse = rewrite_over_model("SELECT FROM ((", "SELECT id FROM orders", &options());
    assert_eq!(reuse.status, "unsupported");
    let reuse = rewrite_over_model(
        "SELECT id FROM orders",
        "SELECT id FROM orders LEFT JOIN customers USING (customer)",
        &options(),
    );
    assert_ne!(reuse.status, "rewritten");
}

#[test]
fn check_replacement_proves_and_refutes() {
    let model = "SELECT id, amount, region FROM orders WHERE amount > 0";
    let query = "SELECT id FROM orders WHERE amount > 0 AND region = 3";
    let good = check_replacement(
        query,
        model,
        "SELECT mv0.id FROM mv0 WHERE mv0.region = 3",
        &options(),
    );
    assert_eq!(good.status, "proven", "{good:#?}");
    let bad = check_replacement(
        query,
        model,
        "SELECT mv0.id FROM mv0 WHERE mv0.region = 4",
        &options(),
    );
    assert_ne!(bad.status, "proven", "{bad:#?}");
}

#[test]
fn view_candidates_are_mined_and_selected() {
    let schema = BTreeMap::from([
        (
            "orders".to_string(),
            vec![
                "id".to_string(),
                "amount".to_string(),
                "customer".to_string(),
            ],
        ),
        (
            "customers".to_string(),
            vec!["customer".to_string(), "country".to_string()],
        ),
        (
            "items".to_string(),
            vec!["order_id".to_string(), "sku".to_string()],
        ),
    ]);
    let queries = BTreeMap::from([
        ("q1".to_string(), "SELECT o.id, c.country FROM orders o JOIN customers c ON o.customer = c.customer".to_string()),
        ("q2".to_string(), "SELECT c.country, o.amount FROM customers c, orders o WHERE c.customer = o.customer AND o.amount > 5".to_string()),
        ("q3".to_string(), "SELECT i.sku FROM orders o JOIN items i ON i.order_id = o.id".to_string()),
    ]);
    let found = view_candidates::mine(&queries, &schema, 2, view_candidates::MAX_TABLES);
    assert_eq!(found.len(), 1, "{found:#?}");
    let candidate = &found[0];
    assert_eq!(candidate.queries.len(), 2);
    let sql = candidate.sql();
    assert!(
        sql.contains("customers AS t0") && sql.contains("orders AS t1"),
        "{sql}"
    );
    assert!(sql.contains("WHERE t0.customer = t1.customer"), "{sql}");
    let chosen = view_candidates::select(&found, 3);
    assert_eq!(chosen.len(), 1);
}

fn shape_schema() -> BTreeMap<String, Vec<String>> {
    BTreeMap::from([
        (
            "orders".to_string(),
            vec![
                "id".to_string(),
                "amount".to_string(),
                "customer".to_string(),
            ],
        ),
        (
            "customers".to_string(),
            vec!["customer".to_string(), "country".to_string()],
        ),
    ])
}

fn workload(items: &[(&str, &str)]) -> BTreeMap<String, String> {
    items
        .iter()
        .map(|(n, s)| (n.to_string(), s.to_string()))
        .collect()
}

const JOIN_ON: &str = "FROM orders o JOIN customers c ON o.customer = c.customer";

#[test]
fn cte_window_qualify_and_limit_queries_are_mined() {
    let queries = workload(&[
        ("q1", "WITH base AS (SELECT o.id, c.country FROM orders o JOIN customers c ON o.customer = c.customer) SELECT country FROM base"),
        ("q2", "SELECT o.id, ROW_NUMBER() OVER (PARTITION BY c.country ORDER BY o.amount) AS rn FROM orders o JOIN customers c ON o.customer = c.customer"),
        ("q3", "SELECT o.id, c.country FROM orders o JOIN customers c ON o.customer = c.customer QUALIFY ROW_NUMBER() OVER (PARTITION BY c.country ORDER BY o.id DESC) = 1"),
        ("q4", "SELECT o.id, c.country FROM orders o JOIN customers c ON o.customer = c.customer ORDER BY o.id LIMIT 10"),
        ("q5", "SELECT o.id FROM orders o JOIN customers c ON o.customer = c.customer"),
    ]);
    let mined = view_candidates::mine_report(&queries, &shape_schema(), 2, 4);
    assert!(mined.skips.is_empty(), "{:#?}", mined.skips);
    assert_eq!(mined.queries, 5);
    assert_eq!(mined.candidates.len(), 1, "{:#?}", mined.candidates);
    let candidate = &mined.candidates[0];
    assert_eq!(
        candidate.queries.iter().cloned().collect::<Vec<_>>(),
        vec!["q1", "q2", "q3", "q4", "q5"]
    );
    // The view is proposed for every shape, but no rewrite is proven for the ones that
    // filter, window or limit above the join.
    let limits: BTreeMap<&str, Vec<&str>> = candidate
        .rewrite_limits
        .iter()
        .map(|(q, f)| (q.as_str(), f.iter().map(String::as_str).collect()))
        .collect();
    assert_eq!(
        limits,
        BTreeMap::from([
            ("q1", vec!["with"]),
            ("q2", vec!["window"]),
            ("q3", vec!["qualify", "window"]),
            ("q4", vec!["limit"]),
        ])
    );
    // Columns the windows read are exposed by the view.
    let all: BTreeSet<&str> = candidate
        .columns
        .iter()
        .flatten()
        .map(String::as_str)
        .collect();
    assert!(all.is_superset(&BTreeSet::from(["amount", "country", "customer", "id"])));
    // The plain mining result is unchanged and deterministic.
    assert_eq!(
        view_candidates::mine(&queries, &shape_schema(), 2, 4),
        mined.candidates
    );
    assert_eq!(
        view_candidates::mine_report(&queries, &shape_schema(), 2, 4),
        mined
    );
}

#[test]
fn a_cte_name_is_not_a_table_of_a_shape() {
    let queries = workload(&[
        ("a", "WITH big AS (SELECT customer FROM orders WHERE amount > 5) SELECT c.country FROM customers c JOIN big b ON c.customer = b.customer"),
        ("b", "WITH big AS (SELECT customer FROM orders WHERE amount > 5) SELECT c.country FROM customers c JOIN big b ON c.customer = b.customer"),
    ]);
    let mined = view_candidates::mine_report(&queries, &shape_schema(), 2, 4);
    assert!(mined.skips.is_empty());
    assert!(
        mined
            .candidates
            .iter()
            .all(|c| !c.shape.tables.iter().any(|t| t == "big")),
        "{:#?}",
        mined.candidates
    );
}

#[test]
fn unsupported_queries_get_a_typed_skip_reason_without_sql() {
    let queries = workload(&[
        ("ok", &format!("SELECT o.id {JOIN_ON}")),
        ("union", "SELECT id FROM orders UNION ALL SELECT customer FROM customers"),
        ("right", "SELECT o.id FROM orders o RIGHT JOIN customers c ON o.customer = c.customer"),
        ("recursive", "WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 3) SELECT n FROM r"),
        ("broken", "SELEC secret_column FROM"),
        ("sub", "SELECT o.id FROM orders o JOIN customers c ON o.customer = c.customer WHERE o.amount > (SELECT MAX(amount) FROM orders)"),
        ("derived", "SELECT t.id FROM (SELECT id FROM orders) t JOIN customers c ON t.id = c.customer"),
        ("script", "SELECT 1; SELECT 2"),
    ]);
    let mined = view_candidates::mine_report(&queries, &shape_schema(), 1, 4);
    let skipped: BTreeMap<&str, &str> = mined
        .skips
        .iter()
        .map(|s| (s.query.as_str(), s.code.as_str()))
        .collect();
    assert_eq!(
        skipped,
        BTreeMap::from([
            ("union", "set_operation"),
            ("right", "outer_join"),
            ("recursive", "recursive_cte"),
            ("broken", "not_a_single_query"),
            ("sub", "subquery"),
            ("derived", "derived_table"),
            ("script", "not_a_single_query"),
        ])
    );
    let counts = mined.skipped_by_code();
    assert_eq!(counts.values().sum::<usize>(), 7);
    assert_eq!(counts["set_operation"], 1);
    assert_eq!(counts["not_a_single_query"], 2);
    for skip in &mined.skips {
        assert!(view_candidates::SKIP_CODES.contains(&skip.code.as_str()));
    }
    // A skip names the query and the code only: no SQL text.
    let text = serde_json::to_string(&mined.skips).unwrap();
    assert!(
        !text.contains("secret_column") && !text.contains("SELECT"),
        "{text}"
    );
    // The readable query still produces its candidate.
    assert_eq!(mined.candidates.len(), 1);
    assert_eq!(mined.candidates[0].queries.len(), 1);
}

/// An opaque model (a set operation) whose first branch has an unnamed output column: its output
/// names are unknown, so no candidate may read one of its columns by name.
#[test]
fn opaque_model_with_unnamed_outputs_does_not_panic() {
    let cases = [
        // an unnamed expression in the first branch of a UNION, matched by the query
        (
            "SELECT orders.amount + 1 FROM orders",
            "SELECT orders.amount + 1 FROM orders UNION ALL SELECT orders.id FROM orders",
        ),
        (
            "SELECT orders.id, orders.amount + 1 FROM orders",
            "SELECT orders.id, orders.amount + 1 FROM orders UNION ALL SELECT orders.id, orders.amount FROM orders",
        ),
        (
            "SELECT 1 + 1 FROM orders",
            "SELECT 1 + 1 FROM orders UNION ALL SELECT 3 FROM orders",
        ),
        // a wildcard branch next to a matched column
        (
            "SELECT orders.id FROM orders",
            "SELECT orders.id, * FROM orders UNION ALL SELECT orders.id, * FROM orders",
        ),
        // an opaque CTE model with an unnamed output
        (
            "SELECT o.amount + 1 FROM orders AS o",
            "WITH o AS (SELECT amount FROM orders) SELECT o.amount + 1 FROM o UNION ALL SELECT o.amount FROM o",
        ),
    ];
    for (query, model) in cases {
        let reuse = rewrite_over_model(query, model, &options());
        assert!(!reuse.rewritten(), "{query} over {model}: {reuse:#?}");
        assert!(reuse.sql.is_none(), "{query} over {model}: {reuse:#?}");
        assert!(
            reuse.model_columns.iter().all(|c| !c.is_empty()),
            "{reuse:#?}"
        );
    }
}

/// An opaque model with every output named is still read by those names.
#[test]
fn opaque_model_with_named_outputs_is_still_read_by_name() {
    let model = "SELECT orders.id AS k FROM orders UNION ALL SELECT orders.customer FROM orders";
    let reuse = rewrite_over_model(model, model, &options());
    assert!(reuse.rewritten(), "{reuse:#?}");
    assert_eq!(reuse.strategy.as_deref(), Some("same-as-model"));
    assert_eq!(reuse.sql.as_deref(), Some("SELECT mv0.k FROM mv0"));
    assert_eq!(reuse.model_columns, vec!["k".to_string()]);
}
