//! Incremental-fit advice: which full-refresh tables could become incremental, by which pattern,
//! and what blocks them.
//!
//! Each pattern and each blocker has a case, built as a small Dataform project in its own
//! temporary folder. The advice only suggests: where it says a sketch is checkable, the converted
//! model is checked by `incremental-report`'s own checker, and cost figures keep their bases apart.

use std::collections::BTreeMap;
use std::path::Path;

use kumosql_analysis::incremental::{
    check_incremental, infer_sources, parse_incremental_sqlx, SearchOptions, CONTRACTS,
};
use kumosql_refactor::incremental_fit::*;

const ORDERS: &str = "config { type: \"declaration\", name: \"orders\", uniqueKey: [\"order_id\"], bigquery: { partitionBy: \"DATE(last_upd_ts)\" } }\n";
const EVENTS: &str = "config { type: \"declaration\", name: \"events\" }\n";

fn write(root: &Path, name: &str, text: &str) {
    let path = root.join("definitions").join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn table(root: &Path, name: &str, sql: &str, config: &str) {
    write(
        root,
        &format!("{name}.sqlx"),
        &format!("config {{ type: \"table\"{config} }}\n{sql}\n"),
    );
}

fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "orders.sqlx", ORDERS);
    write(dir.path(), "events.sqlx", EVENTS);
    dir
}

fn advise(root: &Path, options: &AdviseOptions) -> BTreeMap<String, FitAdvice> {
    advise_project(root, options)
        .into_iter()
        .map(|a| (a.model.clone(), a))
        .collect()
}

fn plain(root: &Path) -> BTreeMap<String, FitAdvice> {
    advise(root, &AdviseOptions::default())
}

fn edge<'a>(advice: &'a FitAdvice, parent: &str) -> &'a EdgeFit {
    advice
        .edges
        .iter()
        .find(|e| e.parent == parent)
        .unwrap_or_else(|| panic!("no edge {parent}: {}", advice.to_json()))
}

fn codes(advice: &FitAdvice) -> Vec<String> {
    advice
        .all_blockers()
        .iter()
        .map(|b| b.code.clone())
        .collect()
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

// ------------------------------------------------------------------ patterns

#[test]
fn partition_aligned_flat_and_through_a_cte() {
    let dir = project();
    let root = dir.path();
    table(root, "daily_revenue", "select date(last_upd_ts) as day, sum(amount) as revenue from ${ref(\"orders\")} group by 1", "");
    table(root, "daily_cte", "with o as (select * from ${ref(\"orders\")} where amount > 0)\nselect date(o.last_upd_ts) as day, count(*) as n from o group by day", "");
    let found = plain(root);
    for name in ["daily_revenue", "daily_cte"] {
        let advice = &found[name];
        assert_eq!(advice.status, "candidate", "{}", advice.to_json());
        let fit = edge(advice, "orders");
        assert_eq!(fit.pattern.as_deref(), Some("partition_aligned"));
        assert_eq!(fit.partition.as_deref(), Some("day"));
        assert!(fit.partition_suggested);
        assert_eq!(
            fit.unique_key,
            strings(&["day"]),
            "a grouped table rewrites whole days, merged on the day"
        );
        assert_eq!(fit.watermark.as_deref(), Some("last_upd_ts"));
        assert_eq!(fit.watermark_basis, "partitionBy");
    }
    // The day-reload sketch has no proof rule: the advice says so instead of claiming anything.
    let check = found["daily_revenue"].check.as_ref().unwrap();
    assert_eq!(check["checkable"], false);
    assert!(check["message"]
        .as_str()
        .unwrap()
        .contains("search for counterexamples"));
    let condition = check["sketch"]["incremental_condition"].as_str().unwrap();
    assert!(
        condition.contains("DATE '1970-01-01'") && condition.contains("${self()}"),
        "{condition}"
    );
    assert!(check["sketch"]["config"]
        .as_str()
        .unwrap()
        .contains("uniqueKey: [\"day\"]"));
}

#[test]
fn partition_aligned_grouped_in_a_cte_merges_on_the_passed_through_day() {
    let dir = project();
    let root = dir.path();
    table(root, "daily_inner", "with d as (select date(last_upd_ts) as day, sum(amount) as revenue from ${ref(\"orders\")} group by 1) select day, revenue from d", "");
    let found = plain(root);
    let fit = edge(&found["daily_inner"], "orders");
    assert_eq!(fit.pattern.as_deref(), Some("partition_aligned"));
    assert_eq!(fit.partition.as_deref(), Some("day"));
    assert_eq!(fit.unique_key, strings(&["day"]));
    // Without the day in the output there is no partition to suggest and no key to merge on.
    table(root, "revenue_only", "with d as (select date(last_upd_ts) as day, sum(amount) as revenue from ${ref(\"orders\")} group by 1) select revenue from d", "");
    let revenue_only = &plain(root)["revenue_only"];
    assert_eq!(revenue_only.status, "blocked");
    assert_eq!(
        codes(revenue_only),
        strings(&["group_not_keyed"]),
        "{}",
        revenue_only.to_json()
    );
}

#[test]
fn partition_aligned_row_by_row_appends_and_is_checkable() {
    let dir = project();
    let root = dir.path();
    table(
        root,
        "event_copy",
        "select id, created_at, v from ${ref(\"events\")} where v > 0",
        "",
    );
    let found = plain(root);
    let advice = &found["event_copy"];
    let fit = edge(advice, "events");
    assert_eq!(
        fit.pattern.as_deref(),
        Some("partition_aligned"),
        "{}",
        advice.to_json()
    );
    assert_eq!(fit.partition.as_deref(), Some("DATE(created_at)"));
    assert_eq!(
        fit.unique_key,
        strings(&["id"]),
        "incremental-report's convention: a column named id is the key"
    );
    assert!(fit.key_basis.contains("assumed"));
    assert_eq!(fit.watermark_basis, "column name");
    let check = advice.check.as_ref().unwrap();
    assert_eq!(check["checkable"], true, "{check}");
    assert!(check["rules"]["append_only"]
        .as_str()
        .unwrap()
        .starts_with("R2"));
    assert!(check["message"]
        .as_str()
        .unwrap()
        .starts_with("checkable with `kumosql incremental` once converted"));
}

#[test]
fn partition_other_column() {
    let dir = project();
    let root = dir.path();
    table(
        root,
        "by_order_date",
        "select order_id, order_date, amount, last_upd_ts from ${ref(\"orders\")}",
        ", bigquery: { partitionBy: \"order_date\" }",
    );
    let found = plain(root);
    let fit = edge(&found["by_order_date"], "orders");
    assert_eq!(
        fit.pattern.as_deref(),
        Some("partition_other_column"),
        "{}",
        found["by_order_date"].to_json()
    );
    assert_eq!(fit.partition.as_deref(), Some("order_date"));
    assert!(!fit.partition_suggested);
    assert_eq!(fit.unique_key, strings(&["order_id"]));
    assert_eq!(fit.key_basis, "declared uniqueKey");
    assert!(fit.detail.contains("old and new"));
}

#[test]
fn keyed_merge_group_and_latest_per_key() {
    let dir = project();
    let root = dir.path();
    table(root, "customer_totals", "select customer_id, sum(amount) as total, max(last_upd_ts) as last_upd from ${ref(\"orders\")} group by customer_id", "");
    table(root, "latest_status", "select order_id, status from (select order_id, status, row_number() over (partition by order_id order by last_upd_ts desc) as rn from ${ref(\"orders\")}) where rn = 1", "");
    let found = plain(root);
    let totals = edge(&found["customer_totals"], "orders");
    assert_eq!(
        totals.pattern.as_deref(),
        Some("keyed_merge"),
        "{}",
        found["customer_totals"].to_json()
    );
    assert_eq!(totals.unique_key, strings(&["customer_id"]));
    assert_eq!(totals.key.as_deref(), Some("customer_id"));
    assert_eq!(totals.key_basis, "group or window key");
    let check = found["customer_totals"].check.as_ref().unwrap();
    let condition = check["sketch"]["incremental_condition"].as_str().unwrap();
    assert_eq!(
        condition,
        "customer_id IN (SELECT customer_id FROM orders WHERE last_upd_ts >= COALESCE((SELECT MAX(last_upd) FROM ${self()}), TIMESTAMP '1970-01-01'))"
    );
    // Group re-aggregation (R5) is not a proof rule of the Rust checker yet, and its inferred
    // sources take no *_ts column as the event time: the advice claims nothing it cannot check.
    assert_eq!(check["checkable"], false);
    let latest = edge(&found["latest_status"], "orders");
    assert_eq!(
        latest.pattern.as_deref(),
        Some("keyed_merge"),
        "{}",
        found["latest_status"].to_json()
    );
    assert_eq!(latest.unique_key, strings(&["order_id"]));
    assert_eq!(latest.key_basis, "declared uniqueKey");
}

#[test]
fn outer_join_dimension() {
    let dir = project();
    let root = dir.path();
    write(
        root,
        "customers.sqlx",
        "config { type: \"declaration\", name: \"customers\" }\n",
    );
    table(root, "enriched", "select o.order_id, o.last_upd_ts, o.customer_id, c.name from ${ref(\"orders\")} o left join ${ref(\"customers\")} c on o.customer_id = c.id", "");
    let schema: SourceSchema = BTreeMap::from([(
        "customers".to_string(),
        vec![
            ("id".to_string(), "INT64".to_string()),
            ("name".to_string(), "STRING".to_string()),
            ("updated_at".to_string(), "TIMESTAMP".to_string()),
        ],
    )]);
    let options = AdviseOptions {
        source_schema: Some(schema),
        ..AdviseOptions::default()
    };
    let found = advise(root, &options);
    let advice = &found["enriched"];
    assert_eq!(advice.status, "candidate", "{}", advice.to_json());
    let dim = edge(advice, "customers");
    assert_eq!(dim.pattern.as_deref(), Some("outer_join_dimension"));
    assert_eq!(dim.preserved.as_deref(), Some("orders"));
    assert_eq!(dim.key.as_deref(), Some("id"));
    assert_eq!(dim.unique_key, strings(&["order_id"]));
    assert_eq!(dim.watermark.as_deref(), Some("updated_at"));
    assert_eq!(dim.watermark_basis, "source schema");
    assert_eq!(
        edge(advice, "orders").pattern.as_deref(),
        Some("partition_aligned")
    );
    let check = advice.check.as_ref().unwrap();
    assert_eq!(check["checkable"], false);
    assert!(check["message"]
        .as_str()
        .unwrap()
        .contains("several tables"));
}

// ------------------------------------------------------------------ blockers

#[test]
fn each_blocker_is_named() {
    let cases = [
        ("select count(*) as n from ${ref(\"orders\")}", "aggregate_without_key", "aggregate without a partition key"),
        ("select order_id, row_number() over (order by amount) as rnk from ${ref(\"orders\")}", "window_over_whole_table", "non-monotone window over the whole table"),
        ("select sum(amount) as total from ${ref(\"orders\")} group by region", "group_not_keyed", "GROUP BY region"),
        ("select order_id, amount from ${ref(\"orders\")} order by amount limit 10", "limit", "LIMIT"),
        ("select a.order_id from ${ref(\"orders\")} a join ${ref(\"orders\")} b on a.order_id = b.parent_id", "read_twice", "read 2 times"),
        ("select id, v from ${ref(\"events\")} where v > (select avg(amount) from ${ref(\"orders\")})", "subquery_expression", "subquery expression"),
        ("select id, created_at, rand() as r from ${ref(\"events\")}", "nondeterministic", "not deterministic"),
        ("select id, created_at, session_user() as who from ${ref(\"events\")}", "nondeterministic", "not deterministic"),
        ("select id, created_at from ${ref(\"events\")} where created_at < current_timestamp()", "nondeterministic", "when it runs"),
        ("select order_id from ${ref(\"orders\")} union all select id from ${ref(\"events\")}", "set_operation", "set operation"),
    ];
    for (sql, code, words) in cases {
        let dir = project();
        table(dir.path(), "m", sql, "");
        let found = plain(dir.path());
        let advice = &found["m"];
        assert_eq!(advice.status, "blocked", "{sql}: {}", advice.to_json());
        assert!(
            codes(advice).contains(&code.to_string()),
            "{sql}: {:?}",
            codes(advice)
        );
        let messages: Vec<&str> = advice
            .all_blockers()
            .iter()
            .map(|b| b.message.as_str())
            .collect();
        assert!(
            messages.iter().any(|m| m.contains(words)),
            "{sql}: {messages:?}"
        );
        assert!(advice.check.is_none() && advice.cost.is_none());
        assert!(advice
            .all_blockers()
            .iter()
            .filter(|b| b.code != "not_analysed")
            .all(|b| !b.fix.is_empty()));
    }
}

#[test]
fn a_clock_as_an_output_column_is_an_audit_column_not_a_blocker() {
    let dir = project();
    table(
        dir.path(),
        "stamped",
        "select id, created_at, current_timestamp() as loaded_at from ${ref(\"events\")}",
        "",
    );
    let advice = &plain(dir.path())["stamped"];
    assert!(
        !codes(advice).contains(&"nondeterministic".to_string()),
        "{}",
        advice.to_json()
    );
    assert!(advice
        .notes
        .iter()
        .any(|n| n.contains("loaded_at is the run's clock")));
}

#[test]
fn source_without_a_watermark() {
    let dir = project();
    let root = dir.path();
    write(
        root,
        "accounts.sqlx",
        "config { type: \"declaration\", name: \"accounts\", uniqueKey: [\"account_id\"] }\n",
    );
    table(
        root,
        "account_copy",
        "select account_id, owner from ${ref(\"accounts\")}",
        "",
    );
    let found = plain(root);
    let advice = &found["account_copy"];
    let fit = edge(advice, "accounts");
    assert_eq!(
        fit.pattern.as_deref(),
        Some("keyed_merge"),
        "the shape fits, but nothing tells new rows from old"
    );
    assert_eq!(
        fit.blockers
            .iter()
            .map(|b| b.code.as_str())
            .collect::<Vec<_>>(),
        ["no_watermark"]
    );
    assert!(fit.blockers[0]
        .message
        .contains("source has no watermark column"));
    assert!(fit.blockers[0].fix.contains("accounts"));
    assert_eq!(advice.status, "blocked");
}

#[test]
fn outer_join_on_two_columns_is_a_named_blocker() {
    let dir = project();
    let root = dir.path();
    write(
        root,
        "rates.sqlx",
        "config { type: \"declaration\", name: \"rates\" }\n",
    );
    table(root, "priced", "select o.order_id, o.last_upd_ts, r.rate from ${ref(\"orders\")} o left join ${ref(\"rates\")} r on o.currency = r.currency and o.day = r.day", "");
    let schema: SourceSchema = BTreeMap::from([(
        "rates".to_string(),
        vec![
            ("currency".to_string(), "STRING".to_string()),
            ("day".to_string(), "DATE".to_string()),
            ("rate".to_string(), "FLOAT64".to_string()),
            ("updated_at".to_string(), "TIMESTAMP".to_string()),
        ],
    )]);
    let found = advise(
        root,
        &AdviseOptions {
            source_schema: Some(schema),
            ..AdviseOptions::default()
        },
    );
    let priced = &found["priced"];
    assert_eq!(
        priced.status,
        "partial",
        "orders still fits: {}",
        priced.to_json()
    );
    let rates = edge(priced, "rates");
    assert_eq!(
        rates
            .blockers
            .iter()
            .map(|b| b.code.as_str())
            .collect::<Vec<_>>(),
        ["nullable_side"]
    );
    assert!(rates.blockers[0].message.contains("more than one column"));
    assert!(priced.notes.iter().any(|n| n.contains("R6")));
}

// ------------------------------------------------------------------ no suggestion

#[test]
fn models_with_nothing_to_suggest() {
    let dir = project();
    let root = dir.path();
    table(root, "constant", "select 1 as x", "");
    write(
        root,
        "already.sqlx",
        "config { type: \"incremental\" }\nselect id from ${ref(\"events\")}\n",
    );
    write(
        root,
        "a_view.sqlx",
        "config { type: \"view\" }\nselect id from ${ref(\"events\")}\n",
    );
    write(root, "js.sqlx", "config { type: \"table\" }\nselect id from ${ref(\"events\")} where ${dateFilter(\"created_at\")}\n");
    let found = plain(root);
    assert_eq!(
        found.keys().cloned().collect::<Vec<_>>(),
        strings(&["constant", "js"]),
        "only full-refresh tables are advised"
    );
    for name in ["constant", "js"] {
        assert_eq!(found[name].status, "no_suggestion");
        assert!(found[name].edges.is_empty());
    }
    assert!(found["constant"].notes[0].contains("reads no table"));
    assert!(found["js"].notes[0].contains("not analysed"));
}

// ------------------------------------------------------------------ cost figures

#[test]
fn cost_figures_keep_their_bases_apart() {
    let dir = project();
    let root = dir.path();
    table(root, "customer_totals", "select customer_id, sum(amount) as total, max(last_upd_ts) as last_upd from ${ref(\"orders\")} group by customer_id", "");
    let options = AdviseOptions {
        table_bytes: Some(BTreeMap::from([
            ("orders".into(), 5e11),
            ("customer_totals".into(), 1e9),
        ])),
        assumptions: CostAssumptions::with_changed_fraction(0.01).unwrap(),
        ..AdviseOptions::default()
    };
    let found = advise(root, &options);
    let cost = found["customer_totals"].cost.as_ref().unwrap();
    assert_eq!(
        (&cost["unit"], &cost["per"]),
        (
            &serde_json::json!("bytes_scanned"),
            &serde_json::json!("run")
        )
    );
    let saving = &cost["saving"];
    assert_eq!(saving["estimate"]["basis"], "estimate");
    assert_eq!(saving["upper_bound"]["basis"], "upper_bound");
    assert!(saving["measured"].is_null());
    assert!(
        saving["estimate"]["value"].as_f64().unwrap()
            <= saving["upper_bound"]["value"].as_f64().unwrap()
    );
    assert!(saving["estimate"]["caveats"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!("assumes changed_fraction=0.01")));
    assert_eq!(cost["full_rebuild"]["basis"], "estimate");
    assert_eq!(cost["incremental_run"]["basis"], "estimate");
    // keyed: the changed share plus the old and new rows of those keys (key_span 3), and the
    // merge reads the table
    let incremental = cost["incremental_run"]["value"].as_f64().unwrap();
    assert!(
        (incremental - (5e11 * 0.04 + 1e9)).abs() < 1.0,
        "{incremental}"
    );
    assert!(cost["notes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n.as_str().unwrap().contains("never add them")));
}

#[test]
fn cost_without_sizes_has_no_figures_and_small_tables_show_a_regression() {
    let dir = project();
    let root = dir.path();
    table(
        root,
        "event_copy",
        "select id, created_at, v from ${ref(\"events\")}",
        "",
    );
    let empty = AdviseOptions {
        table_bytes: Some(BTreeMap::new()),
        ..AdviseOptions::default()
    };
    assert_eq!(
        advise(root, &empty)["event_copy"].cost.as_ref().unwrap()["saving"],
        serde_json::json!({"estimate": null, "upper_bound": null, "measured": null})
    );
    assert!(plain(root)["event_copy"].cost.is_none());
    let small = AdviseOptions {
        table_bytes: Some(BTreeMap::from([("events".into(), 1000.0)])),
        ..AdviseOptions::default()
    };
    let found = advise(root, &small);
    let cost = found["event_copy"].cost.as_ref().unwrap();
    assert!(
        cost["saving"]["estimate"]["value"].as_f64().unwrap() < 0.0,
        "10 MiB minimum bills: kept as a regression, never clamped"
    );
    assert!(cost["notes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n.as_str().unwrap().contains("regression")));
    assert!(cost["saving"]["estimate"]["caveats"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c.as_str().unwrap().contains("declares no partitionBy")));
    let caveats: Vec<&str> = cost["saving"]["estimate"]["caveats"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap())
        .collect();
    assert!(
        caveats.contains(&"assumes changed_fraction=0.00273973"),
        "{caveats:?}"
    );
    assert!(caveats.contains(&"assumes late_spread=2") && caveats.contains(&"assumes key_span=3"));
    assert!(CostAssumptions::with_changed_fraction(0.0).is_err());
    assert!(CostAssumptions::new(0.5, -1.0, 1.0).is_err());
}

// ------------------------------------------------------------------ the advice against incremental-report

#[test]
fn a_checkable_sketch_converted_by_hand_is_proven_by_incremental_report() {
    let dir = project();
    let root = dir.path();
    table(
        root,
        "event_copy",
        "select id, created_at, v from ${ref(\"events\")} where v > 0",
        "",
    );
    let found = plain(root);
    let sketch = &found["event_copy"].check.as_ref().unwrap()["sketch"];
    let converted = format!(
        "config {{ {} }}\nselect id, created_at, v from ${{ref(\"events\")}} where v > 0\n${{when(incremental(), `and {}`)}}\n",
        sketch["config"].as_str().unwrap(),
        sketch["incremental_condition"].as_str().unwrap()
    );
    let model = parse_incremental_sqlx(&converted, "event_copy").unwrap();
    let sources = infer_sources(&model, &BTreeMap::new());
    let search = SearchOptions::default();
    let (_, kinds) = CONTRACTS.iter().find(|(n, _)| *n == "append_only").unwrap();
    let verdict = check_incremental(&model, &sources, kinds, &search);
    assert_eq!(verdict.outcome, "safe", "{verdict:?}");
    assert!(verdict.rule.starts_with("R2"), "{}", verdict.rule);
}

#[test]
fn json_and_text_reports() {
    let dir = project();
    let root = dir.path();
    table(root, "customer_totals", "select customer_id, sum(amount) as total, max(last_upd_ts) as last_upd from ${ref(\"orders\")} group by customer_id", "");
    table(
        root,
        "n",
        "select count(*) as n from ${ref(\"orders\")}",
        "",
    );
    table(
        root,
        "event_copy",
        "select id, created_at, v from ${ref(\"events\")}",
        "",
    );
    let options = AdviseOptions {
        table_bytes: Some(BTreeMap::from([("orders".into(), 5e11)])),
        ..AdviseOptions::default()
    };
    let advice = advise_project(root, &options);
    let data = report_json(&advice);
    assert_eq!(data["summary"]["candidate"], 2, "{data}");
    assert_eq!(data["summary"]["blocked"], 1);
    assert!(data["notice"]
        .as_str()
        .unwrap()
        .contains("nothing here says an incremental version equals the table"));
    let by: BTreeMap<String, &serde_json::Value> = data["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["model"].as_str().unwrap().to_string(), m))
        .collect();
    assert_eq!(
        by["customer_totals"]["patterns"],
        serde_json::json!({"orders": "keyed_merge"})
    );
    assert_eq!(
        by["customer_totals"]["cost"]["saving"]["upper_bound"]["basis"],
        "upper_bound"
    );
    let text = report_text(&advice);
    assert!(
        text.contains("candidate customer_totals") && text.contains("blocked n"),
        "{text}"
    );
    assert!(
        text.contains("checkable with `kumosql incremental`"),
        "{text}"
    );
    assert!(text.contains("fix: "), "{text}");
    assert_eq!(report_json(&[])["summary"]["candidate"], 0);
    // a limit takes the first tables in file order
    let one = advise_project(
        root,
        &AdviseOptions {
            limit: Some(1),
            ..AdviseOptions::default()
        },
    );
    assert_eq!(one.len(), 1);
    assert_eq!(one[0].model, "customer_totals");
}

#[test]
fn every_sketch_is_one_read_only_query() {
    let dir = project();
    let root = dir.path();
    table(
        root,
        "event_copy",
        "select id, created_at, v from ${ref(\"events\")} where v > 0 or v < -5",
        "",
    );
    table(root, "daily_revenue", "select date(last_upd_ts) as day, sum(amount) as revenue from ${ref(\"orders\")} group by 1", "");
    table(
        root,
        "per_customer",
        "select customer_id, sum(amount) as total from ${ref(\"orders\")} group by customer_id",
        "",
    );
    for advice in advise_project(root, &AdviseOptions::default()) {
        let check = advice
            .check
            .as_ref()
            .unwrap_or_else(|| panic!("{}", advice.to_json()));
        let sketch = &check["sketch"];
        let condition = sketch["incremental_condition"]
            .as_str()
            .unwrap_or_else(|| panic!("{check}"));
        let sql = format!(
            "SELECT 1 FROM t WHERE {}",
            condition.replace("${self()}", "t")
        );
        kumosql_sql::validate_readonly_query(&sql).unwrap();
        if advice.model == "per_customer" {
            // MAX(watermark) is added so the run knows where it left off
            assert!(sketch["steps"][0]
                .as_str()
                .unwrap()
                .contains("add MAX(last_upd_ts) AS last_upd_ts_max"));
        }
    }
}

#[test]
fn only_the_config_keys_dataform_reads_name_a_model() {
    let dir = project();
    table(
        dir.path(),
        "daily",
        "SELECT day, amount FROM ${ref(\"events\")}",
        ", dependencies: [{ name: \"events\" }]",
    );
    let names: Vec<String> = plain(dir.path()).into_keys().collect();
    assert_eq!(names, ["daily"]);
}

#[test]
fn installed_packages_and_nested_projects_are_not_part_of_the_project() {
    let dir = project();
    let sql = "SELECT day, amount FROM ${ref(\"events\")}";
    table(dir.path(), "daily", sql, "");
    table(dir.path(), "node_modules/pkg/vendored", sql, "");
    table(dir.path(), "other/copied", sql, "");
    std::fs::write(dir.path().join("definitions/other/dataform.json"), "{}").unwrap();
    let names: Vec<String> = plain(dir.path()).into_keys().collect();
    assert_eq!(names, ["daily"]);
}
