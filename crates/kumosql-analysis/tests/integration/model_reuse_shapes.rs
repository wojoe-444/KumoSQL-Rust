//! Model reuse over non-recursive CTEs, shared `LEFT JOIN` spines and `QUALIFY` dedup windows.
//! A rewrite is returned only when the prover proves it; every shape the reader still refuses has
//! a typed reason.

use std::collections::BTreeMap;

use kumosql_analysis::model_reuse::*;
use kumosql_analysis::view_candidates;
use kumosql_prover::admission::AdmissionPolicy;

fn names(columns: &[&str]) -> Vec<String> {
    columns.iter().map(|c| c.to_string()).collect()
}

/// `orders` (unique `id`) and `customers` (unique `customer`), with the join keys typed.
fn declared() -> ReuseOptions {
    ReuseOptions {
        schema: BTreeMap::from([
            (
                "orders".to_string(),
                names(&["id", "amount", "region", "customer"]),
            ),
            (
                "customers".to_string(),
                names(&["customer", "name", "country"]),
            ),
        ]),
        unique_keys: BTreeMap::from([
            ("orders".to_string(), vec![names(&["id"])]),
            ("customers".to_string(), vec![names(&["customer"])]),
        ]),
        types: BTreeMap::from([
            (
                "orders".to_string(),
                BTreeMap::from([
                    ("id".to_string(), "INT64".to_string()),
                    ("amount".to_string(), "INT64".to_string()),
                    ("region".to_string(), "INT64".to_string()),
                    ("customer".to_string(), "INT64".to_string()),
                ]),
            ),
            (
                "customers".to_string(),
                BTreeMap::from([
                    ("customer".to_string(), "INT64".to_string()),
                    ("name".to_string(), "STRING".to_string()),
                    ("country".to_string(), "STRING".to_string()),
                ]),
            ),
        ]),
        ..ReuseOptions::default()
    }
}

/// The same schema with no keys: nothing is declared unique.
fn undeclared() -> ReuseOptions {
    ReuseOptions {
        unique_keys: BTreeMap::new(),
        ..declared()
    }
}

/// Accept proofs that rest on declared keys and on both queries succeeding.
fn trusting(options: ReuseOptions) -> ReuseOptions {
    ReuseOptions {
        admission: AdmissionPolicy {
            authorized_facts: true,
            accept_error_scope: true,
            authorized_column_types: false,
        },
        ..options
    }
}

fn assert_rewritten(reuse: &ModelReuse) {
    assert!(reuse.rewritten(), "{reuse:#?}");
    assert!(
        reuse.sql.is_some() && reuse.inlined_sql.is_some(),
        "{reuse:#?}"
    );
    assert!(
        reuse.outcome.is_some() && reuse.admission.is_some(),
        "{reuse:#?}"
    );
}

// ------------------------------------------------------------------------------------- CTEs

const FILTERED_MODEL: &str = "SELECT id, amount, region FROM orders WHERE amount > 0";

#[test]
fn a_cte_query_is_read_as_the_block_it_defines() {
    let query = "WITH big AS (SELECT id, amount, region FROM orders WHERE amount > 0) \
                 SELECT id FROM big WHERE region = 3";
    let reuse = rewrite_over_model(query, FILTERED_MODEL, &declared());
    assert_rewritten(&reuse);
    assert!(
        reuse.strategy.as_deref().unwrap().starts_with("spj"),
        "{reuse:#?}"
    );
    assert!(
        reuse.sql.as_deref().unwrap().contains("mv0.region = 3"),
        "{reuse:#?}"
    );
    assert!(reuse.reason_code.is_none());
}

#[test]
fn queries_that_differ_only_in_cte_structure_get_the_same_replacement() {
    let plain = "SELECT id FROM orders WHERE amount > 0 AND region = 3";
    let with_cte = "WITH base AS (SELECT * FROM orders WHERE amount > 0), \
                    narrow AS (SELECT id, region FROM base) \
                    SELECT id FROM narrow WHERE region = 3";
    let derived_filter =
        "WITH o AS (SELECT id, region FROM orders WHERE region = 3 AND amount > 0) \
                          SELECT o.id FROM o";
    let a = rewrite_over_model(plain, FILTERED_MODEL, &declared());
    let b = rewrite_over_model(with_cte, FILTERED_MODEL, &declared());
    let c = rewrite_over_model(derived_filter, FILTERED_MODEL, &declared());
    for reuse in [&a, &b, &c] {
        assert_rewritten(reuse);
    }
    assert_eq!(a.sql, b.sql, "{a:#?}\n{b:#?}");
    assert_eq!(a.sql, c.sql, "{a:#?}\n{c:#?}");
}

#[test]
fn a_cte_read_twice_is_two_independent_copies() {
    // each reference reads its own copy of the CTE's table: the self-join is of the CTE with itself
    let query = "WITH o AS (SELECT id, amount, region FROM orders WHERE amount > 0) \
                 SELECT a.id, b.region FROM o a JOIN o b ON a.id = b.id";
    let model = "SELECT id, amount, region FROM orders WHERE amount > 0";
    let reuse = rewrite_over_model(query, model, &trusting(declared()));
    assert_ne!(reuse.status, "unsupported", "{reuse:#?}");
    assert!(reuse.candidates_tried >= 1, "{reuse:#?}");
    if reuse.rewritten() {
        // the model answers one copy; the other copy stays a table of the replacement
        let sql = reuse.sql.as_deref().unwrap();
        assert!(sql.contains("mv0") && sql.contains("orders"), "{sql}");
    }
}

#[test]
fn a_model_defined_with_a_cte_is_read_through_its_definition() {
    let model = "WITH o AS (SELECT id, amount, region FROM orders WHERE amount > 0) \
                 SELECT id, amount, region FROM o";
    let reuse = rewrite_over_model(
        "SELECT id FROM orders WHERE amount > 0 AND region = 3",
        model,
        &declared(),
    );
    assert_rewritten(&reuse);
    assert!(
        reuse.sql.as_deref().unwrap().contains("mv0.region = 3"),
        "{reuse:#?}"
    );
    // the proof is of the query against the model's own definition, CTE spliced
    assert!(
        !reuse.inlined_sql.as_deref().unwrap().contains("WITH"),
        "{reuse:#?}"
    );
}

#[test]
fn a_cte_with_a_join_and_a_computed_column_is_spliced() {
    let model = "SELECT o.id, o.amount, c.country FROM orders o JOIN customers c ON o.customer = c.customer";
    let query = "WITH oc AS (SELECT o.id AS id, o.amount * 2 AS twice, c.country AS country \
                 FROM orders o JOIN customers c ON o.customer = c.customer) \
                 SELECT id, twice FROM oc WHERE country = 'DE'";
    let reuse = rewrite_over_model(query, model, &trusting(declared()));
    assert_rewritten(&reuse);
    let sql = reuse.sql.as_deref().unwrap();
    assert!(
        sql.contains("mv0.amount * 2") && sql.contains("mv0.country = 'DE'"),
        "{sql}"
    );
}

#[test]
fn a_recursive_cte_is_refused_with_its_code() {
    let query = "WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 3) \
                 SELECT n FROM r";
    let reuse = rewrite_over_model(query, FILTERED_MODEL, &declared());
    assert_eq!(reuse.status, "unsupported", "{reuse:#?}");
    assert_eq!(
        reuse.reason_code.as_deref(),
        Some("recursive_cte"),
        "{reuse:#?}"
    );
    assert!(
        !reuse.reason.contains("unsupported construct"),
        "{reuse:#?}"
    );
    // a recursive CTE in the model is refused the same way
    let reuse = rewrite_over_model(
        "SELECT id FROM orders",
        "WITH RECURSIVE r AS (SELECT id FROM orders) SELECT id FROM r",
        &declared(),
    );
    assert_eq!(reuse.status, "unsupported", "{reuse:#?}");
    assert_eq!(
        reuse.reason_code.as_deref(),
        Some("recursive_cte"),
        "{reuse:#?}"
    );
}

#[test]
fn a_cte_that_aggregates_is_not_spliced_and_says_why() {
    let query = "WITH totals AS (SELECT region, SUM(amount) AS total FROM orders GROUP BY region) \
                 SELECT region FROM totals WHERE total > 10";
    let reuse = rewrite_over_model(query, FILTERED_MODEL, &declared());
    assert_ne!(reuse.status, "rewritten", "{reuse:#?}");
    assert_eq!(
        reuse.reason_code.as_deref(),
        Some("cte_not_inlinable"),
        "{reuse:#?}"
    );
}

#[test]
fn a_nondeterministic_cte_read_twice_is_not_spliced() {
    let query = "WITH r AS (SELECT id, RAND() AS x FROM orders) \
                 SELECT a.id FROM r a JOIN r b ON a.id = b.id WHERE a.x < b.x";
    let reuse = rewrite_over_model(query, "SELECT id FROM orders", &declared());
    assert_ne!(reuse.status, "rewritten", "{reuse:#?}");
    assert_eq!(
        reuse.reason_code.as_deref(),
        Some("cte_nondeterministic"),
        "{reuse:#?}"
    );
}

// ------------------------------------------------------------------------- LEFT JOIN spines

const SPINE_MODEL: &str = "SELECT o.id, o.amount, o.customer, c.country \
     FROM orders o LEFT JOIN customers c ON o.customer = c.customer";

#[test]
fn queries_over_the_same_left_join_spine_read_the_model() {
    let query = "SELECT o.id, c.country FROM orders o \
                 LEFT JOIN customers c ON o.customer = c.customer WHERE o.amount > 3";
    let reuse = rewrite_over_model(query, SPINE_MODEL, &declared());
    assert_rewritten(&reuse);
    let sql = reuse.sql.as_deref().unwrap();
    assert!(
        sql.contains("mv0.amount > 3") && !sql.contains("JOIN"),
        "{sql}"
    );
    // a different alias for the lookup is the same spine
    let aliased = "SELECT ord.id, cu.country FROM orders ord \
                   LEFT JOIN customers cu ON cu.customer = ord.customer WHERE ord.amount > 3";
    let again = rewrite_over_model(aliased, SPINE_MODEL, &declared());
    assert_rewritten(&again);
    assert_eq!(reuse.sql, again.sql);
}

#[test]
fn a_unique_lookup_the_query_does_not_read_does_not_change_the_rows() {
    // the model joins customers on its declared key; the query never reads it
    let query = "SELECT o.id, o.amount FROM orders o WHERE o.amount > 3";
    let reuse = rewrite_over_model(query, SPINE_MODEL, &trusting(declared()));
    assert_rewritten(&reuse);
    let sql = reuse.sql.as_deref().unwrap();
    assert!(sql.contains("mv0.amount > 3"), "{sql}");
    assert!(
        reuse
            .assumptions
            .iter()
            .any(|a| a.contains("unique in customers")),
        "{reuse:#?}"
    );
    // that rests on a declared key, so the default policy reports it without returning it
    let strict = rewrite_over_model(query, SPINE_MODEL, &declared());
    assert_eq!(strict.status, "proven_not_admitted", "{strict:#?}");
    assert!(strict.sql.is_none());
}

#[test]
fn a_lookup_the_model_lacks_is_joined_over_the_model() {
    let model = "SELECT o.id, o.amount, o.customer FROM orders o";
    let query = "SELECT o.id, c.country FROM orders o \
                 LEFT JOIN customers c ON o.customer = c.customer WHERE o.amount > 3";
    // joining the lookup over the model is the query's own join, so it needs no declared key
    for options in [declared(), undeclared()] {
        let reuse = rewrite_over_model(query, model, &options);
        assert_rewritten(&reuse);
        let sql = reuse.sql.as_deref().unwrap();
        assert!(
            sql.contains("LEFT JOIN customers AS c ON mv0.customer = c.customer"),
            "{sql}"
        );
    }
}

#[test]
fn members_with_and_without_the_lookup_share_one_spine_model() {
    // one model carries the spine; each member reads what it needs of it
    let with_lookup = "SELECT o.id, c.country FROM orders o \
                       LEFT JOIN customers c ON o.customer = c.customer WHERE o.region = 1";
    let without = "SELECT o.id, o.amount FROM orders o WHERE o.region = 1";
    let options = trusting(declared());
    let a = rewrite_over_model(with_lookup, SPINE_MODEL_WITH_REGION, &options);
    let b = rewrite_over_model(without, SPINE_MODEL_WITH_REGION, &options);
    assert_rewritten(&a);
    assert_rewritten(&b);
}

const SPINE_MODEL_WITH_REGION: &str = "SELECT o.id, o.amount, o.region, o.customer, c.country \
     FROM orders o LEFT JOIN customers c ON o.customer = c.customer";

#[test]
fn a_lookup_that_is_not_unique_keeps_the_conservative_answer() {
    // without a declared key the lookup may repeat an order, so the model has more rows
    let query = "SELECT o.id, o.amount FROM orders o WHERE o.amount > 3";
    let reuse = rewrite_over_model(query, SPINE_MODEL, &trusting(undeclared()));
    assert_ne!(reuse.status, "rewritten", "{reuse:#?}");
    assert!(reuse.sql.is_none());
    assert_eq!(reuse.status, "no_rewrite", "{reuse:#?}");
    assert_eq!(
        reuse.reason_code.as_deref(),
        Some("left_join_not_unique"),
        "{reuse:#?}"
    );
    // a key that does not cover the join column is no help either
    let wrong_key = ReuseOptions {
        unique_keys: BTreeMap::from([("customers".to_string(), vec![names(&["name"])])]),
        ..declared()
    };
    let reuse = rewrite_over_model(query, SPINE_MODEL, &trusting(wrong_key));
    assert_eq!(
        reuse.reason_code.as_deref(),
        Some("left_join_not_unique"),
        "{reuse:#?}"
    );
}

#[test]
fn a_model_that_filters_on_its_lookup_cannot_answer_a_query_without_it() {
    let model = "SELECT o.id, o.amount, c.country FROM orders o \
                 LEFT JOIN customers c ON o.customer = c.customer WHERE c.country = 'DE'";
    let reuse = rewrite_over_model("SELECT o.id FROM orders o", model, &trusting(declared()));
    assert_ne!(reuse.status, "rewritten", "{reuse:#?}");
    assert_eq!(
        reuse.reason_code.as_deref(),
        Some("left_join_unmatched"),
        "{reuse:#?}"
    );
}

#[test]
fn a_lookup_added_over_an_aggregating_model_is_refused() {
    let model = "SELECT region, SUM(amount) AS total FROM orders GROUP BY region";
    let query = "SELECT o.region, c.country, SUM(o.amount) AS total FROM orders o \
                 LEFT JOIN customers c ON o.customer = c.customer GROUP BY o.region, c.country";
    let reuse = rewrite_over_model(query, model, &declared());
    assert_ne!(reuse.status, "rewritten", "{reuse:#?}");
    assert_eq!(
        reuse.reason_code.as_deref(),
        Some("left_join_over_aggregate"),
        "{reuse:#?}"
    );
}

#[test]
fn an_inner_join_after_a_left_join_is_refused_with_its_code() {
    let query = "SELECT o.id FROM orders o LEFT JOIN customers c ON o.customer = c.customer \
                 JOIN orders p ON p.id = o.id";
    let reuse = rewrite_over_model(query, "SELECT id FROM orders", &declared());
    assert_eq!(
        reuse.reason_code.as_deref(),
        Some("left_join_order"),
        "{reuse:#?}"
    );
    // RIGHT and FULL joins stay unread
    let reuse = rewrite_over_model(
        "SELECT o.id FROM orders o RIGHT JOIN customers c ON o.customer = c.customer",
        "SELECT id FROM orders",
        &declared(),
    );
    assert_eq!(
        reuse.reason_code.as_deref(),
        Some("unsupported_join"),
        "{reuse:#?}"
    );
}

#[test]
fn queries_over_a_left_join_spine_cluster_into_a_view() {
    let schema = BTreeMap::from([
        ("orders".to_string(), names(&["id", "amount", "customer"])),
        ("items".to_string(), names(&["order_id", "sku"])),
        ("customers".to_string(), names(&["customer", "country"])),
    ]);
    let queries = BTreeMap::from([
        (
            "q1".to_string(),
            "SELECT o.id, i.sku, c.country FROM orders o JOIN items i ON i.order_id = o.id \
             LEFT JOIN customers c ON o.customer = c.customer"
                .to_string(),
        ),
        (
            "q2".to_string(),
            "SELECT i.sku, o.amount FROM orders o JOIN items i ON i.order_id = o.id \
             LEFT JOIN customers c ON o.customer = c.customer WHERE c.country = 'DE'"
                .to_string(),
        ),
    ]);
    let found = view_candidates::mine(&queries, &schema, 2, view_candidates::MAX_TABLES);
    assert_eq!(found.len(), 1, "{found:#?}");
    let sql = found[0].sql();
    // the view holds the inner join and the columns the LEFT JOIN's keys need
    assert!(
        sql.contains("items AS") && sql.contains("orders AS"),
        "{sql}"
    );
    assert!(!sql.contains("customers"), "{sql}");
    assert!(sql.contains("customer"), "{sql}");
}

// ------------------------------------------------------------------------------ QUALIFY

const DEDUP: &str = "ROW_NUMBER() OVER (PARTITION BY customer ORDER BY amount DESC, id) = 1";

fn dedup_model() -> String {
    format!("SELECT id, amount, customer, region FROM orders QUALIFY {DEDUP}")
}

#[test]
fn an_identical_dedup_window_reads_the_model() {
    let query = format!("SELECT id, amount FROM orders QUALIFY {DEDUP}");
    let reuse = rewrite_over_model(&query, &dedup_model(), &trusting(declared()));
    assert_rewritten(&reuse);
    let sql = reuse.sql.as_deref().unwrap();
    assert!(!sql.contains("QUALIFY") && sql.contains("mv0.id"), "{sql}");
    // proven where both queries succeed, and resting on the declared key that breaks ties
    assert!(
        reuse
            .assumptions
            .iter()
            .any(|a| a.contains("unique in orders")),
        "{reuse:#?}"
    );
    let strict = rewrite_over_model(&query, &dedup_model(), &declared());
    assert_eq!(strict.status, "proven_not_admitted", "{strict:#?}");
}

#[test]
fn an_unproven_dedup_window_is_never_returned() {
    // ties on `amount` are broken arbitrarily: the same dedup is not provably the same rows
    let model = "SELECT id, amount, customer FROM orders \
                 QUALIFY ROW_NUMBER() OVER (PARTITION BY customer ORDER BY amount DESC) = 1";
    let query = "SELECT id, amount FROM orders \
                 QUALIFY ROW_NUMBER() OVER (PARTITION BY customer ORDER BY amount DESC) = 1";
    let reuse = rewrite_over_model(query, model, &trusting(declared()));
    assert_ne!(reuse.status, "rewritten", "{reuse:#?}");
    assert!(reuse.sql.is_none(), "{reuse:#?}");
}

#[test]
fn a_query_dedups_over_a_model_without_qualify() {
    let model = "SELECT id, amount, customer, region FROM orders WHERE amount > 0";
    let query =
        format!("SELECT id, amount FROM orders WHERE amount > 0 AND region = 3 QUALIFY {DEDUP}");
    let reuse = rewrite_over_model(&query, model, &trusting(declared()));
    assert_rewritten(&reuse);
    let sql = reuse.sql.as_deref().unwrap();
    assert!(
        sql.contains("QUALIFY") && sql.contains("PARTITION BY mv0.customer"),
        "{sql}"
    );
    assert!(sql.contains("mv0.region = 3"), "{sql}");
}

#[test]
fn a_different_qualify_is_refused_with_its_code() {
    let query = "SELECT id, amount FROM orders \
                 QUALIFY ROW_NUMBER() OVER (PARTITION BY customer ORDER BY amount DESC, id) = 2";
    let reuse = rewrite_over_model(query, &dedup_model(), &trusting(declared()));
    assert_eq!(reuse.status, "no_rewrite", "{reuse:#?}");
    assert_eq!(
        reuse.reason_code.as_deref(),
        Some("qualify_differs"),
        "{reuse:#?}"
    );
    // another window spec is another QUALIFY
    let query = "SELECT id, amount FROM orders \
                 QUALIFY ROW_NUMBER() OVER (PARTITION BY region ORDER BY amount DESC, id) = 1";
    let reuse = rewrite_over_model(query, &dedup_model(), &trusting(declared()));
    assert_eq!(
        reuse.reason_code.as_deref(),
        Some("qualify_differs"),
        "{reuse:#?}"
    );
}

#[test]
fn a_model_that_dedups_cannot_answer_a_query_that_does_not() {
    let reuse = rewrite_over_model(
        "SELECT id, amount FROM orders",
        &dedup_model(),
        &trusting(declared()),
    );
    assert_eq!(reuse.status, "no_rewrite", "{reuse:#?}");
    assert_eq!(
        reuse.reason_code.as_deref(),
        Some("qualify_missing_in_query"),
        "{reuse:#?}"
    );
}

#[test]
fn a_filter_after_the_models_dedup_is_not_a_filter_before_it() {
    let query = format!("SELECT id, amount FROM orders WHERE region = 3 QUALIFY {DEDUP}");
    let reuse = rewrite_over_model(&query, &dedup_model(), &trusting(declared()));
    assert_eq!(reuse.status, "no_rewrite", "{reuse:#?}");
    assert_eq!(
        reuse.reason_code.as_deref(),
        Some("qualify_filter_conflict"),
        "{reuse:#?}"
    );
}

#[test]
fn qualify_over_an_aggregate_is_refused_with_its_code() {
    let query = "SELECT region, SUM(amount) AS total FROM orders GROUP BY region \
                 QUALIFY ROW_NUMBER() OVER (ORDER BY SUM(amount) DESC) = 1";
    let reuse = rewrite_over_model(
        query,
        "SELECT region, SUM(amount) AS total FROM orders GROUP BY region",
        &declared(),
    );
    assert_eq!(
        reuse.reason_code.as_deref(),
        Some("qualify_over_aggregate"),
        "{reuse:#?}"
    );
}

// ---------------------------------------------------------------------------------- codes

#[test]
fn reason_codes_serialize_and_round_trip() {
    let reuse = rewrite_over_model(
        "WITH RECURSIVE r AS (SELECT 1 AS n) SELECT n FROM r",
        FILTERED_MODEL,
        &declared(),
    );
    let json = serde_json::to_value(&reuse).unwrap();
    assert_eq!(json["reason_code"], "recursive_cte");
    let back: ModelReuse = serde_json::from_value(json).unwrap();
    assert_eq!(back.reason_code.as_deref(), Some("recursive_cte"));
    // a rewrite carries no code
    let ok = rewrite_over_model(
        "SELECT id FROM orders WHERE amount > 0",
        FILTERED_MODEL,
        &declared(),
    );
    assert!(serde_json::to_value(&ok)
        .unwrap()
        .get("reason_code")
        .is_none());
    // every code is distinct and snake_case
    let all: Vec<&str> = ReasonCode::ALL.iter().map(|c| c.as_str()).collect();
    let mut sorted = all.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), all.len());
    assert!(all
        .iter()
        .all(|c| c.chars().all(|ch| ch.is_ascii_lowercase() || ch == '_')));
}

#[test]
fn output_is_deterministic() {
    let query = "WITH o AS (SELECT id, amount, region, customer FROM orders WHERE amount > 0) \
                 SELECT o.id, c.country FROM o LEFT JOIN customers c ON o.customer = c.customer \
                 WHERE o.region = 3";
    let first = rewrite_over_model(query, SPINE_MODEL_WITH_REGION, &declared());
    for _ in 0..3 {
        assert_eq!(
            first,
            rewrite_over_model(query, SPINE_MODEL_WITH_REGION, &declared())
        );
    }
}

#[test]
fn a_cte_over_a_wildcard_and_an_unused_cte_are_read() {
    let query = "WITH o AS (SELECT * FROM orders), unused AS (SELECT customer FROM customers) \
                 SELECT id FROM o WHERE amount > 0";
    let reuse = rewrite_over_model(query, "SELECT id, amount FROM orders", &declared());
    assert_rewritten(&reuse);
    assert_eq!(
        reuse.sql.as_deref(),
        Some("SELECT mv0.id FROM mv0 WHERE mv0.amount > 0")
    );
}

#[test]
fn a_filtered_cte_on_the_nullable_side_of_a_left_join_filters_the_join() {
    // the CTE's filter is a condition of the join: orders without a matching German customer stay
    let query = "WITH de AS (SELECT customer, country FROM customers WHERE country = 'DE') \
                 SELECT o.id, de.country FROM orders o LEFT JOIN de ON o.customer = de.customer";
    let reuse = rewrite_over_model(query, "SELECT o.id, o.customer FROM orders o", &declared());
    assert_rewritten(&reuse);
    let sql = reuse.sql.as_deref().unwrap();
    assert!(
        sql.contains("LEFT JOIN customers") && sql.contains("'DE'"),
        "{sql}"
    );
    // a computed column on that side is not a plain column, so the CTE is not spliced there: the
    // query is read as a whole no longer, and only the part that reads `orders` is offered to
    // the prover, which proves it
    let computed = "WITH de AS (SELECT customer, 1 AS flag FROM customers) \
                    SELECT o.id, de.flag FROM orders o LEFT JOIN de ON o.customer = de.customer";
    let reuse = rewrite_over_model(
        computed,
        "SELECT o.id, o.customer FROM orders o",
        &declared(),
    );
    assert_rewritten(&reuse);
    assert_eq!(
        reuse.strategy.as_deref(),
        Some("partial:nested"),
        "{reuse:#?}"
    );
    assert!(
        reuse.sql.as_deref().unwrap().starts_with("WITH de AS"),
        "{reuse:#?}"
    );
}

#[test]
fn a_cte_spliced_next_to_other_tables_keeps_its_own_conditions() {
    let model = "SELECT o.id, o.amount, c.country FROM orders o JOIN customers c ON o.customer = c.customer";
    let query = "WITH big AS (SELECT id, customer FROM orders WHERE amount > 10) \
                 SELECT c.country, big.id FROM customers c JOIN big ON big.customer = c.customer";
    let reuse = rewrite_over_model(query, model, &trusting(declared()));
    assert_rewritten(&reuse);
    assert!(
        reuse.sql.as_deref().unwrap().contains("mv0.amount > 10"),
        "{reuse:#?}"
    );
}

#[test]
fn every_reason_is_a_stable_code_and_reads_no_sql() {
    let cases = [
        "WITH RECURSIVE r AS (SELECT 1 AS n) SELECT n FROM r",
        "WITH t AS (SELECT region, COUNT(*) AS n FROM orders GROUP BY region) SELECT region FROM t",
        "SELECT o.id FROM orders o RIGHT JOIN customers c ON o.customer = c.customer",
        "SELECT id FROM orders LIMIT 3",
        "SELECT id FROM orders UNION ALL SELECT id FROM orders",
    ];
    for query in cases {
        let reuse = rewrite_over_model(query, FILTERED_MODEL, &declared());
        let code = reuse
            .reason_code
            .as_deref()
            .unwrap_or_else(|| panic!("{query}: {reuse:#?}"));
        assert!(
            ReasonCode::ALL.iter().any(|c| c.as_str() == code),
            "{query}: {code}"
        );
        assert!(!reuse.reason.contains("FROM orders"), "{query}: {reuse:#?}");
    }
}
