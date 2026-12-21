//! End to end over a Dataform + Malloy semantic repository (`tests/fixtures/semantic_e2e`): every
//! semantic command reads its inputs from the repository's `kumosql.yaml` (`--config`), with no
//! positional path the file supplies. The project compiles with a `datasetSuffix`, the Malloy
//! models and the catalog name the deployed tables, and the contracts name semantic sources
//! (`dim_store`) that `semantic.logical_tables` maps to tables. Names are invented.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/semantic_e2e")
}

fn config() -> String {
    fixture()
        .join("kumosql.yaml")
        .to_string_lossy()
        .into_owned()
}

/// Run with the fixture's config from another folder (the config's paths are relative to it),
/// standard input closed. Returns the JSON document and the exit code.
fn run(args: &[&str]) -> (Value, Option<i32>) {
    run_with(&["--config", &config()], args)
}

fn run_with(pre: &[&str], args: &[&str]) -> (Value, Option<i32>) {
    let out = Command::new(BIN)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(pre)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let doc: Value = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("{e}: {text}\n{}", String::from_utf8_lossy(&out.stderr)));
    (doc, out.status.code())
}

/// A temporary `--arguments` file for `mcp call`.
struct Arguments(PathBuf);

impl Arguments {
    fn new(name: &str, value: Value) -> Self {
        let path = std::env::temp_dir().join(format!(
            "kumosql-semantic-e2e-{name}-{}.json",
            std::process::id()
        ));
        std::fs::write(&path, value.to_string()).unwrap();
        Arguments(path)
    }

    fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for Arguments {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// `kumosql --config <fixture> mcp call <fixture> TOOL --arguments FILE`: the result.
fn mcp(tool: &str, name: &str, arguments: Value) -> Value {
    let args = Arguments::new(name, arguments);
    let root = fixture();
    let (doc, code) = run(&[
        "mcp",
        "call",
        root.to_str().unwrap(),
        tool,
        "--arguments",
        args.path(),
    ]);
    assert_eq!(code, Some(0), "{doc}");
    assert_eq!(doc["tool"], tool, "{doc}");
    doc["result"].clone()
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("not a list: {value}"))
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect()
}

#[test]
fn malloy_reads_the_configured_models_without_the_run_files() {
    let (doc, code) = run(&["malloy"]);
    assert_eq!(code, Some(0), "{doc}");
    assert_eq!(doc["schema"], "kumosql/malloy/v1");
    let names: Vec<&str> = doc["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "dim_customer",
            "dim_product",
            "dim_store",
            "fact_daily_store_sales",
            "fact_order_lines",
            "fact_orders"
        ]
    );
    // `semantic.ignore: [runs/**]` leaves the run files out; the index and named queries stay
    let files = strings(&doc["files"]);
    assert!(files.contains(&"index.malloy".to_string()), "{files:?}");
    assert!(
        files.contains(&"queries/store_queries.malloy".to_string()),
        "{files:?}"
    );
    assert!(!files.iter().any(|f| f.starts_with("runs/")), "{files:?}");

    let orders = doc["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "fact_orders")
        .unwrap();
    assert_eq!(orders["table"], "acme-retail.retail.orders");
    assert_eq!(orders["primary_key"], "order_id");
    let joins: Vec<(String, String)> = orders["joins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|j| {
            (
                j["alias"].as_str().unwrap().to_string(),
                j["kind"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert!(
        joins.contains(&("lines".into(), "many".into())),
        "{joins:?}"
    );
    assert!(joins.contains(&("store".into(), "one".into())), "{joins:?}");
}

#[test]
fn check_malloy_applies_renames_and_confirms_keys_through_the_dataset_suffix() {
    let (doc, code) = run(&["check-malloy"]);
    assert_eq!(code, Some(0), "{doc}");
    let findings = doc["findings"].as_array().unwrap();
    // `rename: product_title is product_name` frees `product_name` for the new dimension
    assert!(
        !findings.iter().any(|f| f["check"] == "duplicate_name"),
        "{doc}"
    );
    assert_eq!(doc["checked"]["sources"], 6);
    assert_eq!(doc["counts"]["contradicted"], 0);

    // With the project and the schema snapshot: the Malloy tables are the deployed names
    // (`retail.orders`), the project keys them with `_e2e_dev`; the declared uniqueKey of the
    // model still confirms the primary key.
    let root = fixture();
    let schema = root.join("semantic/profiles/schema_snapshot.json");
    let (doc, code) = run(&[
        "check-malloy",
        "--project",
        root.to_str().unwrap(),
        "--schema",
        schema.to_str().unwrap(),
    ]);
    assert_eq!(code, Some(0), "{doc}");
    assert_eq!(doc["counts"]["contradicted"], 0, "{doc}");
    let findings = doc["findings"].as_array().unwrap();
    let key = |source: &str| {
        findings
            .iter()
            .find(|f| f["check"] == "primary_key" && f["source"] == source)
            .unwrap_or_else(|| panic!("no primary_key finding for {source}: {doc}"))
    };
    for source in [
        "fact_orders",
        "dim_store",
        "dim_customer",
        "fact_order_lines",
    ] {
        let finding = key(source);
        assert_eq!(finding["status"], "confirmed", "{finding}");
        assert!(
            finding["why"].as_str().unwrap().contains("uniqueKey"),
            "{finding}"
        );
    }
    assert!(findings
        .iter()
        .filter(|f| f["check"] == "missing_column")
        .all(|f| f["status"] == "confirmed"));
}

/// `serve` of a run file: the one run's compiled SQL.
fn served(query: &str) -> (Value, String) {
    let run_file = fixture().join(format!("semantic/models/runs/{query}.malloy"));
    let (doc, code) = run(&[
        "serve",
        run_file.to_str().unwrap(),
        "--target",
        "retail_reporting.region_sales",
    ]);
    assert_eq!(code, Some(0), "{doc}");
    assert_eq!(doc["schema"], "kumosql/serve/v1");
    let runs = doc["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1, "{doc}");
    assert_eq!(runs[0]["status"], "compiled", "{query}: {}", runs[0]);
    let sql = runs[0]["compiled_sql"].as_str().unwrap().to_string();
    (doc, sql)
}

#[test]
fn serve_compiles_the_named_queries() {
    // temporal filter, join_one
    let (doc, sql) = served("revenue_by_region");
    assert!(
        sql.contains("LEFT JOIN `acme-retail.retail.stores` AS store"),
        "{sql}"
    );
    assert!(
        sql.contains("DATE_SUB(DATE_TRUNC(CURRENT_DATE(), MONTH), INTERVAL 12 MONTH)"),
        "{sql}"
    );
    assert!(sql.contains("GROUP BY store.region"), "{sql}");
    assert!(doc["assumptions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a.as_str().unwrap().contains("relative times")));

    // `?` alternation, `this year`, a pick dimension and a ratio measure
    let (_, sql) = served("web_orders_this_year");
    assert!(sql.contains("base.channel IN ('web', 'app')"), "{sql}");
    assert!(sql.contains("DATE_TRUNC(CURRENT_DATE(), YEAR)"), "{sql}");
    assert!(
        sql.contains("CASE WHEN base.order_amount >= 250 THEN 'large'"),
        "{sql}"
    );
    assert!(sql.contains("NULLIF(COUNT(*), 0)"), "{sql}");

    // join_many: the order-level sum is keyed (symmetric), the line-level sum is plain
    let (doc, sql) = served("units_by_region");
    assert!(
        sql.contains("FARM_FINGERPRINT(CAST(base.order_id AS STRING))"),
        "{sql}"
    );
    assert!(sql.contains("SUM(lines.quantity)"), "{sql}");
    assert!(
        sql.contains("LEFT JOIN `acme-retail.retail.order_lines` AS lines"),
        "{sql}"
    );
    assert!(doc["assumptions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a.as_str().unwrap().contains("join_many `lines`")));

    // applied pick (`x ? pick ... when ...`) and a pick through a join
    let (_, sql) = served("customers_by_tier");
    assert!(
        sql.contains("CASE WHEN base.loyalty_tier = 'gold' THEN 'Gold'"),
        "{sql}"
    );
    assert!(
        sql.contains("WHEN home_store.region = 'east' THEN 'coastal'"),
        "{sql}"
    );
    assert!(
        sql.contains("COUNT(CASE WHEN base.is_active THEN 1 END)"),
        "{sql}"
    );

    // now
    let (doc, sql) = served("orders_placed_so_far");
    assert!(sql.contains("base.order_ts < CURRENT_TIMESTAMP()"), "{sql}");
    assert!(doc["assumptions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a.as_str().unwrap().contains("`now`")));
}

#[test]
#[ignore = "serve does not apply `rename:` yet: every field of a source that renames one (here dim_product) is unconfirmed, so a run reading `product.category` is unknown"]
fn serve_reads_through_a_source_with_a_rename() {
    let (_, sql) = served("units_by_category");
    assert!(sql.contains("product.category"), "{sql}");
}

#[test]
fn cube_plan_plans_the_configured_output_specs() {
    let (doc, code) = run(&["cube-plan"]);
    assert_eq!(code, Some(0), "{doc}");
    assert_eq!(doc["schema"], "kumosql/cube-plan/v1");
    let semantic = &doc["semantic"];
    assert_eq!(semantic["spec"], "kumosql/output-spec/v1");
    // two spec files; README.yaml in the folder declares no spec and is skipped
    assert_eq!(semantic["measures_total"], 7, "{semantic}");
    assert_eq!(semantic["measures_covered"], 7, "{semantic}");
    assert_eq!(semantic["share_covered"], 1.0);
    let outputs: Vec<&str> = doc["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["id"].as_str().unwrap())
        .collect();
    for id in [
        "revenue_by_region_day",
        "web_revenue_by_store",
        "units_by_region",
    ] {
        assert!(outputs.contains(&id), "{outputs:?}");
    }
    assert!(
        !doc["intermediates"].as_array().unwrap().is_empty(),
        "{doc}"
    );
    // the join_many measure is a family of its own, merged back onto the base
    assert!(outputs.contains(&"units_by_region.lines"), "{outputs:?}");

    let result = mcp("cube_plan", "cube", serde_json::json!({}));
    assert_eq!(result["counts"]["measures_total"], 7, "{result}");
}

#[test]
fn check_fd_contracts_resolves_semantic_names_through_logical_tables_and_naming() {
    let result = mcp(
        "check_fd_contracts",
        "fd",
        serde_json::json!({"max_bytes": 60000}),
    );
    assert_eq!(result["contracts_from"], "semantic.contracts");
    assert_eq!(result["logical_tables_from"], "semantic.logical_tables");
    let counts = &result["counts"];
    assert_eq!(counts["contracts_checked"], 3, "{result}");
    assert_eq!(counts["valid"], 3);
    assert_eq!(counts["resolved"], 3);
    assert_eq!(counts["unresolved"], 0);
    assert_eq!(counts["entity_ready"], 2);
    // the tie_breaker ends in order_id, the uniqueKey of the model fact_orders resolves to
    assert_eq!(counts["pick_deterministic"], 1, "{result}");
    assert_eq!(counts["pick_non_deterministic"], 0);
    assert_eq!(counts["with_consumers"], 2);
    // the equivalence file among semantic.contracts is a stand-in document
    assert_eq!(counts["skipped_documents"], 1);
    assert_eq!(counts["logical_tables"], 6);

    let results = result["results"].as_array().unwrap();
    assert_eq!(results.len(), 3, "{result}");
    let by_id = |id: &str| results.iter().find(|r| r["id"] == id).unwrap();
    let pick = by_id("customer_first_store_pick");
    assert_eq!(pick["shape"], "fd_spec");
    assert_eq!(pick["tie_status"], "deterministic");
    let owner = &pick["resolution"]["owner"];
    assert_eq!(owner["name"], "fact_orders");
    assert_eq!(owner["logical_table"], "retail.orders");
    assert_eq!(owner["method"], "dataform_naming");
    assert_eq!(owner["key"], "acme-retail.retail_e2e_dev.orders");
    assert_eq!(
        strings(&pick["consumers"]),
        ["acme-retail.retail_e2e_dev.daily_store_sales"]
    );
    // a qualified deployed name resolves through the suffix without a logical name
    let store = by_id("store_region");
    assert_eq!(store["resolution"]["owner"]["method"], "dataform_naming");
    assert!(store["resolution"]["owner"].get("logical_table").is_none());
    assert_eq!(
        strings(&store["consumers"]),
        ["acme-retail.retail_assertions_e2e_dev.known_regions"]
    );
    let customer = by_id("customer_profile_attributes");
    assert_eq!(
        customer["resolution"]["owner"]["key"],
        "acme-retail.retail_e2e_dev.customers"
    );
    assert_eq!(
        strings(&customer["builders"]),
        ["acme-retail.retail_e2e_dev.customers"]
    );
    assert!(
        customer["consumers"].as_array().unwrap().is_empty(),
        "{customer}"
    );
}

#[test]
fn check_stand_ins_classifies_consumers_and_excludes_the_canonical_builder() {
    let result = mcp(
        "check_stand_ins",
        "si",
        serde_json::json!({"max_bytes": 60000}),
    );
    assert_eq!(result["contracts_from"], "semantic.contracts");
    assert_eq!(result["logical_tables_from"], "semantic.logical_tables");
    let counts = &result["counts"];
    assert_eq!(counts["contracts_checked"], 2, "{result}");
    assert_eq!(counts["invalid_contracts"], 0);
    assert_eq!(counts["unresolved_tables"], 0);
    assert_eq!(counts["compliant_consumers"], 2);
    assert_eq!(counts["non_compliant_consumers"], 1);
    assert_eq!(counts["unknown_consumers"], 0);
    // the three header-less FD specs are skipped
    assert_eq!(counts["skipped_documents"], 3);

    let resolutions = result["resolutions"].as_array().unwrap();
    assert_eq!(resolutions.len(), 4, "{result}");
    assert!(resolutions.iter().all(|r| r["status"] == "resolved"));
    let canonical = resolutions
        .iter()
        .find(|r| r["name"] == "dim_store")
        .unwrap();
    assert_eq!(canonical["side"], "canonical");
    assert_eq!(canonical["logical_table"], "retail.stores");
    assert_eq!(canonical["key"], "acme-retail.retail_e2e_dev.stores");

    let status = |model: &str| {
        result["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["consumer_model"] == model)
            .unwrap_or_else(|| panic!("{model} not classified: {result}"))["status"]
            .clone()
    };
    assert_eq!(
        status("acme-retail.retail_reporting_e2e_dev.region_sales"),
        "compliant"
    );
    assert_eq!(
        status("acme-retail.retail_reporting_e2e_dev.customer_roster"),
        "compliant"
    );
    assert_eq!(
        status("acme-retail.retail_reporting_e2e_dev.store_overview"),
        "non_compliant"
    );
    let excluded = result["excluded_consumers"].as_array().unwrap();
    assert_eq!(excluded.len(), 1, "{result}");
    assert_eq!(excluded[0]["model"], "acme-retail.retail_e2e_dev.customers");
    assert_eq!(
        excluded[0]["contract_id"],
        "staged_customers_are_dim_customer"
    );
}

#[test]
fn explicit_logical_tables_replace_the_configured_ones() {
    // inline names replace semantic.logical_tables: dim_customer is no longer known
    let result = mcp(
        "check_stand_ins",
        "si-text",
        serde_json::json!({
            "logical_tables_text": "source: dim_store\ntable: retail.stores\n",
            "max_bytes": 60000
        }),
    );
    assert_eq!(result["logical_tables_from"], "logical_tables");
    assert_eq!(result["counts"]["logical_tables"], 1);
    assert_eq!(result["counts"]["unresolved_tables"], 1, "{result}");

    // without the config there are no logical names: the canonical source names do not resolve
    let root = fixture();
    let args = Arguments::new(
        "si-noconfig",
        serde_json::json!({"paths": ["semantic/equivalences.yaml"], "max_bytes": 60000}),
    );
    let (doc, code) = run_with(
        &["--no-config"],
        &[
            "mcp",
            "call",
            root.to_str().unwrap(),
            "check_stand_ins",
            "--arguments",
            args.path(),
        ],
    );
    assert_eq!(code, Some(0), "{doc}");
    assert!(doc["result"].get("logical_tables_from").is_none(), "{doc}");
    assert_eq!(doc["result"]["counts"]["unresolved_tables"], 2, "{doc}");
}

#[test]
fn semantic_coverage_counts_output_specs_dashboards_and_suffixed_models() {
    let result = mcp(
        "semantic_coverage",
        "coverage",
        serde_json::json!({
            "bi_dashboards": "semantic/dashboards/bi_dashboards.yaml",
            "max_bytes": 60000
        }),
    );
    let counts = &result["counts"];
    assert_eq!(counts["malloy_sources"], 6, "{result}");
    assert_eq!(counts["malloy_measures"], 15);
    assert_eq!(counts["output_specs"], 3);
    assert_eq!(counts["skipped_documents"], 1);
    // one catalog dashboard and two BI dashboards
    assert_eq!(counts["dashboards"], 3);
    assert_eq!(counts["catalog_tables"], 2);
    assert_eq!(counts["catalog_metrics"], 2);
    let inputs = &result["inputs"];
    assert_eq!(inputs["bi_dashboards"], 2);
    assert_eq!(inputs["malloy"], "semantic.models");
    assert_eq!(inputs["output_specs"], "semantic.output_specs");
    assert_eq!(inputs["catalog"], "semantic.catalog");

    let layer = |name: &str| {
        result["layers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["layer"] == name)
            .unwrap()
            .clone()
    };
    // the six tables the Malloy sources name, written as deployed, cover the suffixed models
    assert_eq!(layer("sqlx_to_malloy")["covered"], 6, "{result}");
    assert_eq!(layer("sqlx_to_catalog")["covered"], 2, "{result}");
    assert_eq!(layer("catalog_to_dashboards")["covered"], 2);
    let uncovered = strings(&result["uncovered_tables"]);
    assert!(!uncovered.contains(&"acme-retail.retail_e2e_dev.orders".to_string()));
    assert!(result.get("catalog_findings").is_none(), "{result}");
}

#[test]
fn plan_refactor_plans_from_the_config_within_its_budget() {
    let start = Instant::now();
    let (doc, code) = run(&[
        "plan-refactor",
        "--keep",
        "auto",
        "--admit",
        "data",
        "--max-seconds",
        "300",
    ]);
    assert!(start.elapsed() < Duration::from_secs(300));
    assert_eq!(code, Some(0), "{doc}");
    assert_eq!(doc["schema"], "kumosql/plan-refactor/v1");
    assert!(doc.get("budget_exhausted").is_none(), "{doc}");
    assert_eq!(doc["verified"], true, "{doc}");
    let stages: Vec<&str> = doc["stages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["stage"].as_str().unwrap())
        .collect();
    assert_eq!(
        stages,
        ["stand_ins", "cube_plan", "shared_models", "dead_upstream"]
    );
    // the stand-in contracts come from semantic.contracts, their canonical source names through
    // semantic.logical_tables
    let stand_ins = &doc["stages"][0];
    assert_eq!(stand_ins["included"], true, "{stand_ins}");
    let changed = strings(&stand_ins["changed_files"]);
    assert!(changed.contains(&"definitions/reporting/region_sales.sqlx".to_string()));
    assert!(changed.contains(&"definitions/reporting/customer_roster.sqlx".to_string()));
    let refused = doc["stand_in_checks"].as_array().unwrap();
    assert_eq!(refused.len(), 1, "{doc}");
    assert_eq!(
        refused[0]["reader"],
        "acme-retail.retail_reporting_e2e_dev.store_overview"
    );
    assert_eq!(refused[0]["canonical"], "retail.stores");
    assert_eq!(refused[0]["reasons"][0]["code"], "consumer_not_compliant");
    let steps = doc["plan"]["steps"].as_array().unwrap();
    assert_eq!(steps[0]["op"], "replace_stand_in");

    // A budget spent before the first stage: every stage is skipped, the run still answers.
    let (doc, code) = run(&[
        "plan-refactor",
        "--keep",
        "auto",
        "--admit",
        "data",
        "--max-seconds",
        "0.001",
    ]);
    assert_eq!(code, Some(0), "{doc}");
    assert_eq!(doc["budget_exhausted"], true, "{doc}");
    assert_eq!(
        strings(&doc["skipped_stages"]),
        ["stand_ins", "cube_plan", "shared_models", "dead_upstream"]
    );
}

#[test]
fn plan_refactor_takes_logical_tables_as_a_flag() {
    // the config's contracts without its logical tables: the canonical source names are unknown
    let root = fixture();
    let equivalences = root.join("semantic/equivalences.yaml");
    let sources = root.join("semantic/sources");
    let base = [
        "plan-refactor",
        root.to_str().unwrap(),
        "--keep",
        "auto",
        "--admit",
        "data",
        "--max-seconds",
        "300",
        "--stand-ins",
        equivalences.to_str().unwrap(),
    ];
    let (doc, code) = run_with(&["--no-config"], &base);
    assert_eq!(code, Some(0), "{doc}");
    assert_eq!(doc["stages"][0]["included"], false, "{doc}");
    assert!(doc["stand_in_checks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["reasons"][0]["code"] == "canonical_not_in_project"));

    let mut with_flag = base.to_vec();
    with_flag.extend(["--logical-tables", sources.to_str().unwrap()]);
    let (doc, code) = run_with(&["--no-config"], &with_flag);
    assert_eq!(code, Some(0), "{doc}");
    assert_eq!(doc["stages"][0]["included"], true, "{doc}");
}
