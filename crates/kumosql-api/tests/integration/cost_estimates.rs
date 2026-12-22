//! Cost estimates in `change-report`, `untangle` and `cube-plan` from offline statistics, dry-run
//! files and rates. Projects and exports are invented; nothing touches the network.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::{run, CostOptions, FloatArg, Request, UntangleOptions};
use serde_json::{json, Value};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Dir {
        let dir = std::env::temp_dir().join(format!(
            "kumosql-cost-estimates-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }

    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.0.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn project(dir: &Dir, name: &str, report_sql: &str, extra: bool) -> PathBuf {
    let root = format!("{name}/");
    dir.write(
        &format!("{root}workflow_settings.yaml"),
        "defaultProject: acme\ndefaultDataset: reporting\n",
    );
    dir.write(
        &format!("{root}definitions/orders.sqlx"),
        r#"config { type: "declaration", schema: "shop", name: "orders" }"#,
    );
    dir.write(
        &format!("{root}definitions/lookup.sqlx"),
        r#"config { type: "declaration", schema: "shop", name: "regions" }"#,
    );
    dir.write(
        &format!("{root}definitions/sales_report.sqlx"),
        &format!("config {{ type: \"table\" }}\n{report_sql}"),
    );
    if extra {
        dir.write(
            &format!("{root}definitions/region_report.sqlx"),
            "config { type: \"table\" }\nSELECT region_id FROM ${ref(\"regions\")}",
        );
    }
    dir.0.join(name)
}

const ORDERS: &str = r#"{"tableReference":{"projectId":"acme","datasetId":"shop","tableId":"orders"},
  "numBytes":"4294967296","numRows":"4000","timePartitioning":{"type":"DAY","field":"order_date"}}"#;
const PARTITIONS: &str = "table_schema,table_name,partition_id,total_rows,total_logical_bytes\n\
shop,orders,20240101,100,1000000000\nshop,orders,20240102,100,1000000000\n\
shop,orders,20240103,100,1000000000\nshop,orders,20240104,100,1000000000\n";
const REGIONS: &str =
    "table_schema,table_name,total_rows,total_logical_bytes\nshop,regions,50,2048\n";

fn rate(v: f64) -> Option<FloatArg> {
    Some(FloatArg::from_f64(v).unwrap())
}

fn parse(output: &kumosql_api::Output) -> Value {
    assert_eq!(output.exit_code, 0, "{}", output.stdout);
    serde_json::from_str(&output.stdout).unwrap()
}

fn change_report(base: &Path, head: &Path, cost: CostOptions) -> Value {
    parse(&run(
        &Request::ChangeReport {
            costs: None,
            base: base.to_path_buf(),
            head: head.to_path_buf(),
            repo: None,
            base_compiled: None,
            head_compiled: None,
            schema: None,
            usage: Vec::new(),
            cost,
            gates: Default::default(),
            overlaps: false,
        },
        false,
    ))
}

fn change<'a>(doc: &'a Value, model: &str) -> &'a Value {
    doc["changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["model"].as_str().is_some_and(|m| m.ends_with(model)))
        .unwrap_or_else(|| panic!("{model}: {doc}"))
}

#[test]
fn change_report_prices_the_model_before_and_after() {
    let dir = Dir::new();
    let base = project(&dir, "base", "SELECT * FROM ${ref(\"orders\")}", false);
    let head = project(
        &dir,
        "head",
        "SELECT * FROM ${ref(\"orders\")} WHERE order_date >= '2024-01-03'",
        true,
    );
    let stats = vec![
        dir.write("orders.json", ORDERS),
        dir.write("partitions.csv", PARTITIONS),
        dir.write("regions.csv", REGIONS),
    ];
    let doc = change_report(
        &base,
        &head,
        CostOptions {
            stats,
            slot_ms_per_gb: rate(1000.0),
            usd_per_tb: rate(6.25),
            ..CostOptions::default()
        },
    );
    let report = change(&doc, "sales_report");
    let before = &report["cost_estimate"]["before"];
    let after = &report["cost_estimate"]["after"];
    // the whole table, then two of the four partitions
    assert_eq!(before["bytes"]["value"], 4294967296u64);
    assert_eq!(before["bytes"]["source"], "stats");
    assert_eq!(after["bytes"]["value"], 2000000000u64);
    assert_eq!(
        after["reads"][0]["partitions"],
        json!({"matched": 2, "total": 4})
    );
    assert_eq!(before["slot_ms"]["source"], "estimate");
    assert_eq!(before["slot_ms"]["value"], 4000);
    assert!(before["money"]["value"].as_f64().unwrap() > 0.0);
    // an added model has no base to price
    let added = change(&doc, "region_report");
    assert_eq!(added["kind"], "added");
    assert!(added["cost_estimate"]["before"]["bytes"]["missing"]
        .as_str()
        .unwrap()
        .contains("base snapshot"));
    assert_eq!(added["cost_estimate"]["after"]["bytes"]["value"], 2048);
    // the existing `cost` member is untouched
    assert_eq!(report["cost"]["basis"], "unavailable");
}

#[test]
fn change_report_names_the_missing_input_and_stays_quiet_without_inputs() {
    let dir = Dir::new();
    let base = project(&dir, "base", "SELECT * FROM ${ref(\"orders\")}", false);
    let head = project(
        &dir,
        "head",
        "SELECT order_id FROM ${ref(\"orders\")}",
        false,
    );
    let none = change_report(&base, &head, CostOptions::default());
    assert!(change(&none, "sales_report").get("cost_estimate").is_none());
    // rates alone: bytes name the statistics, the other fields name bytes and the rate
    let rates_only = change_report(
        &base,
        &head,
        CostOptions {
            usd_per_tb: rate(6.25),
            ..CostOptions::default()
        },
    );
    let after = &change(&rates_only, "sales_report")["cost_estimate"]["after"];
    assert!(after["bytes"]["missing"]
        .as_str()
        .unwrap()
        .contains("table statistics for acme.shop.orders"));
    assert!(after["slot_ms"]["missing"]
        .as_str()
        .unwrap()
        .contains("slot_ms_per_gb"));
    assert!(after["money"]["missing"]
        .as_str()
        .unwrap()
        .contains("table statistics"));
}

#[test]
fn a_dry_run_file_wins_over_statistics() {
    let dir = Dir::new();
    let base = project(&dir, "base", "SELECT * FROM ${ref(\"orders\")}", false);
    let head = project(
        &dir,
        "head",
        "SELECT order_id FROM ${ref(\"orders\")}",
        false,
    );
    let dry = dir.write("dry.csv", "key,bytes\nacme.reporting.sales_report,123456\n");
    let doc = change_report(
        &base,
        &head,
        CostOptions {
            stats: vec![dir.write("orders.json", ORDERS)],
            dry_run_bytes: Some(dry),
            ..CostOptions::default()
        },
    );
    let after = &change(&doc, "sales_report")["cost_estimate"]["after"];
    assert_eq!(after["bytes"]["value"], 123456);
    assert_eq!(after["bytes"]["source"], "dry_run");
}

#[test]
fn a_bad_stats_file_is_an_input_error_naming_the_file_only() {
    let dir = Dir::new();
    let base = project(&dir, "base", "SELECT * FROM ${ref(\"orders\")}", false);
    let bad = dir.write("stats.json", r#"{"secret_value": "hunter2"}"#);
    let output = run(
        &Request::ChangeReport {
            costs: None,
            base: base.clone(),
            head: base,
            repo: None,
            base_compiled: None,
            head_compiled: None,
            schema: None,
            usage: Vec::new(),
            cost: CostOptions {
                stats: vec![bad],
                ..CostOptions::default()
            },
            gates: Default::default(),
            overlaps: false,
        },
        false,
    );
    assert_ne!(output.exit_code, 0);
    assert!(output.stdout.contains("stats.json"));
    assert!(!output.stdout.contains("hunter2"));
}

#[test]
fn untangle_adds_model_costs_and_changes_no_score() {
    let dir = Dir::new();
    let root = project(
        &dir,
        "proj",
        "SELECT * FROM ${ref(\"orders\")} WHERE order_date = '2024-01-02'",
        true,
    );
    let untangle = |cost: CostOptions| {
        parse(&run(
            &Request::Untangle {
                project_dir: root.clone(),
                compiled: None,
                compare_dir: None,
                compare_compiled: None,
                repo: None,
                usage: Vec::new(),
                generated_tags: Vec::new(),
                generated_paths: Vec::new(),
                options: UntangleOptions {
                    cost,
                    ..UntangleOptions::default()
                },
                schema: None,
            },
            false,
        ))
    };
    let plain = untangle(CostOptions::default());
    assert!(plain.get("model_costs").is_none());
    let priced = untangle(CostOptions {
        stats: vec![
            dir.write("orders.json", ORDERS),
            dir.write("partitions.csv", PARTITIONS),
        ],
        slot_ms_per_gb: rate(500.0),
        usd_per_slot_hour: rate(0.06),
        ..CostOptions::default()
    });
    let mut without = priced.clone();
    without.as_object_mut().unwrap().remove("model_costs");
    assert_eq!(without, plain, "scores and findings are unchanged");
    let costs = priced["model_costs"].as_array().unwrap();
    let find = |name: &str| {
        costs
            .iter()
            .find(|c| c["model"].as_str().unwrap().ends_with(name))
            .unwrap()
    };
    let sales = find("sales_report");
    assert_eq!(sales["bytes"]["value"], 1000000000u64);
    assert_eq!(sales["slot_ms"]["source"], "estimate");
    // money from slot hours, as no per-TB rate was given
    assert!(sales["money"]["basis"]
        .as_str()
        .unwrap()
        .contains("usd_per_slot_hour"));
    // `regions` has no statistics
    assert!(find("region_report")["bytes"]["missing"]
        .as_str()
        .unwrap()
        .contains("regions"));
}

fn cube_request() -> String {
    json!({
        "request": "kumosql/cube-plan-request/v1",
        "outputs": [
            {"id": "by_region", "fact": "shop.orders", "group_by": ["shop.orders.region_id"],
             "measures": [{"name": "n", "agg": "COUNT"}]},
            {"id": "by_region_day", "fact": "shop.orders",
             "group_by": ["shop.orders.region_id", "shop.orders.order_date"],
             "filters": [{"column": "shop.orders.order_date", "op": ">=", "value": "2024-01-03"}],
             "measures": [{"name": "n", "agg": "COUNT"}]}
        ]
    })
    .to_string()
}

fn cube_plan(cost: CostOptions) -> Value {
    parse(&run(
        &Request::CubePlanJson {
            json: cube_request(),
            contracts: None,
            policy: None,
            cost,
            existing: Default::default(),
        },
        false,
    ))
}

#[test]
fn cube_plan_reads_rows_and_bytes_from_statistics() {
    let dir = Dir::new();
    let profile = dir.write(
        "keys.csv",
        "table_name,column_name,approx_count_distinct\nshop.orders,region_id,40\n",
    );
    let plain = cube_plan(CostOptions::default());
    assert!(plain.get("cost_estimate").is_none());
    assert!(plain.get("stats_applied").is_none());
    let doc = cube_plan(CostOptions {
        stats: vec![
            dir.write("orders.json", ORDERS),
            dir.write("partitions.csv", PARTITIONS),
            profile,
        ],
        slot_ms_per_gb: rate(1000.0),
        ..CostOptions::default()
    });
    assert_eq!(
        doc["stats_applied"],
        json!([{"table": "shop.orders", "rows": true, "distinct": ["region_id"]}])
    );
    let cost = &doc["cost_estimate"];
    // the first output scans the whole table, the second two partitions
    assert_eq!(
        cost["naive"]["bytes"]["value"],
        4294967296u64 + 2000000000u64
    );
    assert_eq!(cost["naive"]["bytes"]["source"], "stats");
    assert!(cost["naive"]["slot_ms"]["value"].as_u64().unwrap() > 0);
    assert!(cost["naive"]["money"]["missing"]
        .as_str()
        .unwrap()
        .contains("usd_per_tb"));
    // the plan's reads are priced too, and the saving is a figure with its source
    assert!(cost["planned"]["bytes"]["value"].is_u64(), "{cost}");
    assert!(
        cost["bytes_saved"].get("value").is_some() || cost["bytes_saved"].get("missing").is_some()
    );
}

#[test]
fn cube_plan_without_statistics_names_what_is_missing() {
    let doc = cube_plan(CostOptions {
        usd_per_tb: rate(6.25),
        ..CostOptions::default()
    });
    let naive = &doc["cost_estimate"]["naive"];
    assert!(naive["bytes"]["missing"]
        .as_str()
        .unwrap()
        .contains("table statistics for shop.orders"));
    assert!(doc["cost_estimate"]["bytes_saved"]["missing"].is_string());
}

#[test]
fn declared_rows_are_never_overwritten_by_statistics() {
    let dir = Dir::new();
    let mut request: Value = serde_json::from_str(&cube_request()).unwrap();
    request["tables"] = json!([{"name": "shop.orders", "rows": 777.0}]);
    let doc = parse(&run(
        &Request::CubePlanJson {
            json: request.to_string(),
            contracts: None,
            policy: None,
            cost: CostOptions {
                stats: vec![
                    dir.write("orders.json", ORDERS),
                    dir.write(
                        "keys.json",
                        r#"[{"table":"shop.orders","column":"region_id","approx_count_distinct":40}]"#,
                    ),
                ],
                ..CostOptions::default()
            },
            existing: Default::default(),
        },
        false,
    ));
    // the row count stays as declared; only the key count came from statistics
    assert_eq!(
        doc["stats_applied"],
        json!([{"table": "shop.orders", "rows": false, "distinct": ["region_id"]}])
    );
    assert_eq!(doc["outputs"][0]["estimated_rows"], 40.0);
}
