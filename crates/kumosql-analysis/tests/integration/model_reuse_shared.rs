//! Model reuse over CTEs the splicer cannot read, shared between the query and the model, and
//! additive roll-ups of a finer pre-aggregated model. Synthetic `shop.orders`,
//! `shop.customers` and `shop.events` tables only.

use std::collections::BTreeMap;

use kumosql_analysis::model_reuse::*;
use kumosql_prover::admission::AdmissionPolicy;

fn names(columns: &[&str]) -> Vec<String> {
    columns.iter().map(|c| c.to_string()).collect()
}

fn typed(columns: &[(&str, &str)]) -> BTreeMap<String, String> {
    columns
        .iter()
        .map(|(c, t)| (c.to_string(), t.to_string()))
        .collect()
}

/// `shop.orders` (unique NOT NULL `order_id`), `shop.customers` (unique NOT NULL
/// `customer_id`) and `shop.events` (no key), every column typed.
fn shop() -> ReuseOptions {
    ReuseOptions {
        schema: BTreeMap::from([
            (
                "shop.orders".to_string(),
                names(&["order_id", "customer_id", "amount", "status", "region"]),
            ),
            (
                "shop.customers".to_string(),
                names(&["customer_id", "name", "country"]),
            ),
            (
                "shop.events".to_string(),
                names(&["event_id", "customer_id", "kind", "score"]),
            ),
        ]),
        not_null: BTreeMap::from([
            ("shop.orders".to_string(), names(&["order_id"])),
            ("shop.customers".to_string(), names(&["customer_id"])),
        ]),
        unique_keys: BTreeMap::from([
            ("shop.orders".to_string(), vec![names(&["order_id"])]),
            ("shop.customers".to_string(), vec![names(&["customer_id"])]),
        ]),
        types: BTreeMap::from([
            (
                "shop.orders".to_string(),
                typed(&[
                    ("order_id", "INT64"),
                    ("customer_id", "INT64"),
                    ("amount", "INT64"),
                    ("status", "STRING"),
                    ("region", "INT64"),
                ]),
            ),
            (
                "shop.customers".to_string(),
                typed(&[
                    ("customer_id", "INT64"),
                    ("name", "STRING"),
                    ("country", "STRING"),
                ]),
            ),
            (
                "shop.events".to_string(),
                typed(&[
                    ("event_id", "INT64"),
                    ("customer_id", "INT64"),
                    ("kind", "STRING"),
                    ("score", "FLOAT64"),
                ]),
            ),
        ]),
        ..ReuseOptions::default()
    }
}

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

#[track_caller]
fn assert_rewritten(reuse: &ModelReuse) {
    assert!(reuse.rewritten(), "{reuse:#?}");
    let sql = reuse.sql.as_deref().expect("a replacement");
    assert!(sql.contains("mv0"), "{reuse:#?}");
    assert!(!sql.contains(SHARED_PREFIX), "{reuse:#?}");
}

// ------------------------------------------------------------------------------ shared CTEs

const REGION_TOTALS: &str = "SELECT region, SUM(amount) AS total FROM shop.orders GROUP BY region";

#[test]
fn an_aggregating_cte_shared_with_the_model_is_read_as_one_relation() {
    let model = format!(
        "WITH totals AS ({REGION_TOTALS}) SELECT t.region, t.total FROM totals t WHERE t.total > 0"
    );
    // other CTE name, other aliases, a narrower filter over the same aggregate
    let query = "WITH per_region AS (SELECT o.region AS region, SUM(o.amount) AS total \
                 FROM shop.orders o GROUP BY o.region) \
                 SELECT p.region FROM per_region p WHERE p.total > 0 AND p.region = 3";
    let reuse = rewrite_over_model(query, &model, &trusting(shop()));
    assert_rewritten(&reuse);
    assert!(
        reuse.strategy.as_deref().unwrap().ends_with("+shared-cte"),
        "{reuse:#?}"
    );
    assert!(
        reuse.assumptions.iter().any(|a| a == SHARED_CTE_ASSUMPTION),
        "{reuse:#?}"
    );
    assert!(reuse.sql.as_deref().unwrap().contains("mv0.region = 3"));
}

#[test]
fn shared_ctes_with_renamed_outputs_align_by_position() {
    let model = "WITH dedup AS (SELECT DISTINCT customer_id AS cid FROM shop.orders) \
                 SELECT d.cid, c.country FROM dedup d JOIN shop.customers c ON d.cid = c.customer_id";
    let query = "WITH buyers AS (SELECT DISTINCT customer_id FROM shop.orders) \
                 SELECT b.customer_id FROM buyers b JOIN shop.customers c \
                 ON b.customer_id = c.customer_id WHERE c.country = 'DE'";
    let reuse = rewrite_over_model(query, model, &trusting(shop()));
    assert_rewritten(&reuse);
    let sql = reuse.sql.as_deref().unwrap();
    assert!(sql.contains("mv0.country = 'DE'"), "{sql}");
}

#[test]
fn a_union_cte_and_a_qualify_cte_are_shared() {
    let union = "SELECT customer_id FROM shop.orders UNION ALL SELECT customer_id FROM shop.events";
    let model = format!("WITH ids AS ({union}) SELECT customer_id FROM ids");
    let query = format!("WITH ids AS ({union}) SELECT customer_id FROM ids WHERE customer_id > 10");
    assert_rewritten(&rewrite_over_model(&query, &model, &trusting(shop())));

    // a deterministic dedup: the window orders by the unique key
    let latest = "SELECT order_id, customer_id, amount FROM shop.orders \
                  QUALIFY ROW_NUMBER() OVER (PARTITION BY customer_id ORDER BY order_id DESC) = 1";
    let model = format!("WITH latest AS ({latest}) SELECT customer_id, amount FROM latest");
    let query =
        format!("WITH last_order AS ({latest}) SELECT amount FROM last_order WHERE amount > 100");
    assert_rewritten(&rewrite_over_model(&query, &model, &trusting(shop())));
}

#[test]
fn ctes_that_are_not_equivalent_are_refused_with_a_clear_reason() {
    let model = format!("WITH totals AS ({REGION_TOTALS}) SELECT region, total FROM totals");
    // MAX instead of SUM: same shape, different relation
    let query =
        "WITH totals AS (SELECT region, MAX(amount) AS total FROM shop.orders GROUP BY region) \
                 SELECT region, total FROM totals";
    let reuse = rewrite_over_model(query, &model, &trusting(shop()));
    assert!(!reuse.rewritten(), "{reuse:#?}");
    assert_eq!(
        reuse.reason_code.as_deref(),
        Some("cte_not_inlinable"),
        "{reuse:#?}"
    );
    assert!(
        reuse
            .reason
            .contains("no CTE of the query was proven equivalent"),
        "{reuse:#?}"
    );
    // the reason names no identifier of the inputs
    assert!(!reuse.reason.contains("totals") && !reuse.reason.contains("amount"));
}

#[test]
fn a_tie_dependent_cte_is_never_shared() {
    // ORDER BY amount can tie: two runs may keep different rows per customer
    let pick = "SELECT order_id, customer_id FROM shop.orders \
                QUALIFY ROW_NUMBER() OVER (PARTITION BY customer_id ORDER BY amount) = 1";
    let model = format!("WITH pick AS ({pick}) SELECT order_id, customer_id FROM pick");
    let query = format!("WITH pick AS ({pick}) SELECT order_id FROM pick");
    let reuse = rewrite_over_model(&query, &model, &trusting(shop()));
    assert!(!reuse.rewritten(), "{reuse:#?}");
    assert_ne!(reuse.status, "proven_not_admitted", "{reuse:#?}");
}

#[test]
fn a_volatile_cte_is_never_shared() {
    let sample = "SELECT customer_id FROM shop.orders WHERE RAND() < 0.5 GROUP BY customer_id";
    let model = format!("WITH s AS ({sample}) SELECT customer_id FROM s");
    let query = format!("WITH s AS ({sample}) SELECT customer_id FROM s");
    let reuse = rewrite_over_model(&query, &model, &trusting(shop()));
    assert!(!reuse.rewritten(), "{reuse:#?}");
}

#[test]
fn a_shared_relation_rewrite_is_judged_by_the_callers_policy() {
    // the body proof itself is unconditional, so the default policy can admit the rewrite
    let model = format!("WITH totals AS ({REGION_TOTALS}) SELECT region, total FROM totals");
    let query =
        format!("WITH totals AS ({REGION_TOTALS}) SELECT region FROM totals WHERE total > 5");
    let strict = rewrite_over_model(&query, &model, &shop());
    let trusted = rewrite_over_model(&query, &model, &trusting(shop()));
    assert_rewritten(&trusted);
    assert!(
        matches!(strict.status.as_str(), "rewritten" | "proven_not_admitted"),
        "{strict:#?}"
    );
    assert!(strict.admission.is_some(), "{strict:#?}");
}

// --------------------------------------------------------------------------------- roll-ups

const FINE: &str = "SELECT region, customer_id, SUM(amount) AS total, COUNT(*) AS n, \
                    COUNTIF(status = 'paid') AS paid, MIN(amount) AS lo, MAX(amount) AS hi, \
                    COUNT(DISTINCT status) AS statuses \
                    FROM shop.orders GROUP BY region, customer_id";

#[test]
fn sum_count_min_max_roll_up_to_a_coarser_grain() {
    let query = "SELECT region, SUM(amount) AS total, COUNT(*) AS n, MIN(amount) AS lo, \
                 MAX(amount) AS hi FROM shop.orders GROUP BY region";
    let reuse = rewrite_over_model(query, FINE, &trusting(shop()));
    assert_rewritten(&reuse);
    assert_eq!(reuse.strategy.as_deref(), Some("aggregate-rollup"));
    let sql = reuse.sql.as_deref().unwrap();
    for part in [
        "SUM(mv0.total)",
        "SUM(mv0.n)",
        "MIN(mv0.lo)",
        "MAX(mv0.hi)",
        "GROUP BY mv0.region",
    ] {
        assert!(sql.contains(part), "{part}: {sql}");
    }
}

#[test]
fn countif_rolls_up_as_a_sum_of_counts() {
    let query = "SELECT customer_id, COUNTIF(status = 'paid') AS paid FROM shop.orders \
                 GROUP BY customer_id";
    let reuse = rewrite_over_model(query, FINE, &trusting(shop()));
    assert_rewritten(&reuse);
    assert!(reuse.sql.as_deref().unwrap().contains("SUM(mv0.paid)"));
}

#[test]
fn a_global_count_rolls_up_with_coalesce() {
    // SUM of no counts is NULL where COUNT(*) of no rows is 0
    let reuse = rewrite_over_model(
        "SELECT COUNT(*) AS n, SUM(amount) AS total FROM shop.orders",
        FINE,
        &trusting(shop()),
    );
    assert_rewritten(&reuse);
    let sql = reuse.sql.as_deref().unwrap();
    assert!(sql.contains("COALESCE(SUM(mv0.n), 0)"), "{sql}");
    assert!(sql.contains("SUM(mv0.total)"), "{sql}");
    // a bare SUM of the counts is not the count
    let wrong = check_replacement(
        "SELECT COUNT(*) AS n FROM shop.orders",
        FINE,
        "SELECT SUM(mv0.n) AS n FROM mv0",
        &trusting(shop()),
    );
    assert_ne!(wrong.status, "proven", "{wrong:#?}");
}

#[test]
fn a_rollup_with_a_filter_on_a_key_is_proven() {
    let query = "SELECT region, SUM(amount) AS total FROM shop.orders \
                 WHERE customer_id = 7 GROUP BY region";
    let reuse = rewrite_over_model(query, FINE, &trusting(shop()));
    assert_rewritten(&reuse);
    assert!(reuse
        .sql
        .as_deref()
        .unwrap()
        .contains("mv0.customer_id = 7"));
}

#[test]
fn non_additive_aggregates_never_roll_up() {
    for query in [
        // a distinct count over coarser groups is not the sum of finer distinct counts
        "SELECT region, COUNT(DISTINCT status) AS statuses FROM shop.orders GROUP BY region",
        "SELECT region, AVG(amount) AS mean FROM shop.orders GROUP BY region",
        "SELECT region, STDDEV(amount) AS spread FROM shop.orders GROUP BY region",
    ] {
        let reuse = rewrite_over_model(query, FINE, &trusting(shop()));
        assert!(!reuse.rewritten(), "{query}: {reuse:#?}");
    }
    // wrong roll-ups proposed by hand are refused
    for replacement in [
        "SELECT mv0.region, SUM(mv0.statuses) AS statuses FROM mv0 GROUP BY mv0.region",
        "SELECT mv0.region, MAX(mv0.statuses) AS statuses FROM mv0 GROUP BY mv0.region",
    ] {
        let check = check_replacement(
            "SELECT region, COUNT(DISTINCT status) AS statuses FROM shop.orders GROUP BY region",
            FINE,
            replacement,
            &trusting(shop()),
        );
        assert_ne!(check.status, "proven", "{replacement}: {check:#?}");
    }
}

#[test]
fn a_distinct_count_of_a_finer_grouping_key_rolls_up() {
    // the distinct customers of a region are the distinct customer keys of its finer groups
    let query =
        "SELECT region, COUNT(DISTINCT customer_id) AS buyers FROM shop.orders GROUP BY region";
    let reuse = rewrite_over_model(query, FINE, &trusting(shop()));
    assert_rewritten(&reuse);
    assert!(reuse
        .sql
        .as_deref()
        .unwrap()
        .contains("COUNT(DISTINCT mv0.customer_id)"));
}

#[test]
fn a_float_sum_is_not_reassociated() {
    let model = "SELECT kind, customer_id, SUM(score) AS total FROM shop.events \
                 GROUP BY kind, customer_id";
    let query = "SELECT kind, SUM(score) AS total FROM shop.events GROUP BY kind";
    let reuse = rewrite_over_model(query, model, &trusting(shop()));
    assert!(!reuse.rewritten(), "{reuse:#?}");
}
