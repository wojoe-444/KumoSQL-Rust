//! The agent server synced with KumoSQL #937/#963 (trace hops and the cross-job chain, crosswalk,
//! rules and reconcile records), #958 (scheduled-job SQL, opaque views), #959/#969 (ratios and
//! partition pruning in check_query and project_checks), #960 (the asset index), #961
//! (check_malloy), #962 (definition conflicts), #967 (compare_queries follow-ups) and #970
//! (DELETE from a declared source, --no-cache, failures that say where). Offline throughout:
//! nothing reaches a network, every file lives in a temporary folder, and nothing is written into
//! a project.

use super::common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use common::{snapshot_tree, write};
use kumosql_mcp::index::{Options, Source};
use kumosql_mcp::{Inputs, Project, Server, Session, Settings};
use serde_json::{json, Value};
use tempfile::TempDir;

const BOUND: usize = 2000;

fn settings(root: &Path, outside: &Path) -> Settings {
    Settings {
        root: Some(root.to_path_buf()),
        profiles_dir: outside.join("profiles"),
        ..Settings::default()
    }
}

fn options(root: &Path) -> Options {
    Options {
        source: Some(Source::from_path(root)),
        warm_wait: Duration::from_secs(60),
        ..Options::default()
    }
}

/// A Dataform project of `files` (under `definitions/`) in a new folder, plus a folder outside it.
fn dataform(files: &[(&str, &str)]) -> (TempDir, TempDir) {
    let project = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    write(
        project.path(),
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: ds\n",
    );
    for (name, text) in files {
        write(project.path(), &format!("definitions/{name}"), text);
    }
    (project, outside)
}

fn inputs(outside: &Path) -> Inputs {
    Inputs {
        data_dir: Some(outside.join("home")),
        ..Inputs::default()
    }
}

fn load(root: &Path, outside: &Path, inputs: Inputs) -> Project {
    let pipeline = kumosql_mcp::index::load_with(&options(root), &[], &inputs, None)
        .expect("the project loads");
    Project::new(pipeline, Arc::new(settings(root, outside))).with_inputs(Arc::new(inputs))
}

fn call(p: &Project, tool: &str, args: Value) -> (Value, bool, usize) {
    let (body, failed) = common::call(p, tool, args);
    let used = common::size(&body);
    (body, failed, used)
}

fn ask(p: &Project, tool: &str, args: Value) -> Value {
    let (body, failed, used) = call(p, tool, args.clone());
    assert!(!failed, "{tool} {args} failed: {body}");
    assert!(used <= BOUND, "{tool} {args}: {used} bytes: {body}");
    body
}

fn text(value: &Value) -> String {
    serde_json::to_string(value).unwrap()
}

fn job_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../kumosql-pipeline/tests/fixtures/job_lineage")
}

// ------------------------------------------------------------------ trace_column hop by hop

const SMALL: &[(&str, &str)] = &[
    ("raw.sqlx", "config { type: \"table\" }\nSELECT 1 AS id, 2 AS amount, \"eu\" AS region, 7 AS spare\n"),
    ("totals.sqlx", "config { type: \"table\" }\nSELECT id, SUM(amount) AS total FROM ${ref(\"raw\")} WHERE amount > 0 GROUP BY id\n"),
    ("report.sqlx", "config { type: \"view\" }\nSELECT id, total FROM ${ref(\"totals\")} WHERE total > 10\n"),
    ("ranked.sqlx", "config { type: \"table\" }\nSELECT id, ROW_NUMBER() OVER (PARTITION BY region ORDER BY amount) AS rn FROM ${ref(\"raw\")}\n"),
];

#[test]
fn each_hop_says_how_the_value_is_computed_at_what_grain_and_what_limits_it() {
    let (project, outside) = dataform(SMALL);
    let p = load(project.path(), outside.path(), inputs(outside.path()));
    let body = ask(
        &p,
        "trace_column",
        json!({"table": "report", "column": "total"}),
    );
    let hops = body["hops"].as_array().unwrap();
    assert_eq!(hops.len(), 3, "{body}");
    assert_eq!(
        hops[0],
        json!({"column": "p.ds.report.total", "transform": "passthrough", "from": ["p.ds.totals.total"], "filters": 1})
    );
    assert_eq!(hops[1]["column"], "p.ds.totals.total");
    assert_eq!(hops[1]["transform"], "aggregate");
    assert_eq!(hops[1]["expression"], "SUM(amount)");
    assert_eq!(hops[1]["aggregation_keys"], json!(["id"]));
    assert_eq!(hops[1]["from"], json!(["p.ds.raw.amount"]));
    assert_eq!(hops[1]["filters"], 1);
    assert_eq!(hops[2]["column"], "p.ds.raw.amount");
    assert_eq!(hops[2]["expression"], "2", "{body}");
    assert_eq!(body["counts"]["hops"], 3);
    assert!(body["counts"].get("job_steps").is_none());
    // the conditions themselves are said once per model, not repeated under each hop
    let groups = body["filters_by_model"].as_array().unwrap();
    let models: Vec<&Value> = groups.iter().map(|g| &g["model"]).collect();
    assert_eq!(models, vec!["p.ds.report", "p.ds.totals"], "{body}");
    assert!(groups
        .iter()
        .all(|g| g["filters"].as_array().unwrap().len() == 1));
    assert!(text(&groups[0]["filters"]).contains("total > 10"));
}

#[test]
fn a_window_hop_names_its_partition() {
    let (project, outside) = dataform(SMALL);
    let p = load(project.path(), outside.path(), inputs(outside.path()));
    let body = ask(
        &p,
        "trace_column",
        json!({"table": "ranked", "column": "rn"}),
    );
    let first = &body["hops"][0];
    assert_eq!(first["transform"], "window", "{body}");
    assert_eq!(first["partition_keys"], json!(["region"]));
    assert!(first["expression"]
        .as_str()
        .unwrap()
        .starts_with("ROW_NUMBER() OVER"));
    assert!(first.get("aggregation_keys").is_none());
}

#[test]
fn the_trace_runs_through_each_step_of_a_scheduled_job() {
    let outside = TempDir::new().unwrap();
    let root = job_fixture().join("dataform");
    let mut given = inputs(outside.path());
    given.job_sql = vec![job_fixture().join("jobs")];
    let p = load(&root, outside.path(), given);
    let body = ask(
        &p,
        "trace_column",
        json!({"table": "daily_revenue", "column": "daily_revenue"}),
    );
    assert_eq!(body["complete"], true, "{body}");
    let chain: Vec<(Value, Value, Value)> = body["hops"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| (h["column"].clone(), h["job_id"].clone(), h["step"].clone()))
        .collect();
    assert_eq!(
        chain,
        vec![
            (
                json!("shop-analytics.marts.daily_revenue.daily_revenue"),
                Value::Null,
                Value::Null
            ),
            (
                json!("shop-legacy.sandbox.orders_daily.revenue"),
                json!("daily_orders"),
                json!(2)
            ),
            (
                json!("shop-legacy.sandbox.orders_clean.amount"),
                json!("daily_orders"),
                json!(1)
            ),
            // the temporary table step 1 reads is a hop of its own
            (
                json!("shop-legacy._script_daily_orders.paid.amount"),
                json!("daily_orders"),
                json!(3)
            ),
        ],
        "{body}"
    );
    let daily = &body["hops"][1];
    assert_eq!(daily["transform"], "aggregate");
    assert_eq!(daily["aggregation_keys"], json!(["order_day"]));
    assert_eq!(daily["expression"], "SUM(amount)");
    assert_eq!(body["counts"]["job_steps"], 3);
    assert!(
        body["answer"]
            .as_str()
            .unwrap()
            .contains("scheduled job daily_orders (steps 2, 1, 3)"),
        "{body}"
    );
    assert_eq!(body["sources"], json!(["shop-legacy.raw.orders.amount"]));
    assert!(
        body["next"].as_array().unwrap().iter().any(|s| s
            .as_str()
            .unwrap()
            .contains("(job daily_orders step 2) for the scheduled job's SQL")),
        "{body}"
    );
}

const VIEW_GRAPH: &str = r#"{
  "projectConfig": {"defaultDatabase": "p", "defaultSchema": "m"},
  "declarations": [{"target": {"database": "p", "schema": "rep", "name": "v_seg"}}],
  "tables": [{"target": {"database": "p", "schema": "m", "name": "out"}, "query": "SELECT customer_id, segment FROM `p.rep.v_seg`", "type": "table"}]
}"#;

/// The compiled graph above, with `p.rep.v_seg` known to be a view through the saved BigQuery
/// catalog in the data folder (its definition not loaded).
fn view_project(source_schema: Option<Value>, view_known: bool) -> (TempDir, Project) {
    let dir = TempDir::new().unwrap();
    let graph = dir.path().join("graph.json");
    std::fs::write(&graph, VIEW_GRAPH).unwrap();
    let mut opts = options(&graph);
    if let Some(schema) = source_schema {
        let path = dir.path().join("schema.json");
        std::fs::write(&path, schema.to_string()).unwrap();
        opts.source_schema = Some(path);
    }
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    if view_known {
        let key = kumosql_bq::catalog::table_key("p", "rep", "v_seg");
        let cache = json!({key: {"at": 1.0, "data": {"type": "VIEW", "schema": {"fields": [{"name": "segment", "type": "STRING"}]}}}});
        std::fs::write(
            home.join(kumosql_bq::catalog::CACHE_FILE_NAME),
            cache.to_string(),
        )
        .unwrap();
    }
    let given = Inputs {
        data_dir: Some(home),
        ..Inputs::default()
    };
    let pipeline = kumosql_mcp::index::load_with(&opts, &[], &given, None).unwrap();
    let settings = Settings {
        root: Some(dir.path().to_path_buf()),
        profiles_dir: dir.path().join("profiles"),
        ..Settings::default()
    };
    let p = Project::new(pipeline, Arc::new(settings)).with_inputs(Arc::new(given));
    (dir, p)
}

#[test]
fn an_opaque_view_stop_names_the_opt_in_lookup_and_fetches_nothing() {
    let (_dir, p) = view_project(None, true);
    let body = ask(
        &p,
        "trace_column",
        json!({"table": "out", "column": "segment"}),
    );
    assert_eq!(body["complete"], false, "{body}");
    assert_eq!(
        body["hops"].as_array().unwrap().last().unwrap(),
        &json!({
            "column": "p.rep.v_seg.segment", "status": "unknown",
            "reason": "opaque_view: a view whose definition is not loaded, so the tables and columns it reads are not seen",
        }),
        "{body}"
    );
    assert!(body["answer"].as_str().unwrap().contains("opaque_view"));
    assert_eq!(body["counts"]["opaque_views"], 1);
    assert!(text(&body["next"]).contains("--fetch-views-billed"));
    assert!(text(&body["next"]).contains("KUMOSQL_SCHEMA_FETCH=1"));
}

#[test]
fn asking_about_a_column_of_an_opaque_view_says_what_is_not_seen() {
    let (_dir, p) = view_project(
        Some(json!({"p.rep.v_seg": {"customer_id": "INT64", "segment": "STRING"}})),
        true,
    );
    let body = ask(
        &p,
        "trace_column",
        json!({"table": "v_seg", "column": "segment"}),
    );
    assert_eq!(body["computed_by"], "view column (definition not loaded)");
    assert!(body["answer"]
        .as_str()
        .unwrap()
        .contains("view whose definition is not loaded"));
    assert!(body["answer"]
        .as_str()
        .unwrap()
        .contains("1 model computes"));
    assert_eq!(
        body["unknown"],
        json!([{"what": "what v_seg reads", "reason": "opaque_view: a view whose definition is not loaded, so the tables and columns it reads are not seen"}])
    );
    assert!(body["next"][0]
        .as_str()
        .unwrap()
        .contains("KUMOSQL_SCHEMA_FETCH=1"));
}

#[test]
fn a_plain_source_column_is_still_a_source() {
    let (_dir, p) = view_project(Some(json!({"p.rep.v_seg": {"segment": "STRING"}})), false);
    let body = ask(
        &p,
        "trace_column",
        json!({"table": "v_seg", "column": "segment"}),
    );
    assert_eq!(body["computed_by"], "source column");
    assert!(body.get("unknown").is_none(), "{body}");
    let body = ask(
        &p,
        "trace_column",
        json!({"table": "out", "column": "segment"}),
    );
    assert_eq!(body["complete"], true, "{body}");
    assert_eq!(body["sources"], json!(["p.rep.v_seg.segment"]));
    assert!(body["counts"].get("opaque_views").is_none());
}

fn chain(models: usize) -> Vec<(String, String)> {
    let mut files = vec![(
        "m00.sqlx".to_string(),
        "config { type: \"table\" }\nSELECT 1 AS x, 2 AS y\n".to_string(),
    )];
    for n in 1..models {
        files.push((
            format!("m{n:02}.sqlx"),
            format!(
                "config {{ type: \"table\" }}\nSELECT CASE WHEN x > {n} THEN x * {n} + y ELSE x - {n} END AS x, y FROM ${{ref(\"m{:02}\")}}\n",
                n - 1
            ),
        ));
    }
    files
}

#[test]
fn a_long_chain_is_cut_from_its_farthest_hops_and_says_how_to_see_them() {
    let files = chain(30);
    let borrowed: Vec<(&str, &str)> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let (project, outside) = dataform(&borrowed);
    let p = load(project.path(), outside.path(), inputs(outside.path()));
    let body = ask(&p, "trace_column", json!({"table": "m29", "column": "x"}));
    let total = body["counts"]["hops"].as_u64().unwrap() as usize;
    let shown = body["hops"].as_array().unwrap().len();
    assert!(total >= 30 && shown > 0 && shown < total, "{body}");
    assert_eq!(body["hops_shown"], format!("1-{shown} of {total}"));
    assert_eq!(body["hops"][0]["column"], "p.ds.m29.x");
    assert!(body["more"].as_str().unwrap().contains("max_bytes="));
    let (wide, _, _) = call(
        &p,
        "trace_column",
        json!({"table": "m29", "column": "x", "max_bytes": 20000}),
    );
    assert!(wide["hops"].as_array().unwrap().len() > shown);
    assert!(wide["hops"]
        .as_array()
        .unwrap()
        .iter()
        .all(|h| h["expression"].as_str().unwrap_or("").chars().count() <= 120));
}

// ------------------------------------------------------------------ inline joins

#[test]
fn join_profile_inline_matches_files_and_needs_no_project() {
    let left = json!([{"id": 1}, {"id": 1}, {"id": 2}]);
    let right = json!([{"id": 1}, {"id": 3}]);
    let server = Server::new(Session::new(Settings::default(), Options::default()));
    let reply = server
        .dispatch(
            "tools/call",
            &json!({
                "name": "join_profile",
                "arguments": {"keys": "id", "left_rows": left, "right_rows": right}
            }),
        )
        .unwrap();
    assert_eq!(reply["isError"], false, "{reply}");
    let inline: Value =
        serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(inline["source"], "inline");
    assert_eq!(inline["mode"], "profiled");
    assert_eq!(inline["cardinality"], "N:1");
    assert_eq!(inline["join_rows"], 2);
    assert_eq!(inline["left"]["duplicate_rows"], 1);
    assert_eq!(inline["left"]["unmatched_rows"], 1);
    assert_eq!(inline["right"]["unmatched_rows"], 1);
    assert_ne!(inline["left"]["table"], inline["right"]["table"]);
    assert!(inline.get("saved").is_none() && inline.get("scan").is_none());
    assert_eq!(server.session.counters().builds, 0);

    let f = common::fixture();
    write(f.root(), "first.json", &text(&left));
    write(f.root(), "second.json", &text(&right));
    let p = common::project(&f, false);
    let files = ask(
        &p,
        "join_profile",
        json!({
            "left": "first", "right": "second", "keys": "id",
            "left_file": "first.json", "right_file": "second.json"
        }),
    );
    for side in ["left", "right"] {
        for field in [
            "rows",
            "duplicate_rows",
            "unmatched_rows",
            "match_rate",
            "null_key_rate",
        ] {
            assert_eq!(inline[side][field], files[side][field], "{side}.{field}");
        }
    }
    assert_eq!(inline["join_rows"], files["join_rows"]);
    assert_eq!(inline["cardinality"], files["cardinality"]);
}

#[test]
fn join_profile_inline_counts_null_keys_and_clips_split_values() {
    let outside = TempDir::new().unwrap();
    let (f, p) = fixture_project(inputs(outside.path()));
    let before = snapshot_tree(f.root());
    let profile = ask(
        &p,
        "join_profile",
        json!({
            "left_rows": [{"id": 1}, {"id": null}],
            "right_rows": [
                {"key_id": 1, "label": "matched"},
                {"key_id": null, "label": "synthetic long split value hidden-tail"},
                {"key_id": 2, "label": "synthetic long split value hidden-tail"},
                {"key_id": 3, "label": "other"}
            ],
            "keys": "id=key_id", "split_by": "right.label", "top": 1
        }),
    );
    assert_eq!(profile["join_rows"], 1);
    assert_eq!(profile["left"]["null_key_rate"], 0.5);
    assert_eq!(profile["right"]["null_key_rate"], 0.25);
    assert_eq!(profile["unmatched_rows"], 3);
    assert_eq!(profile["unmatched_by"].as_array().unwrap().len(), 1);
    let line = profile["unmatched_by"][0].as_str().unwrap();
    assert!(
        line.starts_with("\"synthetic") && line.contains("2 of 2 unmatched"),
        "{line}"
    );
    assert!(!text(&profile).contains("hidden-tail"));
    assert_eq!(snapshot_tree(f.root()), before);
    assert!(snapshot_tree(outside.path()).is_empty());
}

#[test]
fn join_profile_inline_rejects_mixed_modes_invalid_keys_and_excess_input() {
    let outside = TempDir::new().unwrap();
    let (_f, p) = fixture_project(inputs(outside.path()));
    let base = json!({"keys":"id", "left_rows":[{"id":1}], "right_rows":[{"id":1}]});
    let refused = |args: Value| {
        let (body, failed, used) = call(&p, "join_profile", args);
        assert!(failed && used <= 1000, "{body}");
        assert!(!text(&body).contains("sensitive"));
        assert!(body.get("where").is_none());
        body
    };
    for name in ["left_rows", "right_rows"] {
        let mut args = base.clone();
        args.as_object_mut().unwrap().remove(name);
        refused(args);
    }
    for (name, value) in [
        ("left", json!("sensitive")),
        ("right", json!("sensitive")),
        ("left_file", json!("sensitive")),
        ("right_file", json!("sensitive")),
        ("duckdb", json!("sensitive")),
        ("project", json!("sensitive")),
        ("run", json!(true)),
        ("run", json!(false)),
        ("keys", json!("id; sensitive")),
        ("keys", json!("missing")),
        ("split_by", json!("right.missing")),
        ("top", json!(0)),
        ("left_rows", json!(null)),
        ("right_rows", json!([])),
        ("left_rows", json!(["sensitive"])),
        ("right_rows", json!([{"id": ["sensitive"]}])),
    ] {
        let mut args = base.clone();
        args[name] = value;
        refused(args);
    }
    let large = json!([{"id":1, "extra": "x".repeat(2_500_000)}]);
    let bytes = refused(json!({"keys":"id", "left_rows":large, "right_rows":large}));
    assert!(bytes["error"].as_str().unwrap().contains("bytes"));
    let rows = vec![json!({"id":1}); 5001];
    let many = refused(json!({"keys":"id", "left_rows":rows, "right_rows":rows}));
    assert!(many["error"].as_str().unwrap().contains("rows combined"));
    assert!(snapshot_tree(outside.path()).is_empty());
}

// ------------------------------------------------------------------ crosswalk, rules, reconcile

fn reconcile_inputs(outside: &Path) -> Inputs {
    let home = outside.join("home");
    std::fs::create_dir_all(&home).unwrap();
    kumosql_analysis::equivalences::add(
        &home,
        &json!({"left": "legacy.orders", "right": "core.stg_orders", "columns": [["id", "order_id"], ["amount", "amount"]]}),
    )
    .unwrap();
    kumosql_analysis::equivalences::add(
        &home,
        &json!({"left": "legacy.orders", "right": "core.stg_orders", "columns": [["status", "status"]], "status": "differs", "explanation": "status_case", "verified_at": "2026-11-01"}),
    )
    .unwrap();
    kumosql_analysis::equivalences::add(
        &home,
        &json!({"left": "legacy.orders", "right": "core.stg_orders", "columns": [["legacy_flag", null]], "status": "missing"}),
    )
    .unwrap();
    let rules = outside.join("rules.yml");
    std::fs::write(
        &rules,
        "- name: status_case\n  predicate: UPPER(l.status) = UPPER(r.status) AND l.status <> r.status\n  verified_at: 2026-11-01\n  verified_count: 12\n  columns: [status]\n- name: rounding\n  predicate: ABS(l.amount - r.amount) < 0.01\n  verified_at: 2026-10-15\n",
    )
    .unwrap();
    let results = outside.join("results");
    std::fs::create_dir_all(&results).unwrap();
    std::fs::write(
        results.join("orders.json"),
        json!({
            "left": "legacy.orders", "right": "core.stg_orders", "keys": ["order_id"], "dialect": "bigquery",
            "left_rows": 1000, "right_rows": 998, "keys_both": 995, "keys_only_left": 5, "keys_only_right": 3,
            "matched_rows": 980, "mismatched_rows": 15, "explained_rows": 12, "unexplained_rows": 3,
            "unexplained_by_kind": {"value_mismatch": 3}, "compared_columns": ["amount", "status"],
            "column_mismatches": {"status": 12, "amount": 3}, "unexplained_column_mismatches": {"amount": 3},
            "rules": [{"name": "status_case", "matched_rows": 12, "verified_at": "2026-11-01"}, {"name": "rounding", "matched_rows": 0}],
            "column_explanations": {"status": "status_case"},
            "samples_included": true, "samples": {"amount": [{"order_id": 17}, {"order_id": 23}]},
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        results.join("check.json"),
        json!({
            "left": "legacy.orders", "right": "core.stg_orders", "growth_factor": 1.5,
            "summary": {"rules": 2, "flagged": 1, "no_longer_explains": 1},
            "rules": [
                {"name": "status_case", "status": "ok", "current_count": 12, "standalone_count": 12, "verified_count": 12, "verified_at": "2026-11-01"},
                {"name": "rounding", "status": "flagged", "flags": ["no_longer_explains"], "current_count": 0, "standalone_count": 0},
            ],
            "mismatched_rows": 15, "explained_rows": 12, "unexplained_rows": 3,
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(results.join("notes.json"), "{\"not\": \"a result\"}").unwrap();
    Inputs {
        data_dir: Some(home),
        rules: vec![rules],
        reconcile_results: vec![results],
        ..Inputs::default()
    }
}

fn fixture_project(given: Inputs) -> (common::Fixture, Project) {
    let f = common::fixture();
    let pipeline = kumosql_mcp::index::load_with(&common::options(&f), &[], &given, None).unwrap();
    let p =
        Project::new(pipeline, Arc::new(common::settings(&f, true))).with_inputs(Arc::new(given));
    (f, p)
}

#[test]
fn crosswalk_lookup_lists_saved_entries_by_status_and_names_their_rules() {
    let outside = TempDir::new().unwrap();
    let (_f, p) = fixture_project(reconcile_inputs(outside.path()));
    let body = ask(&p, "crosswalk_lookup", json!({"table": "stg_orders"}));
    assert_eq!(body["project_table"], "acme.core.stg_orders", "{body}");
    assert_eq!(body["counts"]["entries"], 3);
    assert_eq!(body["counts"]["equal"], 1);
    assert_eq!(body["counts"]["differs"], 1);
    assert_eq!(body["counts"]["missing"], 1);
    assert!(body["answer"]
        .as_str()
        .unwrap()
        .contains("Only equal entries enter a proof"));
    let entries = body["entries"].as_array().unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e["columns"] == json!(["id = order_id", "amount = amount"])),
        "{body}"
    );
    assert!(entries.iter().any(|e| e["status"] == "differs"
        && e["explanation"] == "status_case"
        && e["columns"] == json!(["status vs status"])));
    assert!(entries
        .iter()
        .any(|e| e["status"] == "missing" && e["columns"] == json!(["legacy_flag = (none)"])));
    assert!(
        text(&body["next"]).contains("rules_list name=status_case"),
        "{body}"
    );
    // a column of the project table the entry pairs that the table does not have
    let columns = ask(
        &p,
        "crosswalk_lookup",
        json!({"table": "stg_orders", "column": "status"}),
    );
    assert_eq!(columns["counts"]["entries"], 1, "{columns}");
    let none = ask(&p, "crosswalk_lookup", json!({"table": "nothing_like_it"}));
    assert_eq!(none["counts"]["entries"], 0);
    assert!(none["answer"]
        .as_str()
        .unwrap()
        .starts_with("No saved crosswalk entry naming nothing_like_it"));
    let (bad, failed, _) = call(&p, "crosswalk_lookup", json!({"status": "maybe"}));
    assert!(failed, "{bad}");
}

#[test]
fn rules_list_lists_rules_in_order_and_shows_one_in_full() {
    let outside = TempDir::new().unwrap();
    let (_f, p) = fixture_project(reconcile_inputs(outside.path()));
    let body = ask(&p, "rules_list", json!({}));
    assert_eq!(body["verdict"], "rules_listed", "{body}");
    assert_eq!(body["counts"]["rules"], 2);
    assert_eq!(body["counts"]["without_verified_count"], 1);
    assert_eq!(body["rules"][0]["name"], "status_case");
    assert_eq!(body["rules"][0]["crosswalk_entries"], 1);
    assert!(body["answer"]
        .as_str()
        .unwrap()
        .contains("Verified 2026-10-15 to 2026-11-01."));
    let about = ask(&p, "rules_list", json!({"column": "amount"}));
    assert_eq!(about["counts"]["rules"], 1, "{about}");
    assert_eq!(about["rules"][0]["name"], "rounding");
    let one = ask(&p, "rules_list", json!({"name": "STATUS_CASE"}));
    assert_eq!(one["verdict"], "rule_found", "{one}");
    assert_eq!(one["position"], 1);
    assert_eq!(one["verified_count"], 12);
    assert_eq!(one["reads"], json!(["l.status", "r.status"]));
    assert_eq!(
        one["explains_crosswalk_entries"].as_array().unwrap().len(),
        1
    );
    // nothing given: says how a person makes one
    let empty = Project::new(p.pipeline.clone(), p.settings.clone());
    let none = ask(&empty, "rules_list", json!({}));
    assert_eq!(none["verdict"], "no_rules_file");
}

#[test]
fn reconcile_summary_inline_matches_saved_results_without_file_metadata() {
    let outside = TempDir::new().unwrap();
    let given = reconcile_inputs(outside.path());
    let results = outside.path().join("results");
    let minimal = json!({"matched_rows": 2, "unexplained_rows": 0, "keys_both": 2});
    std::fs::write(results.join("minimal.json"), minimal.to_string()).unwrap();
    let (_f, p) = fixture_project(given);
    let before = snapshot_tree(outside.path());
    for file in ["minimal.json", "check.json", "orders.json"] {
        let data: Value =
            serde_json::from_slice(&std::fs::read(results.join(file)).unwrap()).unwrap();
        let saved = ask(&p, "reconcile_summary", json!({"file": file}));
        let inline = ask(&p, "reconcile_summary", json!({"result": data}));
        assert_eq!(inline["source"], "inline");
        assert!(inline.get("file").is_none() && inline.get("saved").is_none());
        assert!(!text(&inline["unknown"]).contains("was saved"));
        assert!(saved["file"].is_string() && saved["saved"].is_string());
        for key in [
            "kind",
            "answer",
            "counts",
            "verdict",
            "rules",
            "columns_differing",
            "sample_keys",
        ] {
            assert_eq!(inline[key], saved[key], "{file}: {key}");
        }
    }
    assert_eq!(snapshot_tree(outside.path()), before);
}

#[test]
fn reconcile_summary_inline_needs_no_project_and_keeps_samples_opt_in() {
    let server = Server::new(Session::new(Settings::default(), Options::default()));
    let definitions = server.dispatch("tools/list", &json!({})).unwrap();
    let tool = definitions["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "reconcile_summary")
        .unwrap();
    assert_eq!(
        tool["inputSchema"]["properties"]["result"]["type"],
        "object"
    );
    let mut result = json!({
        "matched_rows": 2, "unexplained_rows": 1, "keys_both": 3, "mismatched_rows": 1,
        "samples_included": true, "samples": {"amount": [{"id": "synthetic-key-1234567890-hidden-tail"}]},
        "column_mismatches": {"amount": 1, "status": 1},
    });
    let summarize = |args: Value| {
        let reply = server
            .dispatch(
                "tools/call",
                &json!({"name": "reconcile_summary", "arguments": args}),
            )
            .unwrap();
        assert_eq!(reply["isError"], false, "{reply}");
        let body = reply["content"][0]["text"].as_str().unwrap();
        serde_json::from_str::<Value>(body).unwrap()
    };
    let hidden = summarize(json!({"result": result}));
    assert_eq!(hidden["sample_keys"]["amount"], 1);
    assert!(!text(&hidden).contains("synthetic-key"));
    let shown = summarize(json!({"result": result, "show_samples": true, "offset": 1}));
    assert_eq!(
        shown["samples"][0],
        r#"amount: {"id":"synthetic-key-1234567..."}"#
    );
    assert!(shown["columns_differing"][0]
        .as_str()
        .unwrap()
        .starts_with("status:"));
    result["notes"] = json!(vec!["long note ".repeat(40); 20]);
    let small = summarize(json!({"result": result, "max_bytes": 1000}));
    assert!(common::size(&small) <= 1000);
    assert!(small["more"].is_string());
    assert_eq!(server.session.counters().builds, 0);
    assert!(server.session.project().is_none());
}

#[test]
fn reconcile_summary_rejects_invalid_inline_inputs_without_echoing_them() {
    let outside = TempDir::new().unwrap();
    let (_f, p) = fixture_project(inputs(outside.path()));
    assert_eq!(
        ask(&p, "reconcile_summary", json!({}))["verdict"],
        "no_saved_result"
    );
    let result = json!({"matched_rows": 2, "unexplained_rows": 0, "keys_both": 2});
    for (args, reason) in [
        (json!({"result": null}), "object"),
        (json!({"result": "sensitive"}), "object"),
        (json!({"result": ["sensitive"]}), "object"),
        (json!({"result": {"sql": "sensitive"}}), "reconciliation"),
        (
            json!({"result": result, "file": "sensitive"}),
            "cannot be combined",
        ),
        (
            json!({"result": result, "table": "sensitive"}),
            "cannot be combined",
        ),
    ] {
        let (body, failed, used) = call(&p, "reconcile_summary", args);
        assert!(failed && used <= 1000);
        assert!(body["error"].as_str().unwrap().contains(reason), "{body}");
        assert!(!text(&body).contains("sensitive"));
    }
    assert!(!outside.path().join("home").exists());
}

#[test]
fn reconcile_summary_bounds_compact_json_bytes_before_rendering() {
    use kumosql_mcp::tools::reconcile::MAX_RESULT_BYTES;
    let outside = TempDir::new().unwrap();
    let (_f, p) = fixture_project(inputs(outside.path()));
    let mut data =
        json!({"matched_rows": 2, "unexplained_rows": 0, "keys_both": 2, "extra": "sensitive\né"});
    let padding = MAX_RESULT_BYTES as usize - common::size(&data);
    data["extra"] = json!(format!("sensitive\né{}", "x".repeat(padding)));
    assert_eq!(common::size(&data), MAX_RESULT_BYTES as usize);
    let (body, failed, _) = call(&p, "reconcile_summary", json!({"result": data}));
    assert!(!failed && body["counts"]["matched_rows"] == 2);
    data["extra"] = json!(format!("{}x", data["extra"].as_str().unwrap()));
    let (body, failed, used) = call(&p, "reconcile_summary", json!({"result": data}));
    assert!(failed && used <= 1000);
    assert!(body["error"].as_str().unwrap().contains("bytes"));
    assert!(!text(&body).contains("sensitive"));
}

#[test]
fn reconcile_summary_sums_up_a_saved_result_and_never_runs_a_query() {
    let outside = TempDir::new().unwrap();
    let (_f, p) = fixture_project(reconcile_inputs(outside.path()));
    let all = ask(&p, "reconcile_summary", json!({}));
    assert_eq!(all["verdict"], "results_listed", "{all}");
    assert_eq!(all["counts"]["results"], 2);
    assert_eq!(all["counts"]["to_look_at"], 2);
    assert_eq!(all["counts"]["unreadable"], 1);
    assert!(text(&all["unknown"]).contains("notes.json"));
    let one = ask(&p, "reconcile_summary", json!({"file": "orders.json"}));
    assert_eq!(one["kind"], "reconcile", "{one}");
    assert_eq!(one["verdict"], "unexplained_rows");
    assert_eq!(one["counts"]["matched_rows"], 980);
    assert_eq!(one["counts"]["unexplained_rows"], 3);
    assert_eq!(one["unexplained_by_kind"], json!({"value_mismatch": 3}));
    assert_eq!(
        one["columns_differing"][0],
        "amount: 3 differ, 3 unexplained"
    );
    assert_eq!(one["sample_keys"], json!({"amount": 2}));
    assert!(one.get("samples").is_none());
    assert!(one["answer"].as_str().unwrap().starts_with(
        "orders vs stg_orders on order_id: 995 joined rows, 980 matched, 12 explained by rules, 3 unexplained"
    ));
    assert!(text(&one["next"]).contains("plan_reconcile"));
    let samples = ask(
        &p,
        "reconcile_summary",
        json!({"file": "orders.json", "show_samples": true}),
    );
    assert_eq!(
        samples["samples"][0], "amount: {\"order_id\":17}",
        "{samples}"
    );
    let check = ask(&p, "reconcile_summary", json!({"file": "check.json"}));
    assert_eq!(check["verdict"], "rules_flagged", "{check}");
    assert!(check["rules"][0]
        .as_str()
        .unwrap()
        .starts_with("rounding: flagged (no_longer_explains)"));
    assert!(text(&check["next"]).contains("rules_list name=rounding"));
    // a file outside the project folder is refused
    let (refused, failed, _) = call(&p, "reconcile_summary", json!({"file": "../../etc/passwd"}));
    assert!(failed, "{refused}");
}

#[test]
fn start_problems_name_the_flag() {
    let outside = TempDir::new().unwrap();
    let missing = outside.path().join("nope.yml");
    let problem = kumosql_mcp::tools::reconcile::start_problem(&[missing], &[]).unwrap();
    assert!(
        problem.starts_with("--rules: ") && problem.ends_with("does not exist"),
        "{problem}"
    );
    let bad = outside.path().join("bad.json");
    std::fs::write(&bad, "[]").unwrap();
    let problem = kumosql_mcp::tools::reconcile::start_problem(&[], &[bad]).unwrap();
    assert!(
        problem.starts_with("--reconcile-results: bad.json: it is not a result"),
        "{problem}"
    );
    assert!(kumosql_mcp::tools::reconcile::start_problem(&[], &[]).is_none());
}

// ------------------------------------------------------------------ the asset index

#[test]
fn the_asset_questions_answer_from_the_loaded_project() {
    let outside = TempDir::new().unwrap();
    let (f, p) = fixture_project(inputs(outside.path()));
    let before = snapshot_tree(f.root());
    let writers = ask(&p, "writers", json!({"table": "stg_orders"}));
    assert!(text(&writers).contains("stg_orders"), "{writers}");
    let readers = ask(&p, "readers", json!({"table": "stg_orders"}));
    assert!(text(&readers).contains("customer_totals"), "{readers}");
    assert!(
        text(&readers["unknown"]).contains("job history"),
        "{readers}"
    );
    let defined = ask(&p, "where_defined", json!({"column": "region"}));
    assert!(text(&defined).contains("stg_customers"), "{defined}");
    let named = ask(&p, "references", json!({"name": "stg_orders"}));
    assert!(text(&named).contains("customer_totals.sqlx"), "{named}");
    let fresh = ask(&p, "freshness", json!({"table": "stg_orders"}));
    assert!(fresh["unknown"].is_array(), "{fresh}");
    let owner = ask(&p, "owner", json!({"table": "stg_orders"}));
    assert!(owner["answer"].is_string(), "{owner}");
    let (missing, failed, _) = call(&p, "writers", json!({"table": "no_such_table"}));
    assert!(failed, "{missing}");
    let (stricter, failed, _) = call(
        &p,
        "writers",
        json!({"table": "stg_orders", "principals": "loose"}),
    );
    assert!(
        failed && text(&stricter).contains("principals"),
        "{stricter}"
    );
    assert_eq!(
        snapshot_tree(f.root()),
        before,
        "nothing is written into the project"
    );
}

#[test]
fn an_asset_index_file_answers_with_no_project_loaded() {
    let f = common::fixture();
    let outside = TempDir::new().unwrap();
    let file = outside.path().join("assets.json");
    {
        let mut index = kumosql_assets::asset_index::AssetIndex::open(&file, None).unwrap();
        kumosql_assets::asset_index::ingest::ingest_dataform(
            &mut index,
            f.root(),
            None,
            false,
            &[],
        )
        .unwrap();
        kumosql_assets::asset_index::ingest::rescan_references(&mut index).unwrap();
        index.commit().unwrap();
    }
    let saved = std::fs::read(&file).unwrap();
    let settings = Settings {
        profiles_dir: outside.path().join("profiles"),
        ..Settings::default()
    };
    let given = Inputs {
        asset_index: Some(file.clone()),
        data_dir: Some(outside.path().join("home")),
        ..Inputs::default()
    };
    let session = Session::with_inputs(settings, Options::default(), given);
    let server = Server::new(session);
    let reply = server
        .handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "writers", "arguments": {"table": "stg_orders"}}}))
        .unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let answer: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(text(&answer).contains("stg_orders"), "{answer}");
    // a question that needs the project still says it is not loaded
    let reply = server
        .handle(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "describe_table", "arguments": {"table": "stg_orders"}}}))
        .unwrap();
    assert_eq!(reply["result"]["isError"], true);
    assert_eq!(
        std::fs::read(&file).unwrap(),
        saved,
        "the index file is only read"
    );
}

#[test]
fn readers_under_hide_count_each_distinct_reader_per_project() {
    // KumoSQL #971: under `principals: hide` five readers stay five, counted but never shown.
    let outside = TempDir::new().unwrap();
    let jobs = outside.path().join("jobs.jsonl");
    let rows: Vec<String> = (1..=5)
        .map(|i| {
            json!({"job_id": format!("r{i}"), "creation_time": format!("2026-11-2{i}T10:00:00Z"),
                   "project_id": "acme-bi", "user_email": format!("reader{i}@acme.example"),
                   "statement_type": "SELECT", "total_bytes_billed": 10, "query": "",
                   "referenced_tables": [{"project_id": "acme-core", "dataset_id": "sales", "table_id": "orders"}]})
            .to_string()
        })
        .collect();
    std::fs::write(&jobs, rows.join("\n") + "\n").unwrap();
    let file = outside.path().join("assets.json");
    {
        let mut index = kumosql_assets::asset_index::AssetIndex::open(&file, None).unwrap();
        kumosql_assets::asset_index::ingest::ingest_jobs(
            &mut index,
            Some(&jobs),
            "",
            &["acme-core".into(), "acme-bi".into()],
            &Default::default(),
        )
        .unwrap();
        index.commit().unwrap();
    }
    let settings = Settings {
        profiles_dir: outside.path().join("profiles"),
        ..Settings::default()
    };
    let given = Inputs {
        asset_index: Some(file),
        data_dir: Some(outside.path().join("home")),
        ..Inputs::default()
    };
    let server = Server::new(Session::with_inputs(settings, Options::default(), given));
    let reply = server
        .handle(
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "readers",
                        "arguments": {"table": "acme-core.sales.orders", "principals": "hide"}}}),
        )
        .unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let hidden: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(hidden.get("readers").is_none(), "{hidden}");
    assert_eq!(hidden["counts"]["observed_readers"], 5, "{hidden}");
    assert_eq!(
        hidden["by_project"],
        json!([{"project": "acme-bi", "readers": 5, "jobs": 5}])
    );
    assert!(!text(&hidden).contains('@'), "{hidden}");
}

// ------------------------------------------------------------------ check_malloy

#[test]
fn check_malloy_judges_keys_against_the_grain_the_project_shows() {
    let outside = TempDir::new().unwrap();
    let (_f, p) = fixture_project(inputs(outside.path()));
    let good = ask(
        &p,
        "check_malloy",
        json!({"text": "source: totals is bigquery.table('acme.core.customer_totals') extend { primary_key: customer_id }\n"}),
    );
    assert!(
        good["checked"].as_str().unwrap().starts_with("1 sources"),
        "{good}"
    );
    assert_eq!(good["counts"]["contradicted"], 0, "{good}");
    assert!(good["counts"]["confirmed"].as_u64().unwrap() >= 1, "{good}");
    // another column set than the grain: unconfirmed (not a pass), with the call that measures it
    let other = ask(
        &p,
        "check_malloy",
        json!({"text": "source: totals is bigquery.table('acme.core.customer_totals') extend { primary_key: n }\n"}),
    );
    assert_eq!(other["counts"]["unconfirmed"], 1, "{other}");
    assert!(other["answer"]
        .as_str()
        .unwrap()
        .contains("Unconfirmed is not a pass"));
    assert!(other["next"][0]
        .as_str()
        .unwrap()
        .starts_with("profile_table table=core.customer_totals columns=n"));
    // a key column the table does not have: contradicted
    let bad = ask(
        &p,
        "check_malloy",
        json!({"text": "source: totals is bigquery.table('acme.core.customer_totals') extend { primary_key: no_such_column }\n"}),
    );
    assert!(
        bad["counts"]["contradicted"].as_u64().unwrap() >= 1,
        "{bad}"
    );
    assert!(bad["answer"].as_str().unwrap().contains("contradicted"));
    let structural = ask(
        &p,
        "check_malloy",
        json!({"text": "source: a is bigquery.table('acme.core.stg_orders')\nsource: b is bigquery.table('acme.core.stg_customers') extend { join_one: a with customer_id }\n", "status": "contradicted"}),
    );
    assert!(
        text(&structural["findings"]).contains("join_without_key"),
        "{structural}"
    );
    let (none, failed, _) = call(&p, "check_malloy", json!({}));
    assert!(failed && text(&none).contains("--malloy"), "{none}");
    let (outside_path, failed, _) = call(&p, "check_malloy", json!({"path": "../../nowhere"}));
    assert!(failed, "{outside_path}");
}

// ------------------------------------------------------------------ definition conflicts

const REVENUE: &[(&str, &str)] = &[
    ("events.sqlx", "config { type: \"declaration\", database: \"p\", schema: \"raw\", name: \"events\", columns: { user_id: \"user\", amount: \"amount\", status: \"status\" } }"),
    ("paid.sqlx", "config { type: \"table\" }\nSELECT user_id, SUM(amount) AS revenue FROM ${ref(\"events\")} WHERE status = 'paid' GROUP BY user_id\n"),
    ("gross.sqlx", "config { type: \"table\" }\nSELECT user_id, SUM(amount) AS revenue FROM ${ref(\"events\")} GROUP BY user_id\n"),
];

fn revenue_project() -> (TempDir, TempDir, Project) {
    let (project, outside) = dataform(REVENUE);
    let schema = outside.path().join("schema.json");
    std::fs::write(
        &schema,
        json!({"p.raw.events": {"user_id": "INT64", "amount": "FLOAT64", "status": "STRING"}})
            .to_string(),
    )
    .unwrap();
    let mut opts = options(project.path());
    opts.source_schema = Some(schema);
    let given = inputs(outside.path());
    let pipeline = kumosql_mcp::index::load_with(&opts, &[], &given, None).unwrap();
    let p = Project::new(pipeline, Arc::new(settings(project.path(), outside.path())))
        .with_inputs(Arc::new(given));
    (project, outside, p)
}

#[test]
fn one_column_name_defined_differently_is_found_everywhere_it_matters() {
    let (_project, _outside, p) = revenue_project();
    let term = ask(&p, "find_existing", json!({"term": "revenue"}));
    assert_eq!(term["verdict"], "conflict", "{term}");
    assert_eq!(term["counts"]["definitions"], 2);
    assert_eq!(term["counts"]["tables"], 2);
    assert!(term["answer"]
        .as_str()
        .unwrap()
        .starts_with("revenue has 2 different definitions in 2 tables"));
    assert!(text(&term["differences"]).contains("WHERE"), "{term}");
    let checks = ask(&p, "project_checks", json!({}));
    assert!(
        checks["groups"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["check"] == "definition_conflicts" && g["count"] == 1),
        "{checks}"
    );
    let described = ask(&p, "describe_table", json!({"table": "paid"}));
    assert!(
        described["definition_conflicts"]
            .as_str()
            .unwrap()
            .contains("revenue (2 ways)"),
        "{described}"
    );
    let missing = ask(&p, "find_existing", json!({"term": "nothing_named_so"}));
    assert_eq!(missing["verdict"], "not_found");
    let (bad, failed, _) = call(&p, "find_existing", json!({"term": "not a name"}));
    assert!(failed, "{bad}");
    let (both, failed, _) = call(
        &p,
        "find_existing",
        json!({"term": "revenue", "table": "paid"}),
    );
    assert!(failed && text(&both).contains("exactly one"), "{both}");
}

// ------------------------------------------------------------------ check_query and project_checks

#[test]
fn check_query_names_the_ratio_of_sums_for_an_average_of_a_ratio() {
    let outside = TempDir::new().unwrap();
    let (_f, p) = fixture_project(inputs(outside.path()));
    let body = ask(
        &p,
        "check_query",
        json!({"sql": "SELECT AVG(avg_amount) AS overall FROM core.region_totals"}),
    );
    let finding = body["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["check"] == "ratio")
        .unwrap_or_else(|| panic!("{body}"));
    assert_eq!(finding["level"], "caution");
    assert!(
        finding["fix"].as_str().unwrap().contains("SUM("),
        "{finding}"
    );
    assert!(body["checked"]
        .as_array()
        .unwrap()
        .contains(&json!("ratio")));
    // the same grain: a note, not a finding
    let same = ask(
        &p,
        "check_query",
        json!({"sql": "SELECT region, AVG(avg_amount) AS a FROM core.region_totals GROUP BY region"}),
    );
    assert!(!text(&same["findings"]).contains("\"ratio\""), "{same}");
}

const PARTITIONED: &[(&str, &str)] = &[
    ("events.sqlx", "config { type: \"table\", bigquery: { partitionBy: \"DATE(created_at)\" } }\nSELECT 1 AS id, CURRENT_TIMESTAMP() AS created_at\n"),
    ("strict.sqlx", "config { type: \"table\", bigquery: { partitionBy: \"DATE(created_at)\", requirePartitionFilter: true } }\nSELECT 1 AS id, CURRENT_TIMESTAMP() AS created_at\n"),
    ("by_text.sqlx", "config { type: \"table\" }\nSELECT id FROM ${ref(\"events\")} WHERE CAST(DATE(created_at) AS STRING) = '2024-01-01'\n"),
    ("all_strict.sqlx", "config { type: \"table\" }\nSELECT id FROM ${ref(\"strict\")}\n"),
];

#[test]
fn a_filter_bigquery_cannot_prune_with_is_found_in_drafts_and_models() {
    let (project, outside) = dataform(PARTITIONED);
    let p = load(project.path(), outside.path(), inputs(outside.path()));
    let draft = ask(
        &p,
        "check_query",
        json!({"sql": "SELECT id FROM ds.events WHERE CAST(DATE(created_at) AS STRING) = '2024-01-01'"}),
    );
    assert!(
        draft["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["check"].as_str().unwrap().starts_with("partition")),
        "{draft}"
    );
    let strict = ask(
        &p,
        "check_query",
        json!({"sql": "SELECT id FROM ds.strict"}),
    );
    assert!(
        text(&strict["findings"]).contains("partition_filter_required"),
        "{strict}"
    );
    let pruned = ask(
        &p,
        "check_query",
        json!({"sql": "SELECT id FROM ds.events WHERE created_at >= TIMESTAMP '2024-01-01'"}),
    );
    assert!(!text(&pruned["findings"]).contains("partition"), "{pruned}");
    let checks = ask(&p, "project_checks", json!({}));
    let codes: Vec<&str> = checks["groups"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|g| g["check"].as_str())
        .collect();
    assert!(codes.contains(&"partition_not_pruned"), "{checks}");
    assert!(codes.contains(&"partition_filter_required"), "{checks}");
    let one = ask(
        &p,
        "project_checks",
        json!({"check": "partition_not_pruned"}),
    );
    assert!(text(&one["groups"]).contains("by_text"), "{one}");
}

#[test]
fn the_snapshot_says_which_column_partitions_a_table() {
    let (project, outside) = dataform(&[
        ("logs.sqlx", "config { type: \"declaration\", database: \"p\", schema: \"raw\", name: \"logs\" }"),
        ("daily.sqlx", "config { type: \"table\" }\nSELECT day FROM ${ref(\"logs\")} WHERE FORMAT_DATE('%Y', day) = '2024'\n"),
    ]);
    let snapshot = outside.path().join("columns.csv");
    std::fs::write(
        &snapshot,
        "table_catalog,table_schema,table_name,column_name,data_type,is_nullable,is_partitioning_column,require_partition_filter\np,raw,logs,day,DATE,NO,YES,true\np,raw,logs,msg,STRING,YES,NO,true\n",
    )
    .unwrap();
    let given = inputs(outside.path());
    let pipeline =
        kumosql_mcp::index::load_with(&options(project.path()), &[], &given, None).unwrap();
    let mut s = settings(project.path(), outside.path());
    s.schema_snapshot = Some(snapshot);
    let p = Project::new(pipeline, Arc::new(s)).with_inputs(Arc::new(given));
    let checks = ask(
        &p,
        "project_checks",
        json!({"check": "partition_filter_required"}),
    );
    assert_eq!(checks["counts"]["findings"], 1, "{checks}");
    let draft = ask(
        &p,
        "check_query",
        json!({"sql": "SELECT msg FROM raw.logs"}),
    );
    assert!(
        text(&draft["findings"]).contains("partition_filter_required"),
        "{draft}"
    );
}

// ------------------------------------------------------------------ compare_queries

#[test]
fn compare_queries_says_under_which_conditions_two_queries_are_equal() {
    let outside = TempDir::new().unwrap();
    let (_f, p) = fixture_project(inputs(outside.path()));
    let body = ask(
        &p,
        "compare_queries",
        json!({"left": "SELECT COUNT(amount) AS n FROM core.stg_orders", "right": "SELECT COUNT(*) AS n FROM core.stg_orders"}),
    );
    assert_ne!(body["verdict"], "equivalent", "{body}");
    assert_eq!(body["if_conditions_hold"], "equivalent", "{body}");
    let conditions = body["conditions"].as_array().unwrap();
    assert_eq!(conditions.len(), 1, "{body}");
    assert!(conditions[0]["condition"]
        .as_str()
        .unwrap()
        .ends_with("amount is NOT NULL"));
    assert_eq!(conditions[0]["status"], "not checked");
    assert!(conditions[0]["check"]
        .as_str()
        .unwrap()
        .starts_with("SELECT COUNT(*) AS violations"));
    assert!(
        body["answer"]
            .as_str()
            .unwrap()
            .starts_with("Equivalent only if"),
        "{body}"
    );
    assert!(body.get("prover_note").is_none(), "{body}");
    assert!(text(&body["next"]).contains("Run each check on the warehouse"));
    // the verifier is the first thing the bound gives up, and the answer says how to see it
    if body.get("verifier").is_none() {
        assert_eq!(body["verifier_shown"], "0 of 1", "{body}");
        assert!(body["more"].as_str().unwrap().contains("max_bytes="));
    }
    let (wide, _, _) = call(
        &p,
        "compare_queries",
        json!({"left": "SELECT COUNT(amount) AS n FROM core.stg_orders", "right": "SELECT COUNT(*) AS n FROM core.stg_orders", "max_bytes": 20000}),
    );
    assert!(
        wide["verifier"][0]["sql"]
            .as_str()
            .unwrap()
            .contains("FULL OUTER JOIN"),
        "{wide}"
    );
}

#[test]
fn compare_queries_says_where_two_queries_differ_and_how_to_compare_them_on_data() {
    let outside = TempDir::new().unwrap();
    let (_f, p) = fixture_project(inputs(outside.path()));
    let body = ask(
        &p,
        "compare_queries",
        json!({"left": "SELECT order_id FROM core.stg_orders WHERE amount > 5", "right": "SELECT order_id FROM core.stg_orders"}),
    );
    assert_eq!(body["verdict"], "not_equivalent", "{body}");
    let found = &body["differs_only_when"];
    assert!(
        found["where"].as_str().unwrap().contains("amount"),
        "{body}"
    );
    assert!(
        body["answer"].as_str().unwrap().contains("(verified)")
            || body["answer"].as_str().unwrap().contains("verified;")
    );
    assert_eq!(body["searched"]["conditions"], "none found", "{body}");
    assert_eq!(body["searched"]["difference"], "found");
    let verifier = body["verifier"][0]["sql"].as_str().unwrap();
    assert!(verifier.contains("equivalent"), "{verifier}");
    // row order respected: the follow-up searches do not run
    let ordered = ask(
        &p,
        "compare_queries",
        json!({"left": "SELECT order_id FROM core.stg_orders WHERE amount > 5", "right": "SELECT order_id FROM core.stg_orders", "respect_row_order": true}),
    );
    assert!(
        ordered.get("searched").is_none() && ordered.get("differs_only_when").is_none(),
        "{ordered}"
    );
}

#[test]
fn a_proof_given_the_project_facts_names_the_facts_it_needs() {
    let outside = TempDir::new().unwrap();
    let (_f, p) = fixture_project(inputs(outside.path()));
    let body = ask(
        &p,
        "compare_queries",
        json!({"left": "SELECT DISTINCT customer_id FROM core.customer_totals", "right": "SELECT customer_id FROM core.customer_totals"}),
    );
    assert_eq!(body["verdict"], "equivalent", "{body}");
    assert_eq!(body["proof"], "given declared project facts");
    let rests = body["rests_on"]
        .as_array()
        .unwrap_or_else(|| panic!("{body}"));
    assert_eq!(rests.len(), 1, "{body}");
    assert_eq!(
        rests[0]["fact"],
        "(customer_id) is unique in acme.core.customer_totals"
    );
    assert_eq!(rests[0]["status"], "inferred from the model's query");
    assert!(rests[0].get("check").is_none());
    assert!(body["answer"]
        .as_str()
        .unwrap()
        .starts_with("Equivalent, given 1 declared fact"));
    // a grain stated with --assume-grain is checked by the person: the answer gives the check
    let f = common::fixture();
    let given = inputs(outside.path());
    let pipeline = kumosql_mcp::index::load_with(&common::options(&f), &[], &given, None).unwrap();
    let mut s = common::settings(&f, false);
    s.assume_grain = vec![("raw.orders".into(), vec!["id".into()])];
    let p = Project::new(pipeline, Arc::new(s)).with_inputs(Arc::new(given));
    let body = ask(
        &p,
        "compare_queries",
        json!({"left": "SELECT DISTINCT id FROM acme.raw.orders", "right": "SELECT id FROM acme.raw.orders"}),
    );
    assert_eq!(body["verdict"], "equivalent", "{body}");
    let rests = body["rests_on"]
        .as_array()
        .unwrap_or_else(|| panic!("{body}"));
    assert_eq!(rests[0]["status"], "checked by the user", "{body}");
    assert_eq!(rests[0]["from"], "--assume-grain");
    assert!(rests[0]["check"]
        .as_str()
        .unwrap()
        .contains("HAVING COUNT(*) > 1"));
    assert!(text(&body["next"]).contains("Run the check query"));
}

#[test]
fn sql_in_an_answer_is_whole_or_not_shown() {
    let long = |n: usize| {
        format!(
            "SELECT COUNT(*) AS violations FROM t WHERE {}",
            (0..n)
                .map(|i| format!("c{i} IS NULL"))
                .collect::<Vec<_>>()
                .join(" OR ")
        )
    };
    // a condition that must stay (keep=1) but whose check is longer than the bound leaves room for
    let mut answer = kumosql_mcp::Answer::new("summary");
    answer.list(
        "conditions",
        kumosql_mcp::Listing::new(vec![kumosql_mcp::J::map()
            .with("condition", "t.c0 is NOT NULL")
            .with("check", long(120).as_str())])
        .keep(1),
    );
    kumosql_mcp::tools::compare::keep_sql_whole(&mut answer, 1000);
    let out = common::j(&kumosql_mcp::render(&answer, 1000));
    let item = &answer.lists["conditions"].items[0];
    assert!(item.get("check").is_none(), "{}", text(&out));
    assert!(item
        .get("check_not_shown")
        .and_then(kumosql_mcp::J::as_str)
        .unwrap()
        .contains("max_bytes="));
    assert!(
        !text(&out).contains("c60 IS NULL"),
        "the query is never shown cut short"
    );
    // a short query is left as it is
    let mut small = kumosql_mcp::Answer::new("summary");
    small.list(
        "conditions",
        kumosql_mcp::Listing::new(vec![kumosql_mcp::J::map().with("check", long(2).as_str())])
            .keep(1),
    );
    kumosql_mcp::tools::compare::keep_sql_whole(&mut small, 2000);
    assert!(small.lists["conditions"].items[0].get("check").is_some());
}

// ------------------------------------------------------------------ the server: loading, caching, failures

const DELETES: &[(&str, &str)] = &[
    ("orders.sqlx", "config { type: \"declaration\", database: \"p\", schema: \"raw\", name: \"orders\", columns: { id: \"id\", amount: \"amount\" } }"),
    ("cleanup.sqlx", "config { type: \"operations\" }\nDELETE FROM ${ref(\"orders\")} WHERE amount < 0;\nTRUNCATE TABLE ${ref(\"orders\")};\n"),
    ("fix.sqlx", "config { type: \"operations\" }\nUPDATE ${ref(\"orders\")} SET amount = 0 WHERE amount IS NULL\n"),
    ("totals.sqlx", "config { type: \"table\", dependencies: [\"cleanup\"] }\nSELECT id, SUM(amount) AS total FROM ${ref(\"orders\")} GROUP BY id\n"),
];

fn session(root: &Path, outside: &Path, no_cache: bool) -> Arc<Session> {
    let mut opts = options(root);
    opts.cache_dir = Some(outside.join("cache"));
    opts.no_cache = no_cache;
    Session::with_inputs(settings(root, outside), opts, inputs(outside))
}

fn tool_call(server: &Server, name: &str, arguments: Value) -> (Value, bool) {
    let reply = server
        .handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}}))
        .unwrap();
    let result = &reply["result"];
    (
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap(),
        result["isError"].as_bool().unwrap(),
    )
}

#[test]
fn a_project_whose_operations_delete_from_a_declared_source_is_analysed() {
    let (project, outside) = dataform(DELETES);
    let before = snapshot_tree(project.path());
    for no_cache in [true, false] {
        let s = session(project.path(), outside.path(), no_cache);
        s.start();
        assert!(s.wait_ready(Duration::from_secs(120)), "the build finishes");
        let server = Server::new(s.clone());
        let (body, failed) = tool_call(
            &server,
            "trace_column",
            json!({"table": "totals", "column": "total"}),
        );
        assert!(!failed, "{body}");
        assert_eq!(body["sources"], json!(["p.raw.orders.amount"]), "{body}");
        let (body, failed) = tool_call(&server, "describe_table", json!({"table": "orders"}));
        assert!(!failed, "{body}");
        let (body, failed) = tool_call(&server, "project_checks", json!({}));
        assert!(!failed, "{body}");
    }
    assert_eq!(snapshot_tree(project.path()), before);
}

#[test]
fn no_cache_analyses_cold_every_time_and_saves_nothing_even_after_an_edit() {
    let (project, outside) = dataform(SMALL);
    common::age_files(project.path());
    // a saved index exists, and --no-cache must neither read nor replace it
    let warm = session(project.path(), outside.path(), false);
    warm.start();
    assert!(warm.wait_ready(Duration::from_secs(120)));
    let cache = outside.path().join("cache");
    let saved: Vec<(PathBuf, Vec<u8>)> = std::fs::read_dir(&cache)
        .unwrap()
        .flatten()
        .map(|e| (e.path(), std::fs::read(e.path()).unwrap()))
        .collect();
    assert!(!saved.is_empty());
    let cold = session(project.path(), outside.path(), true);
    assert!(cold.cache_path().is_none());
    cold.start();
    assert!(cold.wait_ready(Duration::from_secs(120)));
    let counters = cold.counters();
    assert!(
        !counters.last_pipeline_replayed && !counters.last_cache_written,
        "{counters:?}"
    );
    let server = Server::new(cold.clone());
    write(
        project.path(),
        "definitions/report.sqlx",
        "config { type: \"view\" }\nSELECT id, total, 1 AS one FROM ${ref(\"totals\")} WHERE total > 10\n",
    );
    // the edit is still noticed and rebuilt, cold
    let mut answered = None;
    let mut last = Value::Null;
    for _ in 0..200 {
        let (body, failed) = tool_call(&server, "describe_table", json!({"table": "report"}));
        if !failed && text(&body).contains("one") {
            answered = Some(body);
            break;
        }
        last = body;
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(answered.is_some(), "the edit was picked up: {last}");
    let counters = cold.counters();
    assert!(
        counters.builds >= 2 && !counters.last_pipeline_replayed && !counters.last_cache_written,
        "{counters:?}"
    );
    let after: Vec<(PathBuf, Vec<u8>)> = std::fs::read_dir(&cache)
        .unwrap()
        .flatten()
        .map(|e| (e.path(), std::fs::read(e.path()).unwrap()))
        .collect();
    assert_eq!(after, saved, "the saved index is neither read nor replaced");
}

/// The saved index format was bumped with the job SQL, view types and hop logic (KumoSQL #970).
const _: () = assert!(kumosql_mcp::cache::FORMAT >= 2);

#[test]
fn a_saved_index_of_the_previous_format_is_not_read() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("index.json");
    let mut saved = kumosql_mcp::cache::SavedIndex {
        format: kumosql_mcp::cache::FORMAT,
        kumosql: kumosql_core::VERSION.into(),
        project: "p".into(),
        fingerprint: "f".into(),
        taken_at_ns: 1,
        files: Default::default(),
        pipeline: Value::Null,
        profiles: Value::Null,
        roles: Value::Null,
        expressions: Value::Null,
    };
    // the format was bumped (KumoSQL #970): a file saved before this version is not read
    kumosql_mcp::cache::write(&path, &saved).unwrap();
    assert!(kumosql_mcp::cache::read(&path).is_some());
    saved.format = 1;
    kumosql_mcp::cache::write(&path, &saved).unwrap();
    assert!(kumosql_mcp::cache::read(&path).is_none());
}

#[test]
fn job_sql_files_are_watched_and_part_of_the_index() {
    let outside = TempDir::new().unwrap();
    let root = job_fixture().join("dataform");
    let mut opts = options(&root);
    opts.no_cache = true;
    let mut given = inputs(outside.path());
    given.job_sql = vec![job_fixture().join("jobs")];
    let s = Session::with_inputs(settings(&root, outside.path()), opts, given);
    s.start();
    assert!(s.wait_ready(Duration::from_secs(120)));
    let server = Server::new(s.clone());
    let (body, failed) = tool_call(
        &server,
        "trace_column",
        json!({"table": "daily_revenue", "column": "daily_revenue"}),
    );
    assert!(!failed, "{body}");
    assert_eq!(body["counts"]["job_steps"], 3, "{body}");
}

/// The line of the `panic!` in [`boom`], read from this file so formatting cannot move it.
fn boom_line() -> usize {
    let marker = concat!("panic!(", "\"SELECT salary");
    include_str!("sync.rs")
        .lines()
        .position(|l| l.trim_start().starts_with(marker))
        .expect("the panic in boom")
        + 1
}

/// A tool that panics with a message holding SQL and a table name: none of it may reach an answer
/// or the log.
fn boom(
    _p: &Project,
    _args: &kumosql_mcp::Args,
) -> Result<kumosql_mcp::Answer, kumosql_mcp::ToolError> {
    panic!("SELECT salary FROM `acme-prod.payroll.staff`")
}

#[test]
fn an_unexpected_failure_says_where_it_was_raised_and_logs_it_to_ui_log() {
    let (project, outside) = dataform(SMALL);
    let p = load(project.path(), outside.path(), inputs(outside.path()));
    let mut tool = kumosql_mcp::tools::all().remove(0);
    tool.name = "describe_table";
    tool.run = boom;
    let line = boom_line();
    let (body, failed) = kumosql_mcp::registry::call(&tool, &p, Some(&json!({"table": "report"})));
    let body = common::j(&body);
    assert!(failed);
    assert_eq!(body["error"], "describe_table failed: panic");
    assert_eq!(
        body["where"],
        format!("kumosql-mcp/tests/integration/sync.rs:{line}"),
        "{body}"
    );
    assert_eq!(
        body["next"][0],
        "Try a narrower question; the server is still running."
    );
    assert!(body["next"][1].as_str().unwrap().contains("ui.log"));
    let logged = std::fs::read_to_string(outside.path().join("home").join("ui.log")).unwrap();
    assert!(
        logged.contains(&format!(
        "ERROR [KS-INTERNAL] mcp: describe_table failed (panic at kumosql-mcp/tests/integration/sync.rs:{line})"
    )),
        "{logged}"
    );
    for shown in [text(&body), logged] {
        assert!(
            !shown.contains("acme-prod") && !shown.contains("salary"),
            "{shown}"
        );
        assert!(!shown.contains(&outside.path().to_string_lossy().to_string()));
        assert!(!shown.contains('\\'), "no folder: {shown}");
    }
    // the server keeps answering
    let (ok, failed) = common::call(&p, "describe_table", json!({"table": "report"}));
    assert!(!failed, "{ok}");
}

#[test]
fn serve_writes_json_rpc_without_saving_a_cache_when_disabled() {
    use std::io::Write;
    let (project, outside) = dataform(SMALL);
    let home = outside.path().join("home");
    let mut options = options(project.path());
    options.no_cache = true;
    options.cache_dir = Some(home.join("mcp-cache"));
    let session = Session::with_inputs(
        settings(project.path(), outside.path()),
        options,
        inputs(outside.path()),
    );
    session.start();
    let mut input = Vec::new();
    writeln!(input, "{}", json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "trace_column", "arguments": {"table": "report", "column": "total"}}})).unwrap();
    writeln!(
        input,
        "{}",
        json!({"jsonrpc": "2.0", "id": 8, "method": "tools/list"})
    )
    .unwrap();

    let mut output = Vec::new();
    kumosql_mcp::serve(&Server::new(session), input.as_slice(), &mut output).unwrap();
    let output = String::from_utf8(output).unwrap();
    let replies: Vec<Value> = output
        .lines()
        .map(|line| serde_json::from_str(line).expect("every output line is a JSON-RPC message"))
        .collect();
    assert_eq!(
        replies.iter().map(|r| r["id"].clone()).collect::<Vec<_>>(),
        vec![json!(7), json!(8)]
    );
    let answer: Value =
        serde_json::from_str(replies[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(answer["column"], "p.ds.report.total", "{answer}");
    assert_eq!(replies[1]["result"]["tools"].as_array().unwrap().len(), 28);
    assert!(!home.join("mcp-cache").exists(), "no_cache saves nothing");
}

#[test]
fn every_new_answer_fits_the_bound() {
    let outside = TempDir::new().unwrap();
    let (_f, p) = fixture_project(reconcile_inputs(outside.path()));
    for (tool, args) in [
        ("crosswalk_lookup", json!({})),
        ("rules_list", json!({})),
        ("reconcile_summary", json!({})),
        (
            "reconcile_summary",
            json!({"file": "orders.json", "show_samples": true}),
        ),
        ("writers", json!({"table": "stg_orders"})),
        ("readers", json!({"table": "stg_orders"})),
        ("references", json!({"name": "stg_orders", "exact": true})),
        ("where_defined", json!({"column": "order_id"})),
        ("project_checks", json!({})),
        (
            "check_malloy",
            json!({"text": "source: o is bigquery.table('acme.core.stg_orders') extend { primary_key: order_id }\n"}),
        ),
        ("find_existing", json!({"term": "order_id"})),
    ] {
        let (body, _failed, used) = call(&p, tool, args.clone());
        assert!(used <= BOUND, "{tool} {args}: {used} bytes: {body}");
    }
}

#[test]
fn deployed_status_compares_the_partition_filter_requirement() {
    let (project, outside) = dataform(&[(
        "strict.sqlx",
        "config { type: \"table\", bigquery: { partitionBy: \"DATE(created_at)\", requirePartitionFilter: true } }\nSELECT 1 AS id, CURRENT_TIMESTAMP() AS created_at\n",
    )]);
    let snapshot = outside.path().join("columns.csv");
    std::fs::write(
        &snapshot,
        "table_catalog,table_schema,table_name,column_name,data_type,is_nullable,is_partitioning_column,clustering_ordinal_position,require_partition_filter\np,ds,strict,id,INT64,YES,NO,,false\np,ds,strict,created_at,TIMESTAMP,YES,YES,,false\n",
    )
    .unwrap();
    let given = inputs(outside.path());
    let pipeline =
        kumosql_mcp::index::load_with(&options(project.path()), &[], &given, None).unwrap();
    let mut s = settings(project.path(), outside.path());
    s.schema_snapshot = Some(snapshot);
    let p = Project::new(pipeline, Arc::new(s)).with_inputs(Arc::new(given));
    let body = ask(&p, "deployed_status", json!({"table": "strict"}));
    assert!(
        text(&body).contains("partition filter: required in the repository (requirePartitionFilter), not required in the warehouse"),
        "{body}"
    );
    assert!(
        body["answer"]
            .as_str()
            .unwrap()
            .contains("requirePartitionFilter differ"),
        "{body}"
    );
    // the snapshot does not require the filter, the config does: the stricter rule is applied
    let draft = ask(
        &p,
        "check_query",
        json!({"sql": "SELECT id FROM ds.strict"}),
    );
    assert!(
        text(&draft["findings"]).contains("partition_filter_required"),
        "{draft}"
    );
}

#[test]
fn a_table_outside_the_project_is_judged_by_its_saved_table_metadata() {
    let (project, outside) = dataform(SMALL);
    let home = outside.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let key = kumosql_bq::catalog::table_key("other", "logs", "events");
    let cache = json!({key: {"at": 1.0, "data": {
        "type": "TABLE", "requirePartitionFilter": true,
        "timePartitioning": {"type": "DAY", "field": "day"},
        "schema": {"fields": [{"name": "day", "type": "DATE"}, {"name": "msg", "type": "STRING"}]},
    }}});
    std::fs::write(
        home.join(kumosql_bq::catalog::CACHE_FILE_NAME),
        cache.to_string(),
    )
    .unwrap();
    let p = load(project.path(), outside.path(), inputs(outside.path()));
    let draft = ask(
        &p,
        "check_query",
        json!({"sql": "SELECT msg FROM `other.logs.events`"}),
    );
    assert!(
        text(&draft["findings"]).contains("partition_filter_required"),
        "{draft}"
    );
    let filtered = ask(
        &p,
        "check_query",
        json!({"sql": "SELECT msg FROM `other.logs.events` WHERE day = DATE '2026-11-01'"}),
    );
    assert!(
        !text(&filtered["findings"]).contains("partition_filter_required"),
        "{filtered}"
    );
}
