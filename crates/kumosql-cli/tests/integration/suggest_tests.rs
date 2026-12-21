//! `kumosql suggest-tests` and `kumosql plan-refactor --suggest-tests` through the binary:
//! acceptance fixtures (a) stand-in candidate discovery, (b) shared premise dedup and ranking,
//! `--top`, `--max-seconds`, schema validation, draft contract validation, and never-admitted
//! guarantees. Synthetic projects with generic names only, offline.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use kumosql_cli::{Command, SUGGEST_TESTS_REQUEST_SCHEMA};
use serde_json::{json, Value};

const STAND_IN_JSON_SCHEMA: &str =
    include_str!("../../../kumosql-contracts/schemas/stand-in.schema.json");

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn cli(dir: &Path, args: &[&str]) -> (Value, String, Option<i32>) {
    let out = Process::new(BIN)
        .args(args)
        .arg("--no-config")
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("kumosql binary runs");
    (
        serde_json::from_slice(&out.stdout).unwrap_or(Value::Null),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

fn validate_schema(schema_text: &str, doc: &Value, label: &str) {
    let schema: Value = serde_json::from_str(schema_text).unwrap();
    jsonschema::meta::validate(&schema).unwrap();
    let errors: Vec<String> = jsonschema::validator_for(&schema)
        .unwrap()
        .iter_errors(doc)
        .map(|e| e.to_string())
        .collect();
    assert!(
        errors.is_empty(),
        "{label} failed schema validation: {errors:?}\n{doc}"
    );
}

fn write_files(root: &Path, files: &[(&str, &str)]) {
    let _ = fs::remove_dir_all(root);
    for (rel, body) in files {
        let target = root.join(rel);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, body).unwrap();
    }
}

fn routes_project(name: &str) -> (PathBuf, PathBuf) {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-suggest-tests")
        .join(format!("{name}-{}", std::process::id()));
    let project = dir.join("project");
    write_files(
        &project,
        &[
            (
                "workflow_settings.yaml",
                "defaultProject: p\ndefaultDataset: d\n",
            ),
            (
                "definitions/sources/legacy_raw_routes.sqlx",
                "config { type: \"declaration\", schema: \"legacy_raw\", name: \"routes\", columns: { route_id: \"INT64\", origin: \"STRING\", destination: \"STRING\", distance_km: \"FLOAT64\", updated_at: \"TIMESTAMP\" } }\n",
            ),
            (
                "definitions/sources/curated_raw_routes.sqlx",
                "config { type: \"declaration\", schema: \"curated_raw\", name: \"routes\", columns: { route_id: \"INT64\", origin: \"STRING\", destination: \"STRING\", distance_km: \"FLOAT64\", updated_at: \"TIMESTAMP\", region: \"STRING\" } }\n",
            ),
            (
                "definitions/sources/other_raw_customers.sqlx",
                "config { type: \"declaration\", schema: \"other_raw\", name: \"customers\", columns: { customer_id: \"INT64\", name: \"STRING\" } }\n",
            ),
            (
                "definitions/legacy_route_stats.sqlx",
                "config { type: \"table\" }\nSELECT origin, COUNT(*) AS n, SUM(distance_km) AS km FROM ${ref(\"legacy_raw\", \"routes\")} GROUP BY origin\n",
            ),
            (
                "definitions/route_stats.sqlx",
                "config { type: \"table\" }\nSELECT origin, COUNT(*) AS n, SUM(distance_km) AS km FROM ${ref(\"curated_raw\", \"routes\")} GROUP BY origin\n",
            ),
            (
                "definitions/legacy_long_routes.sqlx",
                "config { type: \"table\" }\nSELECT route_id, origin, destination, distance_km FROM ${ref(\"legacy_raw\", \"routes\")} WHERE distance_km > 500\n",
            ),
            (
                "definitions/long_routes.sqlx",
                "config { type: \"table\" }\nSELECT route_id, origin, destination, distance_km FROM ${ref(\"curated_raw\", \"routes\")} WHERE distance_km > 500 AND origin <> destination\n",
            ),
            (
                "definitions/dashboard_feed.sqlx",
                "config { type: \"view\" }\nSELECT s.origin, s.km, l.route_id FROM ${ref(\"legacy_route_stats\")} AS s JOIN ${ref(\"legacy_long_routes\")} AS l ON l.origin = s.origin\n",
            ),
            (
                "definitions/customer_names.sqlx",
                "config { type: \"view\" }\nSELECT customer_id, name FROM ${ref(\"other_raw\", \"customers\")}\n",
            ),
        ],
    );
    let schema = dir.join("schema.json");
    fs::write(
        &schema,
        r#"{
  "p.legacy_raw.routes": {
    "fields": [
      {"name": "route_id", "type": "INT64"},
      {"name": "origin", "type": "STRING"},
      {"name": "destination", "type": "STRING"},
      {"name": "distance_km", "type": "FLOAT64"},
      {"name": "updated_at", "type": "TIMESTAMP"}
    ]
  },
  "p.curated_raw.routes": {
    "unique_keys": [["route_id"]],
    "fields": [
      {"name": "route_id", "type": "INT64"},
      {"name": "origin", "type": "STRING"},
      {"name": "destination", "type": "STRING"},
      {"name": "distance_km", "type": "FLOAT64"},
      {"name": "updated_at", "type": "TIMESTAMP"},
      {"name": "region", "type": "STRING"}
    ]
  },
  "p.other_raw.customers": {
    "fields": [
      {"name": "customer_id", "type": "INT64"},
      {"name": "name", "type": "STRING"}
    ]
  }
}"#,
    )
    .unwrap();
    (project, schema)
}

fn orders_project(name: &str) -> (PathBuf, PathBuf) {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-suggest-tests")
        .join(format!("{name}-{}", std::process::id()));
    let project = dir.join("project");
    write_files(
        &project,
        &[
            (
                "workflow_settings.yaml",
                "defaultProject: p\ndefaultDataset: d\n",
            ),
            (
                "definitions/sources/orders.sqlx",
                "config { type: \"declaration\", schema: \"raw\", name: \"orders\" }\n",
            ),
            (
                "definitions/sources/dim.sqlx",
                "config { type: \"declaration\", schema: \"raw\", name: \"dim\" }\n",
            ),
            (
                "definitions/sources/refunds.sqlx",
                "config { type: \"declaration\", schema: \"raw\", name: \"refunds\" }\n",
            ),
            (
                "definitions/sources/stores.sqlx",
                "config { type: \"declaration\", schema: \"raw\", name: \"stores\" }\n",
            ),
            (
                "definitions/east_a.sqlx",
                "config { type: \"table\" }\nSELECT o.id, o.amount FROM ${ref(\"raw\", \"orders\")} AS o LEFT JOIN ${ref(\"raw\", \"dim\")} AS d ON o.k = d.k WHERE o.region = 'east'\n",
            ),
            (
                "definitions/east_b.sqlx",
                "config { type: \"table\" }\nSELECT o.id, o.amount FROM ${ref(\"raw\", \"orders\")} AS o LEFT JOIN ${ref(\"raw\", \"dim\")} AS d ON o.k = d.k AND d.name IS NOT NULL WHERE o.region = 'east'\n",
            ),
            (
                "definitions/west_a.sqlx",
                "config { type: \"table\" }\nSELECT o.id, o.amount FROM ${ref(\"raw\", \"orders\")} AS o LEFT JOIN ${ref(\"raw\", \"dim\")} AS d ON o.k = d.k WHERE o.region = 'west'\n",
            ),
            (
                "definitions/west_b.sqlx",
                "config { type: \"table\" }\nSELECT o.id, o.amount FROM ${ref(\"raw\", \"orders\")} AS o LEFT JOIN ${ref(\"raw\", \"dim\")} AS d ON o.k = d.k AND d.name IS NOT NULL WHERE o.region = 'west'\n",
            ),
            (
                "definitions/north_a.sqlx",
                "config { type: \"table\" }\nSELECT o.id, o.amount FROM ${ref(\"raw\", \"orders\")} AS o LEFT JOIN ${ref(\"raw\", \"dim\")} AS d ON o.k = d.k WHERE o.region = 'north'\n",
            ),
            (
                "definitions/north_b.sqlx",
                "config { type: \"table\" }\nSELECT o.id, o.amount FROM ${ref(\"raw\", \"orders\")} AS o LEFT JOIN ${ref(\"raw\", \"dim\")} AS d ON o.k = d.k AND d.name IS NOT NULL WHERE o.region = 'north'\n",
            ),
            (
                "definitions/refunds_a.sqlx",
                "config { type: \"table\" }\nSELECT r.id, r.amount FROM ${ref(\"raw\", \"refunds\")} AS r LEFT JOIN ${ref(\"raw\", \"stores\")} AS s ON r.store = s.store WHERE r.amount > 0\n",
            ),
            (
                "definitions/refunds_b.sqlx",
                "config { type: \"table\" }\nSELECT r.id, r.amount FROM ${ref(\"raw\", \"refunds\")} AS r LEFT JOIN ${ref(\"raw\", \"stores\")} AS s ON r.store = s.store AND s.city IS NOT NULL WHERE r.amount > 0\n",
            ),
        ],
    );
    let schema = dir.join("schema.json");
    fs::write(
        &schema,
        r#"{
  "p.raw.orders": {"fields": [{"name": "id", "type": "INT64"}, {"name": "k", "type": "INT64"}, {"name": "region", "type": "STRING"}, {"name": "amount", "type": "INT64"}]},
  "p.raw.dim": {"fields": [{"name": "k", "type": "INT64"}, {"name": "name", "type": "STRING"}]},
  "p.raw.refunds": {"fields": [{"name": "id", "type": "INT64"}, {"name": "store", "type": "INT64"}, {"name": "amount", "type": "INT64"}]},
  "p.raw.stores": {"fields": [{"name": "store", "type": "INT64"}, {"name": "city", "type": "STRING"}]}
}"#,
    )
    .unwrap();
    (project, schema)
}

#[test]
fn routes_suggest_tests_discovers_stand_in_and_validates_schemas() {
    let (project, schema) = routes_project("cli-routes");
    let proj = project.to_str().unwrap();
    let sch = schema.to_str().unwrap();
    let (doc, err, code) = cli(
        &project,
        &["suggest-tests", proj, "--schema", sch, "--min-nodes", "4"],
    );
    assert_eq!(code, Some(0), "{err}\n{doc}");
    validate_schema(Command::SuggestTests.json_schema(), &doc, "suggest-tests");
    assert_eq!(doc["executed"], false);
    assert_eq!(doc["recommendations"][0]["kind"], "stand_in_candidate");
    let first = &doc["recommendations"][0];
    let draft_doc = &first["draft_contract"]["document"];
    validate_schema(STAND_IN_JSON_SCHEMA, draft_doc, "draft stand-in contract");
    let check_sql = first["check_sql"].as_str().unwrap();
    let (sql_ok, err, code) = cli(&project, &["sql-validate", check_sql]);
    assert_eq!(code, Some(0), "{err}\n{sql_ok}");
    assert_eq!(sql_ok["valid"], true, "{sql_ok}");
    let extra_names: Vec<&str> = first["extra_checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["name"].as_str())
        .collect();
    assert!(extra_names.contains(&"reconcile_sql"), "{extra_names:?}");
    assert!(extra_names.contains(&"key_check_sql"), "{extra_names:?}");

    // without --schema, extra_checks is empty and check_sql is still present
    let (no_schema, err, code) = cli(&project, &["suggest-tests", proj, "--min-nodes", "4"]);
    assert_eq!(code, Some(0), "{err}\n{no_schema}");
    validate_schema(
        Command::SuggestTests.json_schema(),
        &no_schema,
        "suggest-tests no schema",
    );
    assert_eq!(no_schema["recommendations"][0]["extra_checks"], json!([]));
    assert!(!no_schema["recommendations"][0]["check_sql"]
        .as_str()
        .unwrap()
        .is_empty());
}

#[test]
fn orders_deduplicates_shared_uniqueness_premise_and_honors_top_and_budget() {
    let (project, schema) = orders_project("cli-orders");
    let proj = project.to_str().unwrap();
    let sch = schema.to_str().unwrap();
    let (doc, err, code) = cli(
        &project,
        &[
            "suggest-tests",
            proj,
            "--schema",
            sch,
            "--min-nodes",
            "4",
            "--no-discover-stand-ins",
        ],
    );
    assert_eq!(code, Some(0), "{err}\n{doc}");
    validate_schema(
        Command::SuggestTests.json_schema(),
        &doc,
        "orders suggest-tests",
    );
    let recs = doc["recommendations"].as_array().unwrap();
    assert!(recs.len() >= 2, "{doc}");
    assert_eq!(recs[0]["kind"], "uniqueness_check");
    assert_eq!(recs[0]["premise"]["table"], "p.raw.dim");
    assert_eq!(
        recs[0]["unlocks"]["sole_blocker"]["near_duplicate_merges"],
        3
    );

    // --top 1 truncates after ranking
    let (top_one, err, code) = cli(
        &project,
        &[
            "suggest-tests",
            proj,
            "--schema",
            sch,
            "--min-nodes",
            "4",
            "--no-discover-stand-ins",
            "--top",
            "1",
        ],
    );
    assert_eq!(code, Some(0), "{err}\n{top_one}");
    validate_schema(Command::SuggestTests.json_schema(), &top_one, "top 1");
    assert_eq!(top_one["shown"], 1);
    assert!(top_one["total"].as_u64().unwrap() >= 2);

    // tiny --max-seconds returns partial
    let (partial, err, code) = cli(
        &project,
        &[
            "suggest-tests",
            proj,
            "--schema",
            sch,
            "--min-nodes",
            "4",
            "--max-seconds",
            "0.0001",
        ],
    );
    assert_eq!(code, Some(0), "{err}\n{partial}");
    validate_schema(Command::SuggestTests.json_schema(), &partial, "partial");
    assert_eq!(partial["partial"], true);

    // --request document validates and works
    let req_path = project.parent().unwrap().join("request.json");
    let req = json!({
        "schema": "kumosql/suggest-tests-request/v1",
        "top": 1,
        "min_nodes": 4,
        "discover_stand_ins": false
    });
    validate_schema(SUGGEST_TESTS_REQUEST_SCHEMA, &req, "request");
    fs::write(&req_path, serde_json::to_string(&req).unwrap()).unwrap();
    let (from_req, err, code) = cli(
        &project,
        &[
            "suggest-tests",
            proj,
            "--schema",
            sch,
            "--request",
            req_path.to_str().unwrap(),
        ],
    );
    assert_eq!(code, Some(0), "{err}\n{from_req}");
    assert_eq!(from_req["shown"], 1);
}

#[test]
fn plan_refactor_with_suggest_tests_attaches_section_without_admitting() {
    let (project, schema) = routes_project("cli-plan-suggest");
    let proj = project.to_str().unwrap();
    let sch = schema.to_str().unwrap();
    let (doc, err, code) = cli(
        &project,
        &[
            "plan-refactor",
            proj,
            "--keep",
            "dashboard_feed",
            "--schema",
            sch,
            "--suggest-tests",
            "--suggest-tests-top",
            "1",
        ],
    );
    assert_eq!(code, Some(0), "{err}\n{doc}");
    validate_schema(
        Command::PlanRefactor.json_schema(),
        &doc,
        "plan-refactor --suggest-tests",
    );
    // discovered stand-ins are never admitted into the plan
    assert_eq!(doc["stages"][0]["reason"], "no_input");
    let suggested = &doc["suggested_tests"];
    assert_eq!(suggested["executed"], false);
    assert!(suggested["shown"].as_u64().unwrap() <= 1);
    assert!(suggested["recommendations"].is_array());
}

#[test]
fn suggest_tests_help_and_capabilities_are_wired() {
    let (caps, err, code) = cli(Path::new("."), &["capabilities"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(caps["commands"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["name"] == "suggest-tests"));
    let out = Process::new(BIN)
        .args(["suggest-tests", "--help"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(help.contains("--max-seconds"));
    assert!(help.contains("--top"));
    assert!(!help.contains("SELECT "));
}

#[test]
fn suggest_tests_is_deterministic_and_plan_refactor_honors_tight_budget() {
    let (orders, orders_schema) = orders_project("cli-orders-det");
    let proj = orders.to_str().unwrap();
    let sch = orders_schema.to_str().unwrap();
    let args = ["suggest-tests", proj, "--schema", sch, "--min-nodes", "4"];
    let (first, err, code) = cli(&orders, &args);
    assert_eq!(code, Some(0), "{err}\n{first}");
    let (second, err, code) = cli(&orders, &args);
    assert_eq!(code, Some(0), "{err}\n{second}");
    assert_eq!(first["partial"], false);
    assert_eq!(
        serde_json::to_string(&first).unwrap(),
        serde_json::to_string(&second).unwrap()
    );

    let (routes, routes_schema) = routes_project("cli-plan-tight-budget");
    let started = std::time::Instant::now();
    let (doc, err, code) = cli(
        &routes,
        &[
            "plan-refactor",
            routes.to_str().unwrap(),
            "--keep",
            "dashboard_feed",
            "--schema",
            routes_schema.to_str().unwrap(),
            "--max-seconds",
            "0.001",
            "--suggest-tests",
        ],
    );
    let elapsed = started.elapsed();
    assert_eq!(code, Some(0), "{err}\n{doc}");
    validate_schema(
        Command::PlanRefactor.json_schema(),
        &doc,
        "plan-refactor tight budget --suggest-tests",
    );
    assert_eq!(doc["suggested_tests"]["partial"], true);
    assert_eq!(doc["suggested_tests"]["executed"], false);
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "plan-refactor --max-seconds 0.001 --suggest-tests took {elapsed:?}"
    );
}

#[test]
fn wrapper_stand_ins_and_model_overlap_end_to_end_validate_schemas() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-suggest-tests")
        .join(format!("ws3-{}", std::process::id()));
    let project = dir.join("project");
    write_files(
        &project,
        &[
            (
                "workflow_settings.yaml",
                "defaultProject: p\ndefaultDataset: d\n",
            ),
            (
                "definitions/sources/raw_routes.sqlx",
                "config { type: \"declaration\", schema: \"raw_ops\", name: \"routes\", columns: { route_id: \"INT64\", origin: \"STRING\", dest: \"STRING\", service_date: \"DATE\", active: \"BOOL\" } }\n",
            ),
            (
                "definitions/sources/cal_legacy.sqlx",
                "config { type: \"declaration\", schema: \"raw\", name: \"calendar_legacy\", columns: { cal_date: \"DATE\", fiscal_week: \"INT64\" } }\n",
            ),
            (
                "definitions/sources/cal_curated.sqlx",
                "config { type: \"declaration\", schema: \"curated\", name: \"calendar\", columns: { cal_date: \"DATE\", fiscal_week: \"INT64\" } }\n",
            ),
            (
                "definitions/stg_a_routes.sqlx",
                "config { type: \"table\", schema: \"stg_src\", name: \"routes\" }\nSELECT route_id, origin, dest, service_date FROM ${ref(\"raw_ops\", \"routes\")} WHERE active = TRUE\n",
            ),
            (
                "definitions/stg_b_routes.sqlx",
                "config { type: \"view\", schema: \"stg_alt\", name: \"routes\" }\nSELECT route_id, origin, dest, service_date FROM ${ref(\"raw_ops\", \"routes\")} WHERE active = TRUE QUALIFY ROW_NUMBER() OVER (PARTITION BY route_id ORDER BY service_date DESC) = 1\n",
            ),
            (
                "definitions/ops_route_base.sqlx",
                "config { type: \"table\", schema: \"ops\", name: \"route_base\" }\nWITH base AS (SELECT r.route_id, r.origin, r.dest, r.service_date FROM ${ref(\"stg_src\", \"routes\")} AS r)\nSELECT b.route_id, b.origin, b.dest, b.service_date, c.fiscal_week FROM base AS b LEFT JOIN ${ref(\"raw\", \"calendar_legacy\")} AS c ON b.service_date = c.cal_date\n",
            ),
            (
                "definitions/rpt_base_route.sqlx",
                "config { type: \"table\", schema: \"rpt\", name: \"base_route\" }\nWITH base AS (SELECT r.route_id, r.origin, r.dest, r.service_date FROM ${ref(\"stg_alt\", \"routes\")} AS r)\nSELECT b.route_id, b.origin, b.dest, b.service_date, c.fiscal_week FROM base AS b LEFT JOIN ${ref(\"curated\", \"calendar\")} AS c ON b.service_date = c.cal_date\n",
            ),
            (
                "definitions/mart_ops.sqlx",
                "config { type: \"table\", schema: \"mart\", name: \"ops_summary\" }\nSELECT route_id, origin, fiscal_week FROM ${ref(\"ops\", \"route_base\")}\n",
            ),
        ],
    );
    let schema = dir.join("schema.json");
    fs::write(
        &schema,
        r#"{
  "p.raw_ops.routes": {"unique_keys": [["route_id"]], "fields": [{"name": "route_id", "type": "INT64"}, {"name": "origin", "type": "STRING"}, {"name": "dest", "type": "STRING"}, {"name": "service_date", "type": "DATE"}, {"name": "active", "type": "BOOL"}]},
  "p.stg_src.routes": {"fields": [{"name": "route_id", "type": "INT64"}, {"name": "origin", "type": "STRING"}, {"name": "dest", "type": "STRING"}, {"name": "service_date", "type": "DATE"}]},
  "p.ops.route_base": {"fields": [{"name": "route_id", "type": "INT64"}, {"name": "origin", "type": "STRING"}, {"name": "dest", "type": "STRING"}, {"name": "service_date", "type": "DATE"}, {"name": "fiscal_week", "type": "INT64"}]},
  "p.rpt.base_route": {"fields": [{"name": "route_id", "type": "INT64"}, {"name": "origin", "type": "STRING"}, {"name": "dest", "type": "STRING"}, {"name": "service_date", "type": "DATE"}, {"name": "fiscal_week", "type": "INT64"}]}
}"#,
    )
    .unwrap();
    let proj = project.to_str().unwrap();
    let sch = schema.to_str().unwrap();
    let (doc, err, code) = cli(
        &project,
        &["suggest-tests", proj, "--schema", sch, "--min-nodes", "4"],
    );
    assert_eq!(code, Some(0), "{err}\n{doc}");
    validate_schema(
        Command::SuggestTests.json_schema(),
        &doc,
        "ws3 suggest-tests",
    );
    let recs = doc["recommendations"].as_array().unwrap();
    assert!(
        recs.iter().any(|r| {
            r["kind"] == "stand_in_candidate"
                && r["evidence"]["stand_in"] == "p.stg_src.routes"
                && r["evidence"]["relationship"] == "wrapper_vs_root"
                && r["evidence"]["hypothesis"] == true
        }),
        "{doc}"
    );
    let overlap = recs
        .iter()
        .find(|r| r["kind"] == "model_overlap_candidate")
        .unwrap_or_else(|| panic!("expected model_overlap_candidate in {doc}"));
    assert_eq!(overlap["evidence"]["hypothesis"], true);
    let extra_names: Vec<&str> = overlap["extra_checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["name"].as_str())
        .collect();
    assert!(extra_names.contains(&"reconcile_sql"), "{extra_names:?}");

    // Filter with --kinds and --collectors
    let (only_mo, err, code) = cli(
        &project,
        &[
            "suggest-tests",
            proj,
            "--schema",
            sch,
            "--min-nodes",
            "4",
            "--kinds",
            "model_overlap_candidate",
            "--collectors",
            "model_overlap",
        ],
    );
    assert_eq!(code, Some(0), "{err}\n{only_mo}");
    validate_schema(
        Command::SuggestTests.json_schema(),
        &only_mo,
        "ws3 only model_overlap",
    );
    assert!(only_mo["recommendations"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["kind"] == "model_overlap_candidate"));

    // plan-refactor --suggest-tests validates against plan-refactor schema
    let (planned, err, code) = cli(
        &project,
        &[
            "plan-refactor",
            proj,
            "--keep",
            "ops_summary",
            "--schema",
            sch,
            "--suggest-tests",
        ],
    );
    assert_eq!(code, Some(0), "{err}\n{planned}");
    validate_schema(
        Command::PlanRefactor.json_schema(),
        &planned,
        "ws3 plan-refactor --suggest-tests",
    );
}
