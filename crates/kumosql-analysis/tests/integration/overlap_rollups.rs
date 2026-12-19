use super::common;

use std::collections::{BTreeMap, BTreeSet};

use kumosql_analysis::overlap::*;
use kumosql_analysis::rollups::*;
use kumosql_analysis::table_profile::assumed_grains;
use kumosql_pipeline::{Model, ModelKind, Pipeline, SourceSchema, Target};

fn orders_schema() -> SourceSchema {
    common::schema(&[(
        "proj.raw.orders",
        &[
            ("customer_id", "INT64"),
            ("amount", "FLOAT64"),
            ("status", "STRING"),
            ("region_id", "INT64"),
        ],
    )])
}

fn build(
    models: &[(&str, &str)],
    kinds: &[(&str, ModelKind)],
    schema: SourceSchema,
    sources: &[&str],
) -> Pipeline {
    let kinds: BTreeMap<&str, ModelKind> = kinds.iter().cloned().collect();
    let models: Vec<Model> = models
        .iter()
        .map(|(n, sql)| {
            Model::new(
                Target::new("proj", "core", *n),
                kinds.get(n).copied().unwrap_or(ModelKind::Table),
                *sql,
            )
        })
        .collect();
    Pipeline::new(
        models,
        sources.iter().map(|s| Target::new("proj", "raw", *s)),
        schema,
    )
}

fn orders(models: &[(&str, &str)]) -> Pipeline {
    build(models, &[], orders_schema(), &["orders"])
}

const BY_REGION: &str =
    "SELECT region_id, SUM(amount) AS total FROM proj.raw.orders GROUP BY region_id";
const PAID_BY_REGION: &str = "SELECT region_id, SUM(amount) AS total FROM proj.raw.orders WHERE status = 'paid' GROUP BY region_id";
const TARGET_BY_REGION: &str =
    "select REGION_ID as state, sum(Amount) as revenue from `proj.raw.orders` group by 1";

fn by_table(result: &OverlapResult) -> BTreeMap<String, Match> {
    result
        .matches
        .iter()
        .map(|m| (m.table.rsplit('.').next().unwrap().to_string(), m.clone()))
        .collect()
}

fn overlaps(p: &Pipeline, sql: &str) -> OverlapResult {
    find_overlaps(p, OverlapTarget::Sql(sql), &OverlapOptions::default()).unwrap()
}

fn outcomes(m: &Match) -> BTreeMap<String, String> {
    m.checks
        .iter()
        .map(|c| (c.kind.clone(), c.outcome.clone()))
        .collect()
}

#[test]
fn state_level_aggregate_already_exists() {
    let result = overlaps(&orders(&[("state_totals", BY_REGION)]), TARGET_BY_REGION);
    let m = &by_table(&result)["state_totals"];
    assert_eq!(
        (m.kind.as_str(), m.confidence.as_str()),
        ("same_meaning", "high")
    );
    let pairs: BTreeMap<String, String> = m.attributes.iter().cloned().collect();
    assert_eq!(pairs["state"], "region_id");
    assert_eq!(pairs["revenue"], "total");
    assert!(outcomes(m).values().all(|o| o == "matched"));
    assert_eq!(result.compared, 1);
    assert!(result.skipped.is_empty());
}

#[test]
fn same_meaning_through_a_view_chain_and_ctes() {
    let p = build(
        &[
            ("clean", "SELECT region_id AS r, amount AS a FROM proj.raw.orders"),
            ("state_totals", "WITH t AS (SELECT r, a FROM proj.core.clean) SELECT r AS area, SUM(a) AS sales FROM t GROUP BY r"),
        ],
        &[("clean", ModelKind::View)],
        orders_schema(),
        &["orders"],
    );
    let m = &by_table(&overlaps(&p, TARGET_BY_REGION))["state_totals"];
    assert_eq!(m.kind, "same_meaning");
    let pairs: BTreeMap<String, String> = m.attributes.iter().cloned().collect();
    assert_eq!(pairs["state"], "area");
    assert_eq!(pairs["revenue"], "sales");
}

#[test]
fn different_grain_and_shared_keys_only() {
    let result = overlaps(
        &orders(&[(
            "customer_totals",
            "SELECT customer_id, SUM(amount) AS total FROM proj.raw.orders GROUP BY customer_id",
        )]),
        TARGET_BY_REGION,
    );
    assert!(result.matches.is_empty());
    assert_eq!(result.compared, 1);
    let result = overlaps(
        &orders(&[(
            "other",
            "SELECT region_id, MAX(amount) AS biggest FROM proj.raw.orders GROUP BY region_id",
        )]),
        "SELECT region_id, MIN(amount) AS smallest FROM proj.raw.orders GROUP BY region_id",
    );
    assert_eq!(result.matches.len(), 1);
    assert_eq!(result.matches[0].kind, "partial");
    assert_eq!(result.matches[0].confidence, "low");
    assert_eq!(
        result.matches[0].attributes,
        vec![("region_id".to_string(), "region_id".to_string())]
    );
}

#[test]
fn row_scope_variants() {
    let m = &by_table(&overlaps(&orders(&[("paid", PAID_BY_REGION)]), BY_REGION))["paid"];
    assert_eq!((m.kind.as_str(), m.confidence.as_str()), ("partial", "low"));
    assert_eq!(outcomes(m)["row_scope"], "differs");
    let all = "SELECT region_id, status, SUM(amount) AS total FROM proj.raw.orders GROUP BY region_id, status";
    let paid = "SELECT region_id, status, SUM(amount) AS total FROM proj.raw.orders WHERE status = 'paid' GROUP BY region_id, status";
    let m = &by_table(&overlaps(&orders(&[("all_rows", all)]), paid))["all_rows"];
    assert_eq!(
        (m.kind.as_str(), m.confidence.as_str()),
        ("contains", "medium")
    );
    let m = &by_table(&overlaps(
        &orders(&[("all_rows", BY_REGION)]),
        PAID_BY_REGION,
    ))["all_rows"];
    assert_eq!(m.kind, "partial");
    assert!(m.checks[2].detail.contains("does not provide"));
    let limited = format!("{BY_REGION} LIMIT 10");
    let m = &by_table(&overlaps(&orders(&[("sample", &limited)]), BY_REGION))["sample"];
    assert_eq!(m.kind, "partial");
    assert_eq!(m.checks[2].outcome, "unknown");
}

#[test]
fn unknown_candidates_are_counted_not_matched() {
    let result = overlaps(
        &orders(&[("opaque", "SELECT * FROM proj.raw.not_declared")]),
        TARGET_BY_REGION,
    );
    let m = &by_table(&result)["opaque"];
    assert_eq!(m.kind, "unknown");
    assert!(m.reason.starts_with("incomplete_lineage"));
    assert_eq!(
        result.skipped,
        BTreeMap::from([("incomplete_lineage".to_string(), 1)])
    );
    assert_eq!(result.compared, 0);
    assert!(result.summary().contains("compared 0 of 1 tables"));
    let m = &by_table(&overlaps(
        &orders(&[("rows", "SELECT region_id, amount FROM proj.raw.orders")]),
        "SELECT region_id, amount FROM proj.raw.orders",
    ))["rows"];
    assert_eq!(m.kind, "unknown");
    assert!(m.reason.starts_with("grain_unknown"));
    let result = overlaps(
        &orders(&[("state_totals", BY_REGION)]),
        "SELECT region_id, amount FROM proj.raw.orders",
    );
    assert_eq!(result.matches.len(), 1);
    assert!(result.matches[0].reason.contains("target"));
}

#[test]
fn declared_grain_makes_a_source_comparable() {
    let declared = assumed_grains([("proj.raw.orders", vec!["customer_id"])]);
    let p = orders(&[("rows", "SELECT customer_id, amount FROM proj.raw.orders")]);
    let result = find_overlaps(
        &p,
        OverlapTarget::Sql("SELECT customer_id, amount FROM proj.raw.orders"),
        &OverlapOptions {
            declared_grain: Some(&declared),
            ..OverlapOptions::default()
        },
    )
    .unwrap();
    assert_eq!(by_table(&result)["rows"].kind, "same_meaning");
}

#[test]
fn scope_and_model_targets() {
    let p = orders(&[
        ("state_totals", BY_REGION),
        ("copy", BY_REGION),
        ("paid", PAID_BY_REGION),
    ]);
    let keep: BTreeSet<String> = ["proj.core.copy".to_string()].into_iter().collect();
    let result = find_overlaps(
        &p,
        OverlapTarget::Model("proj.core.state_totals"),
        &OverlapOptions {
            scope: Some(&keep),
            ..OverlapOptions::default()
        },
    )
    .unwrap();
    assert_eq!(result.skipped.get("outside_scope"), Some(&1));
    assert_eq!(result.candidates_in_scope, 1);
    assert_eq!(by_table(&result)["copy"].kind, "same_meaning");
    assert!(find_overlaps(&p, OverlapTarget::Model("nope"), &OverlapOptions::default()).is_err());
    let checker = OverlapChecker::new(&p, None);
    let section = checker.section(
        "proj.core.state_totals",
        &BTreeMap::from([("proj.core.copy".to_string(), "added".to_string())]),
    );
    assert_eq!(section["status"], "ok");
    assert_eq!(section["matches"][0]["rank"], 1);
    assert_eq!(section["matches"][0]["in_this_change"], true);
    assert!(section["summary"].as_str().unwrap().starts_with("compared"));
    let bad = checker.section("missing", &BTreeMap::new());
    assert_eq!(bad["status"], "unavailable");
}

// ----------------------------------------------------------------- roll-ups

fn sales_schema() -> SourceSchema {
    common::schema(&[
        (
            "proj.raw.sales",
            &[
                ("city_id", "INT64"),
                ("amount", "FLOAT64"),
                ("qty", "INT64"),
                ("price", "FLOAT64"),
                ("status", "STRING"),
                ("shopper", "INT64"),
                ("day", "DATE"),
            ],
        ),
        (
            "proj.raw.cities",
            &[("city_id", "INT64"), ("state_id", "INT64")],
        ),
    ])
}

const BY_CITY: &str = "SELECT city_id, SUM(amount) AS total, COUNT(amount) AS n, COUNT(*) AS rows_n, MIN(amount) AS lo, MAX(amount) AS hi FROM proj.raw.sales GROUP BY city_id";
const CITY_MAP_SQL: &str = "SELECT city_id, state_id FROM proj.raw.cities";

fn state_query(expr: &str) -> String {
    format!("SELECT c.state_id, {expr} AS v FROM proj.raw.sales s JOIN proj.raw.cities c ON s.city_id = c.city_id GROUP BY c.state_id")
}

fn rollups(
    models: &[(&str, &str)],
    sql: &str,
) -> (RollupResult, BTreeMap<(String, String), Rollup>) {
    let p = build(models, &[], sales_schema(), &["sales", "cities"]);
    let declared = assumed_grains([("proj.core.city_map", vec!["city_id"])]);
    let result = find_rollups(
        &p,
        RollupTarget::Sql(sql),
        &RollupOptions {
            declared_grain: Some(&declared),
            ..RollupOptions::default()
        },
    )
    .unwrap();
    let found = result
        .rollups
        .iter()
        .map(|r| {
            (
                (
                    r.table.rsplit('.').next().unwrap().to_string(),
                    r.attribute.clone().unwrap_or_default(),
                ),
                r.clone(),
            )
        })
        .collect();
    (result, found)
}

fn key(t: &str) -> (String, String) {
    (t.to_string(), "v".to_string())
}

#[test]
fn sum_by_state_is_exact_through_a_known_mapping() {
    let (result, found) = rollups(
        &[("city_totals", BY_CITY), ("city_map", CITY_MAP_SQL)],
        &state_query("SUM(s.amount)"),
    );
    let item = &found[&key("city_totals")];
    assert_eq!(item.derivability, "derivable_exact", "{item:#?}");
    assert_eq!(item.aggregate, vec!["SUM"]);
    assert_eq!(item.columns, vec!["city_id", "total"]);
    assert!(item
        .conditions
        .iter()
        .any(|c| c.contains("does not change over time")));
    assert!(item.missing.is_empty());
    let outcomes: BTreeSet<&str> = item.checks.iter().map(|c| c.outcome.as_str()).collect();
    assert_eq!(outcomes, BTreeSet::from(["matched"]));
    assert_eq!(result.compared, 2);
    assert!(result
        .summary()
        .starts_with("compared 2 of 2 tables; 0 skipped"));
}

#[test]
fn decomposable_aggregates_are_exact() {
    for (f, column) in [
        ("COUNT(s.amount)", "n"),
        ("MIN(s.amount)", "lo"),
        ("MAX(s.amount)", "hi"),
    ] {
        let (_, found) = rollups(
            &[("city_totals", BY_CITY), ("city_map", CITY_MAP_SQL)],
            &state_query(f),
        );
        let item = &found[&key("city_totals")];
        assert_eq!(item.derivability, "derivable_exact", "{f}");
        assert!(item.columns.contains(&column.to_string()));
    }
}

#[test]
fn averages_ratios_and_distinct_counts() {
    let (_, found) = rollups(
        &[
            (
                "avg_only",
                "SELECT city_id, AVG(amount) AS mean FROM proj.raw.sales GROUP BY city_id",
            ),
            ("city_map", CITY_MAP_SQL),
        ],
        &state_query("AVG(s.amount)"),
    );
    let item = &found[&key("avg_only")];
    assert_eq!(item.derivability, "derivable_with_conditions");
    assert!(item.missing.iter().any(|m| m.starts_with("sum of amount")));
    assert!(item
        .missing
        .iter()
        .any(|m| m.starts_with("count of non-null amount")));

    let (_, found) = rollups(
        &[
            (
                "half",
                "SELECT city_id, SUM(amount) AS total FROM proj.raw.sales GROUP BY city_id",
            ),
            ("city_map", CITY_MAP_SQL),
        ],
        &state_query("AVG(s.amount)"),
    );
    let item = &found[&key("half")];
    assert_eq!(item.derivability, "derivable_with_conditions");
    assert_eq!(
        item.missing
            .iter()
            .map(|m| m.split(' ').next().unwrap())
            .collect::<Vec<_>>(),
        vec!["count"]
    );

    let (_, found) = rollups(
        &[("city_totals", BY_CITY), ("city_map", CITY_MAP_SQL)],
        &state_query("AVG(s.amount)"),
    );
    assert_eq!(found[&key("city_totals")].derivability, "derivable_exact");

    let (_, found) = rollups(
        &[
            (
                "sums",
                "SELECT city_id, SUM(amount) AS total FROM proj.raw.sales GROUP BY city_id",
            ),
            ("city_map", CITY_MAP_SQL),
        ],
        &state_query("SUM(s.amount) / COUNT(*)"),
    );
    let item = &found[&key("sums")];
    assert_eq!(item.derivability, "derivable_with_conditions");
    assert_eq!(item.aggregate, vec!["COUNT", "SUM"]);

    let (_, found) = rollups(
        &[
            (
                "shoppers",
                "SELECT city_id, COUNT(DISTINCT shopper) AS n FROM proj.raw.sales GROUP BY city_id",
            ),
            ("city_map", CITY_MAP_SQL),
        ],
        &state_query("COUNT(DISTINCT s.shopper)"),
    );
    let item = &found[&key("shoppers")];
    assert_eq!(item.derivability, "not_derivable");
    assert_eq!(item.aggregate, vec!["COUNT DISTINCT"]);
    assert!(item.reason.contains("raw data"));
}

#[test]
fn unknown_mapping_names_the_missing_piece() {
    let (_, found) = rollups(&[("city_totals", BY_CITY)], &state_query("SUM(s.amount)"));
    let item = &found[&key("city_totals")];
    assert_eq!(item.derivability, "unknown", "{item:#?}");
    assert!(item.missing.iter().any(|m| m.contains("mapping")));
}

#[test]
fn same_grain_is_not_a_rollup() {
    let (_, found) = rollups(
        &[("city_totals", BY_CITY)],
        "SELECT city_id, SUM(amount) AS t FROM proj.raw.sales GROUP BY city_id",
    );
    assert!(!found.contains_key(&("city_totals".to_string(), "t".to_string())));
}

#[test]
fn given_mapping_that_changes_over_time_is_a_condition() {
    let p = build(
        &[("city_totals", BY_CITY)],
        &[],
        sales_schema(),
        &["sales", "cities"],
    );
    let mapping = GrainMapping {
        changes_over_time: Some(true),
        complete: Some(true),
        ..GrainMapping::new("col:proj.raw.sales.city_id", "col:proj.raw.cities.state_id")
    };
    let result = find_rollups(
        &p,
        RollupTarget::Sql(&state_query("SUM(s.amount)")),
        &RollupOptions {
            mappings: vec![mapping],
            ..RollupOptions::default()
        },
    )
    .unwrap();
    let item = result
        .rollups
        .iter()
        .find(|r| r.table.ends_with("city_totals"))
        .unwrap();
    assert_eq!(item.derivability, "derivable_with_conditions", "{item:#?}");
    assert!(item.reason.contains("changes over time"));
}
