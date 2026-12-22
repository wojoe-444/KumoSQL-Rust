use std::collections::{BTreeMap, BTreeSet};

use kumosql_analysis::duplicates::*;
use kumosql_sql::{parse_query, Query};

const BASE: &str = "SELECT o.id, o.customer_id, o.amount, o.created_at FROM `proj.raw.orders` AS o JOIN `proj.raw.customers` AS c ON o.customer_id = c.id WHERE o.amount > 0";

fn parsed(items: &[(&str, String)]) -> BTreeMap<String, Query> {
    items
        .iter()
        .map(|(k, sql)| {
            (
                k.to_string(),
                parse_query(sql).unwrap_or_else(|e| panic!("{sql}: {e}")),
            )
        })
        .collect()
}

fn near(items: &[(&str, String)]) -> Vec<NearDuplicateCluster> {
    find_near_duplicates(&parsed(items), &NearOptions::default())
}

fn drifted() -> Vec<(&'static str, String)> {
    vec![
        (
            "proj.mart.a",
            format!("WITH base AS ({BASE}) SELECT id, amount FROM base"),
        ),
        (
            "proj.mart.b",
            format!("WITH us AS ({BASE} AND c.country = 'US') SELECT id FROM us"),
        ),
        (
            "proj.mart.c",
            format!(
                "SELECT id, status FROM ({}) AS s",
                BASE.replace("o.created_at", "o.created_at, o.status")
            ),
        ),
    ]
}

#[test]
fn drifted_copies_cluster_with_their_differences() {
    let clusters = near(&drifted());
    assert_eq!(
        clusters.len(),
        1,
        "{:#?}",
        clusters.iter().map(|c| c.to_json()).collect::<Vec<_>>()
    );
    let cluster = &clusters[0];
    assert_eq!(
        cluster.kind,
        "extra_columns_and_filters",
        "{:#}",
        cluster.to_json()
    );
    let locations: BTreeSet<(String, String)> = cluster
        .variants
        .iter()
        .flat_map(|v| v.occurrences.iter().cloned())
        .collect();
    let expected: BTreeSet<(String, String)> = [
        ("proj.mart.a", "cte:base"),
        ("proj.mart.b", "cte:us"),
        ("proj.mart.c", "subquery:s"),
    ]
    .iter()
    .map(|(a, b)| (a.to_string(), b.to_string()))
    .collect();
    assert_eq!(locations, expected);
    assert_eq!(
        cluster.representative.occurrences,
        vec![("proj.mart.a".to_string(), "cte:base".to_string())]
    );
    let by_model: BTreeMap<String, &NearDuplicateVariant> = cluster
        .variants
        .iter()
        .map(|v| (v.occurrences[0].0.clone(), v))
        .collect();
    let b: Vec<(String, String, Option<String>)> = by_model["proj.mart.b"]
        .differences
        .iter()
        .map(|d| (d.clause.clone(), d.change.clone(), d.variant.clone()))
        .collect();
    assert_eq!(
        b,
        vec![(
            "where".into(),
            "added".into(),
            Some("c.country = 'US'".into())
        )]
    );
    assert_eq!(
        by_model["proj.mart.b"].residual_filters,
        vec!["country = 'US'"]
    );
    let c: Vec<(String, String, Option<String>)> = by_model["proj.mart.c"]
        .differences
        .iter()
        .map(|d| (d.clause.clone(), d.change.clone(), d.variant.clone()))
        .collect();
    assert_eq!(
        c,
        vec![("columns".into(), "added".into(), Some("o.status".into()))]
    );
    let shared = parse_query(cluster.shared_sql.as_ref().unwrap()).unwrap();
    let names = shared.output_names().unwrap();
    assert_eq!(
        names,
        vec![
            "id",
            "customer_id",
            "amount",
            "created_at",
            "status",
            "country"
        ]
    );
    let sql = cluster.shared_sql.as_ref().unwrap();
    assert!(sql.ends_with("WHERE o.amount > 0"), "{sql}");
}

#[test]
fn constants_that_differ_become_query_parameters() {
    let template = "SELECT customer_id, SUM(amount) AS total, COUNT(*) AS n FROM `proj.raw.orders` WHERE status = '{status}' AND region = 'EU' GROUP BY customer_id LIMIT {limit}";
    let make = |s: &str, l: &str| template.replace("{status}", s).replace("{limit}", l);
    let clusters = near(&[
        ("paid", make("paid", "100")),
        ("refunded", make("refunded", "50")),
        ("void", make("void", "100")),
    ]);
    assert_eq!(clusters.len(), 1);
    let cluster = &clusters[0];
    assert_eq!(
        cluster.kind,
        "literal_parameters",
        "{:#}",
        cluster.to_json()
    );
    let params: Vec<(String, String)> = cluster
        .parameters
        .iter()
        .map(|p| (p.name.clone(), p.r#type.clone()))
        .collect();
    assert_eq!(
        params,
        vec![
            ("status".into(), "STRING".into()),
            ("limit".into(), "INT64".into())
        ]
    );
    let mut values: Vec<String> = cluster.parameters[0].values.values().cloned().collect();
    values.sort();
    assert_eq!(values, vec!["'paid'", "'refunded'", "'void'"]);
    let sql = cluster.shared_sql.as_ref().unwrap();
    assert!(sql.contains("status = @status"), "{sql}");
    assert!(sql.contains("LIMIT @limit"), "{sql}");
    assert!(sql.contains("region = 'EU'"), "{sql}");
}

#[test]
fn extra_filter_after_aggregation_gets_no_shared_sql() {
    let aggregate = "SELECT customer_id, region, SUM(amount) AS total, COUNT(*) AS n, MAX(created_at) AS last_order FROM `proj.raw.orders` WHERE amount > 0 GROUP BY customer_id, region";
    let clusters = near(&[
        ("a", aggregate.to_string()),
        (
            "b",
            aggregate.replace("WHERE amount > 0", "WHERE amount > 0 AND status = 'paid'"),
        ),
    ]);
    assert_eq!(clusters.len(), 1);
    assert_eq!(clusters[0].kind, "grouped_filters");
    assert!(
        clusters[0].reason.contains("aggregate"),
        "{}",
        clusters[0].reason
    );
    assert!(clusters[0].shared_sql.is_none());
    assert!(clusters[0].variants.iter().any(|v| v
        .differences
        .iter()
        .any(|d| d.clause == "where" && d.change == "added")));
}

#[test]
fn filter_on_a_column_hidden_by_an_output_name_gets_no_shared_sql() {
    let clusters = near(&[
        ("a", BASE.to_string()),
        ("b", format!("{BASE} AND c.id > 10")),
    ]);
    assert_eq!(clusters.len(), 1);
    assert_eq!(clusters[0].kind, "unabsorbable_filters");
    assert!(clusters[0].shared_sql.is_none());
}

#[test]
fn exact_copies_and_unrelated_queries_are_not_near_duplicates() {
    let clusters = near(&[
        ("a", BASE.to_string()),
        ("b", BASE.to_string()),
        (
            "c",
            "SELECT user_id, MAX(ts) AS last_seen FROM `proj.raw.events` GROUP BY user_id HAVING COUNT(*) > 3".to_string(),
        ),
    ]);
    assert!(clusters.is_empty());
}

#[test]
fn wrapper_is_not_a_near_duplicate_of_the_query_it_wraps() {
    let clusters = near(&[
        (
            "a",
            format!("WITH x AS ({BASE}) SELECT id, customer_id, amount, created_at FROM x"),
        ),
        ("b", BASE.replace("o.amount > 0", "o.amount >= 0")),
    ]);
    assert_eq!(
        clusters.len(),
        1,
        "{:#?}",
        clusters.iter().map(|c| c.to_json()).collect::<Vec<_>>()
    );
    let locations: BTreeSet<(String, String)> = clusters[0]
        .variants
        .iter()
        .flat_map(|v| v.occurrences.iter().cloned())
        .collect();
    assert_eq!(
        locations,
        [
            ("a".to_string(), "cte:x".to_string()),
            ("b".to_string(), "query".to_string())
        ]
        .into_iter()
        .collect()
    );
}

#[test]
fn outer_queries_that_differ_only_inside_a_cte_are_reported_once() {
    let outer = |inner: &str| {
        format!("WITH x AS ({inner}) SELECT id, customer_id, SUM(amount) AS total FROM x GROUP BY id, customer_id")
    };
    let clusters = find_near_duplicates(
        &parsed(&[
            ("a", outer(BASE)),
            ("b", outer(&format!("{BASE} AND c.country = 'US'"))),
        ]),
        &NearOptions {
            min_nodes: 5,
            ..NearOptions::default()
        },
    );
    assert_eq!(
        clusters.len(),
        1,
        "{:#?}",
        clusters.iter().map(|c| c.to_json()).collect::<Vec<_>>()
    );
    let locations: BTreeSet<String> = clusters[0]
        .variants
        .iter()
        .flat_map(|v| v.occurrences.iter().map(|o| o.1.clone()))
        .collect();
    assert_eq!(locations, ["cte:x".to_string()].into_iter().collect());
}

#[test]
fn minhash_banding_finds_the_same_clusters_as_exhaustive_search() {
    let mut items: Vec<(String, String)> = (0..6)
        .map(|i| {
            (
                format!("m{i}"),
                BASE.replace("o.amount > 0", &format!("o.amount > {i}")),
            )
        })
        .collect();
    items.push((
        "other".into(),
        "SELECT user_id, MAX(ts) AS last_seen FROM `proj.raw.events` GROUP BY user_id".into(),
    ));
    let refs: Vec<(&str, String)> = items.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    let p = parsed(&refs);
    let exhaustive = find_near_duplicates(&p, &NearOptions::default());
    let banded = find_near_duplicates(
        &p,
        &NearOptions {
            exhaustive_limit: 0,
            ..NearOptions::default()
        },
    );
    let a: Vec<_> = exhaustive.iter().map(|c| c.to_json()).collect();
    let b: Vec<_> = banded.iter().map(|c| c.to_json()).collect();
    assert_eq!(a, b);
    assert_eq!(exhaustive[0].variants.len(), 6);
}

#[test]
fn derived_table_wrapper_around_a_copy_is_found() {
    let clusters = near(&[
        (
            "proj.mart.a",
            format!("SELECT id FROM ({BASE}) AS s WHERE id IS NOT NULL"),
        ),
        (
            "proj.mart.b",
            format!("SELECT id FROM ({BASE} AND o.amount < 99) AS s WHERE id IS NOT NULL"),
        ),
    ]);
    assert!(clusters.iter().any(|c| {
        let models: BTreeSet<String> = c
            .variants
            .iter()
            .flat_map(|v| v.occurrences.iter().map(|o| o.0.clone()))
            .collect();
        models
            == ["proj.mart.a".to_string(), "proj.mart.b".to_string()]
                .into_iter()
                .collect()
    }));
}

#[test]
fn copies_with_renamed_aliases_and_flipped_comparisons_still_get_a_shared_model() {
    let renamed = "SELECT x.id, x.customer_id, x.amount, x.created_at FROM `proj.raw.orders` AS x JOIN `proj.raw.customers` AS k ON x.customer_id = k.id WHERE 0 < x.amount AND 'US' = k.country";
    let clusters = near(&[("a", BASE.to_string()), ("b", renamed.to_string())]);
    assert_eq!(clusters.len(), 1);
    let cluster = &clusters[0];
    assert_eq!(cluster.kind, "extra_filters", "{:#}", cluster.to_json());
    assert!(cluster.shared_sql.is_some());
    let residuals: Vec<Vec<String>> = cluster
        .variants
        .iter()
        .map(|v| v.residual_filters.clone())
        .collect();
    assert_eq!(residuals, vec![vec![], vec!["country = 'US'".to_string()]]);
}

#[test]
fn logic_over_different_tables_is_not_a_near_duplicate() {
    let other = BASE.replace("`proj.raw.customers`", "`proj.raw.vendors`");
    assert!(near(&[
        ("a", BASE.to_string()),
        ("b", format!("{other} AND o.amount < 9"))
    ])
    .is_empty());
}

#[test]
fn long_cte_chains_fingerprint_every_select() {
    let mut ctes =
        vec!["c0 AS (SELECT id, amount, created_at FROM raw.orders WHERE amount > 0)".to_string()];
    for i in 1..40 {
        ctes.push(format!(
            "c{i} AS (SELECT id, amount + {i} AS amount, created_at FROM c{} WHERE id IS NOT NULL)",
            i - 1
        ));
    }
    let sql = format!(
        "WITH {} SELECT id, SUM(amount) AS total FROM c39 GROUP BY id",
        ctes.join(", ")
    );
    let q = parse_query(&sql).unwrap();
    let start = std::time::Instant::now();
    let groups = find_duplicates(&BTreeMap::from([("m".to_string(), q)]), 1, &BTreeMap::new());
    assert!(start.elapsed().as_secs() < 30);
    assert!(groups.is_empty());
}

#[test]
fn exact_duplicates_are_maximal_and_sorted() {
    let shared = "SELECT customer_id, SUM(amount) AS total FROM `proj.raw.orders` WHERE amount > 0 GROUP BY customer_id";
    let p = parsed(&[
        ("m1", format!("WITH t AS ({shared}) SELECT * FROM t")),
        ("m2", format!("SELECT * FROM ({shared}) AS x")),
        ("m3", "select CUSTOMER_ID, sum(AMOUNT) as total from `proj.raw.orders` where 0 < amount group by customer_id".to_string()),
    ]);
    let groups = find_duplicates(&p, 12, &BTreeMap::new());
    assert_eq!(groups.len(), 1, "{groups:#?}");
    let locations: BTreeSet<(String, String)> = groups[0]
        .occurrences
        .iter()
        .map(|o| (o.model.clone(), o.location.clone()))
        .collect();
    assert!(locations.contains(&("m1".to_string(), "cte:t".to_string())));
    assert!(locations.contains(&("m2".to_string(), "subquery:x".to_string())));
    assert!(locations.contains(&("m3".to_string(), "query".to_string())));
}

#[test]
fn masked_expressions_split_otherwise_identical_copies() {
    let sql = "SELECT customer_id, SUM(amount) AS total FROM `proj.raw.orders` WHERE region = __sqlx_token_000__ GROUP BY customer_id";
    let p = parsed(&[("a", sql.to_string()), ("b", sql.to_string())]);
    let same = BTreeMap::from([
        ("a".to_string(), vec!["x".to_string()]),
        ("b".to_string(), vec!["x".to_string()]),
    ]);
    let different = BTreeMap::from([
        ("a".to_string(), vec!["x".to_string()]),
        ("b".to_string(), vec!["y".to_string()]),
    ]);
    assert_eq!(find_duplicates(&p, 12, &same).len(), 1);
    assert!(find_duplicates(&p, 12, &different).is_empty());
}

#[test]
fn a_cte_read_only_inside_a_rollup_keeps_sites_apart() {
    let sql = |tier: u32| {
        format!("WITH floors AS (SELECT MAX(amount) AS m FROM proj.raw.limits WHERE tier > {tier}), x AS (SELECT o.id, o.customer_id, SUM(o.amount) AS total FROM proj.raw.orders AS o WHERE o.amount > 0 GROUP BY ROLLUP(o.id, o.customer_id, (SELECT m FROM floors))) SELECT id FROM x")
    };
    let groups = find_duplicates(
        &parsed(&[("a", sql(1)), ("b", sql(2))]),
        12,
        &BTreeMap::new(),
    );
    assert!(groups.is_empty(), "{groups:#?}");
}
