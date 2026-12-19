use std::collections::BTreeMap;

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
