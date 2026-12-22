//! Shared superset models for near-duplicate SELECTs, and minimizer moves that merge a table
//! onto a proven superset table. Every accepted rewrite is proved.

use std::collections::BTreeMap;

use kumosql_refactor::pipeline_equivalence::AdmissionPolicy;
use kumosql_refactor::shared_models::{
    near_duplicate_supersets_sql, NearDuplicateSuperset, NearSupersetOptions,
};
use kumosql_refactor::table_minimizer::{minimize_tables, verify_tables, MinimizeOptions};
use serde_json::{json, Map, Value};

fn supersets(models: &[(&str, &str)]) -> Vec<NearDuplicateSuperset> {
    let options = NearSupersetOptions {
        min_nodes: 6,
        ..NearSupersetOptions::default()
    };
    near_duplicate_supersets_sql(models.iter().map(|(n, s)| (*n, *s)), &options)
}

fn dump(groups: &[NearDuplicateSuperset]) -> String {
    serde_json::to_string_pretty(&groups.iter().map(|g| g.to_json()).collect::<Vec<_>>()).unwrap()
}

fn only(groups: &[NearDuplicateSuperset], kind: &str) -> NearDuplicateSuperset {
    let found: Vec<&NearDuplicateSuperset> = groups.iter().filter(|g| g.kind == kind).collect();
    assert_eq!(found.len(), 1, "{}", dump(groups));
    found[0].clone()
}

#[test]
fn extra_columns_share_a_superset_and_callers_project_a_subset() {
    let groups = supersets(&[
        (
            "orders_brief",
            "SELECT o.id, o.customer_id, o.amount FROM shop.orders AS o JOIN shop.customers AS c ON c.id = o.customer_id WHERE o.amount > 0",
        ),
        (
            "orders_wide",
            "SELECT o.id, o.customer_id, o.amount, c.region FROM shop.orders AS o JOIN shop.customers AS c ON c.id = o.customer_id WHERE o.amount > 0",
        ),
    ]);
    let group = only(&groups, "extra_columns");
    assert!(group.proven(), "{}", dump(&groups));
    assert_eq!(group.columns, vec!["id", "customer_id", "amount", "region"]);
    let shared = group.shared_sql.as_deref().unwrap();
    assert!(shared.contains("amount > 0"), "{shared}");
    for caller in &group.callers {
        assert_eq!(caller.status, "proven");
        let sql = caller.sql.as_deref().unwrap();
        assert!(sql.contains(&group.name), "{sql}");
        assert!(!sql.contains("WHERE"), "{sql}");
    }
}

#[test]
fn extra_filters_keep_residual_filters_in_the_callers() {
    let groups = supersets(&[
        (
            "orders_all",
            "SELECT o.id, o.customer_id, o.amount, o.status FROM shop.orders AS o WHERE o.amount > 0 AND o.customer_id IS NOT NULL",
        ),
        (
            "orders_big",
            "SELECT o.id, o.customer_id, o.amount, o.status FROM shop.orders AS o WHERE o.amount > 0 AND o.customer_id IS NOT NULL AND o.amount > 100",
        ),
    ]);
    let group = only(&groups, "extra_filters");
    assert!(group.proven(), "{}", dump(&groups));
    let big = group
        .callers
        .iter()
        .find(|c| c.occurrences.iter().any(|o| o.starts_with("orders_big")))
        .unwrap();
    assert_eq!(big.residual_filters, vec!["amount > 100"]);
    assert!(big.sql.as_deref().unwrap().contains("WHERE amount > 100"));
    // the shared model keeps only the common filters
    assert!(!group.shared_sql.as_deref().unwrap().contains("100"));
}

#[test]
fn extra_columns_and_filters_project_filter_columns_in_the_superset() {
    let groups = supersets(&[
        (
            "paid_brief",
            "SELECT o.id, o.customer_id, o.amount FROM shop.orders AS o WHERE o.amount > 0 AND o.customer_id IS NOT NULL",
        ),
        (
            "paid_wide",
            "SELECT o.id, o.customer_id, o.amount, o.created_at FROM shop.orders AS o WHERE o.amount > 0 AND o.customer_id IS NOT NULL AND o.channel = 'web'",
        ),
    ]);
    let group = only(&groups, "extra_columns_and_filters");
    assert!(group.proven(), "{}", dump(&groups));
    // the filter column is returned by the superset so the caller can filter on it
    assert!(
        group.columns.contains(&"channel".to_string()),
        "{}",
        dump(&groups)
    );
    assert!(group.columns.contains(&"created_at".to_string()));
    let wide = group
        .callers
        .iter()
        .find(|c| c.occurrences.iter().any(|o| o.starts_with("paid_wide")))
        .unwrap();
    assert_eq!(wide.residual_filters, vec!["channel = 'web'"]);
    // the caller returns its own columns only
    assert!(!wide.sql.as_deref().unwrap().contains("channel,"));
}

#[test]
fn literal_parameters_lift_the_column_and_widen_the_filter() {
    let groups = supersets(&[
        (
            "paid_orders",
            "SELECT o.id, o.customer_id, o.amount FROM shop.orders AS o WHERE o.status = 'paid' AND o.amount > 0",
        ),
        (
            "refunded_orders",
            "SELECT o.id, o.customer_id, o.amount FROM shop.orders AS o WHERE o.status = 'refunded' AND o.amount > 0",
        ),
    ]);
    let group = only(&groups, "literal_parameters");
    assert!(group.proven(), "{}", dump(&groups));
    assert!(group.columns.contains(&"status".to_string()));
    let widened = group.widened_filter.as_deref().unwrap();
    assert!(
        widened.contains("'paid'") && widened.contains("'refunded'"),
        "{widened}"
    );
    let paid = group
        .callers
        .iter()
        .find(|c| c.occurrences.iter().any(|o| o.starts_with("paid_orders")))
        .unwrap();
    let sql = paid.sql.as_deref().unwrap();
    assert!(sql.contains("status = 'paid'"), "{sql}");
    // the caller returns exactly the variant's columns
    let flat = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        flat.starts_with("SELECT id, customer_id, amount FROM"),
        "{sql}"
    );
}

#[test]
fn volatile_and_unfilterable_clusters_are_never_proposed() {
    let groups = supersets(&[
        (
            "sample_a",
            "SELECT o.id, o.customer_id, o.amount FROM shop.orders AS o WHERE RAND() < 0.5 AND o.amount > 0",
        ),
        (
            "sample_b",
            "SELECT o.id, o.customer_id, o.amount, o.status FROM shop.orders AS o WHERE RAND() < 0.5 AND o.amount > 0",
        ),
    ]);
    assert!(!groups.is_empty(), "the cluster is found");
    for g in &groups {
        assert!(!g.proven(), "{}", dump(&groups));
        assert!(g.shared_sql.is_none());
        assert!(g.callers.iter().all(|c| c.sql.is_none()));
    }
    assert_eq!(groups[0].reason_code.as_deref(), Some("volatile"));
    let distinct = supersets(&[
        (
            "d_a",
            "SELECT DISTINCT o.customer_id, o.status FROM shop.orders AS o WHERE o.amount > 0 AND o.id > 0",
        ),
        (
            "d_b",
            "SELECT DISTINCT o.customer_id, o.status, o.channel FROM shop.orders AS o WHERE o.amount > 0 AND o.id > 0",
        ),
    ]);
    // DISTINCT variants share the rows before deduplication and stay DISTINCT themselves
    let group = only(&distinct, "distinct_rows");
    assert!(group.proven(), "{}", dump(&distinct));
    assert!(!group.shared_sql.as_ref().unwrap().contains("DISTINCT"));
    assert!(group
        .callers
        .iter()
        .all(|c| c.sql.as_ref().unwrap().contains("SELECT DISTINCT")));
}

// ---------------------------------------------------------------------------------- minimizer

fn sources() -> Map<String, Value> {
    json!({
        "shop.orders": {"columns": {
            "id": "INT64", "customer_id": "INT64", "amount": "INT64", "status": "STRING",
            "region": "STRING", "channel": "STRING", "day": "DATE",
            "region_id": "INT64", "channel_id": "INT64"
        }, "key": ["id"]},
        "shop.customers": {"columns": {"id": "INT64", "name": "STRING", "region": "STRING", "region_id": "INT64"}, "key": ["id"]},
        "shop.events": {"columns": {"id": "INT64", "kind": "STRING", "day": "DATE"}, "key": ["id"]}
    })
    .as_object()
    .unwrap()
    .clone()
}

fn tables(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(n, s)| (n.to_string(), s.to_string()))
        .collect()
}

/// SUM can overflow, so a proof through one holds where both sides succeed: the error scope is
/// accepted, as `--admit` does.
fn options() -> MinimizeOptions {
    MinimizeOptions {
        sources: sources(),
        max_seconds: Some(120.0),
        admission: AdmissionPolicy {
            accept_error_scope: true,
            ..AdmissionPolicy::default()
        },
        ..MinimizeOptions::default()
    }
}

fn verified(input: &[(String, String)], result: &BTreeMap<String, String>, protect: &[String]) {
    let candidate: Vec<(String, String)> =
        result.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let proofs = verify_tables(input, &candidate, protect, &options()).unwrap();
    for name in protect {
        assert!(proofs[name].holds(), "{name}: {:?}", proofs[name]);
    }
}

#[test]
fn a_filtered_subset_table_merges_onto_its_superset() {
    let input = tables(&[
        (
            "all_orders",
            "SELECT id, customer_id, amount, status, region FROM shop.orders WHERE amount > 0",
        ),
        (
            "paid_orders",
            "SELECT id, customer_id, amount FROM shop.orders WHERE amount > 0 AND status = 'paid'",
        ),
        (
            "report_all",
            "SELECT region, SUM(amount) AS total FROM all_orders GROUP BY region",
        ),
        (
            "report_paid",
            "SELECT customer_id, SUM(amount) AS total FROM paid_orders GROUP BY customer_id",
        ),
        (
            "report_paid_count",
            "SELECT customer_id, COUNT(*) AS n FROM paid_orders GROUP BY customer_id",
        ),
    ]);
    // the superset is published; the filtered copy is an intermediate
    let protect: Vec<String> = vec![
        "all_orders".into(),
        "report_all".into(),
        "report_paid".into(),
        "report_paid_count".into(),
    ];
    let result = minimize_tables(&input, &protect, &options()).unwrap();
    let shown = serde_json::to_string_pretty(&result.to_json()).unwrap();
    assert!(
        result
            .moves
            .iter()
            .any(|m| m.starts_with("subsume paid_orders into all_orders")),
        "{shown}"
    );
    assert!(
        result.removed.contains(&"paid_orders".to_string()),
        "{shown}"
    );
    assert!(result.tables.contains_key("all_orders"));
    for name in &protect {
        assert!(result.proofs[name].holds(), "{shown}");
    }
    let paid = &result.tables["report_paid"];
    assert!(paid.contains("all_orders"), "{paid}");
    assert!(paid.contains("'paid'"), "{paid}");
    verified(&input, &result.tables, &protect);
}

#[test]
fn a_coarser_rollup_merges_onto_the_finer_grain_table() {
    // region and channel are INT64 ids: regrouping by a STRING key rests on its collation, a
    // premise the default policy does not admit
    let input = tables(&[
        (
            "daily_orders_by_region_channel",
            "SELECT o.day, c.region_id, o.channel_id, SUM(o.amount) AS amount, COUNT(*) AS orders \
             FROM shop.orders AS o JOIN shop.customers AS c ON c.id = o.customer_id \
             GROUP BY o.day, c.region_id, o.channel_id",
        ),
        (
            "daily_orders_by_region",
            "SELECT o.day, c.region_id, SUM(o.amount) AS amount, COUNT(*) AS orders \
             FROM shop.orders AS o JOIN shop.customers AS c ON c.id = o.customer_id \
             GROUP BY o.day, c.region_id",
        ),
        (
            "channel_report",
            "SELECT channel_id, SUM(amount) AS amount FROM daily_orders_by_region_channel GROUP BY channel_id",
        ),
        (
            "region_report",
            "SELECT day, region_id, amount, orders FROM daily_orders_by_region",
        ),
    ]);
    // the finer table is published; the coarser one is an intermediate. The fold would copy the
    // join into the report; the rollup over the finer table reads no join at all.
    let protect: Vec<String> = vec![
        "daily_orders_by_region_channel".into(),
        "channel_report".into(),
        "region_report".into(),
    ];
    let result = minimize_tables(&input, &protect, &options()).unwrap();
    let shown = serde_json::to_string_pretty(&result.to_json()).unwrap();
    assert!(
        result
            .moves
            .iter()
            .any(|m| m
                .starts_with("subsume daily_orders_by_region into daily_orders_by_region_channel")),
        "{shown}"
    );
    assert!(
        result
            .removed
            .contains(&"daily_orders_by_region".to_string()),
        "{shown}"
    );
    for name in &protect {
        assert!(result.proofs[name].holds(), "{shown}");
    }
    let report = &result.tables["region_report"];
    assert!(
        report.contains("daily_orders_by_region_channel"),
        "{report}"
    );
    assert!(report.contains("SUM(orders)"), "{report}");
    assert!(!report.contains("JOIN"), "{report}");
    verified(&input, &result.tables, &protect);
}

#[test]
fn tables_that_are_not_subsumed_are_never_merged() {
    // a filter the superset does not keep, a column it lacks, a non-additive rollup and a
    // volatile superset
    let input = tables(&[
        (
            "positive_orders",
            "SELECT id, customer_id, amount FROM shop.orders WHERE amount > 0",
        ),
        (
            "negative_orders",
            "SELECT id, customer_id, amount FROM shop.orders WHERE amount < 0",
        ),
        (
            "with_region",
            "SELECT id, region FROM shop.orders WHERE amount < 0",
        ),
        (
            "fine",
            "SELECT day, region, channel, COUNT(DISTINCT customer_id) AS buyers FROM shop.orders GROUP BY day, region, channel",
        ),
        (
            "coarse",
            "SELECT day, region, COUNT(DISTINCT customer_id) AS buyers FROM shop.orders GROUP BY day, region",
        ),
        (
            "sampled",
            "SELECT id, customer_id, amount, status FROM shop.orders WHERE RAND() < 2",
        ),
        (
            "paid",
            "SELECT id, customer_id, amount FROM shop.orders WHERE status = 'paid'",
        ),
        ("r1", "SELECT customer_id, SUM(amount) AS t FROM negative_orders GROUP BY customer_id"),
        ("r2", "SELECT customer_id, COUNT(*) AS n FROM negative_orders GROUP BY customer_id"),
        ("r3", "SELECT customer_id, SUM(amount) AS t FROM positive_orders GROUP BY customer_id"),
        ("r4", "SELECT region, COUNT(*) AS n FROM with_region GROUP BY region"),
        ("r5", "SELECT region, SUM(buyers) AS b FROM coarse GROUP BY region"),
        ("r6", "SELECT region, MAX(buyers) AS b FROM fine GROUP BY region"),
        ("r7", "SELECT customer_id, COUNT(*) AS n FROM sampled GROUP BY customer_id"),
        ("r8", "SELECT customer_id, SUM(amount) AS t FROM paid GROUP BY customer_id"),
        ("r9", "SELECT customer_id, MIN(amount) AS t FROM paid GROUP BY customer_id"),
    ]);
    let protect: Vec<String> = ["r1", "r2", "r3", "r4", "r5", "r6", "r7", "r8", "r9"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let options = MinimizeOptions {
        max_steps: Some(40),
        ..options()
    };
    let result = minimize_tables(&input, &protect, &options).unwrap();
    let shown = serde_json::to_string_pretty(&result.to_json()).unwrap();
    for bad in [
        "subsume negative_orders into positive_orders",
        "subsume with_region into",
        "subsume coarse into fine",
        "subsume paid into sampled",
    ] {
        assert!(
            !result.moves.iter().any(|m| m.starts_with(bad)),
            "{bad}: {shown}"
        );
    }
    for name in &protect {
        assert!(result.proofs[name].holds(), "{shown}");
    }
    verified(&input, &result.tables, &protect);
}

#[test]
fn near_duplicate_ctes_factor_into_a_proven_superset_table() {
    let body = |extra_col: &str, extra_filter: &str| {
        format!(
            "SELECT o.id, o.customer_id, o.amount{extra_col}, c.name, c.region AS customer_region \
             FROM shop.orders AS o JOIN shop.customers AS c ON c.id = o.customer_id \
             WHERE o.amount > 0 AND c.name IS NOT NULL{extra_filter}"
        )
    };
    let paid = format!(
        "WITH base AS ({}) SELECT customer_region, SUM(amount) AS total FROM base GROUP BY customer_region",
        body("", " AND o.status = 'paid'")
    );
    let refunded = format!(
        "WITH base AS ({}) SELECT customer_region, SUM(amount) AS total FROM base GROUP BY customer_region",
        body("", " AND o.status = 'refunded'")
    );
    let wide = format!(
        "WITH base AS ({}) SELECT customer_region, channel, COUNT(*) AS n FROM base GROUP BY customer_region, channel",
        body(", o.channel", " AND o.status = 'paid'")
    );
    let input = tables(&[
        ("paid_by_region", paid.as_str()),
        ("refunded_by_region", refunded.as_str()),
        ("paid_by_channel", wide.as_str()),
    ]);
    let protect: Vec<String> = input.iter().map(|(n, _)| n.clone()).collect();
    let options = MinimizeOptions {
        factor: true,
        ..options()
    };
    let result = minimize_tables(&input, &protect, &options).unwrap();
    let shown = serde_json::to_string_pretty(&result.to_json()).unwrap();
    assert!(
        result
            .moves
            .iter()
            .any(|m| m.starts_with("factor superset")),
        "{shown}"
    );
    assert_eq!(result.added.len(), 1, "{shown}");
    // the shared superset returns the parameter column (filtered by the disjunction of the
    // variants' constants, or not at all), and the callers filter on it
    let added = &result.tables[&result.added[0]];
    assert!(added.contains("status"), "{added}");
    assert!(
        result.tables["paid_by_region"].contains("'paid'"),
        "{shown}"
    );
    assert!(
        result.tables["refunded_by_region"].contains("'refunded'"),
        "{shown}"
    );
    for name in &protect {
        assert!(result.proofs[name].holds(), "{shown}");
    }
    verified(&input, &result.tables, &protect);
}
