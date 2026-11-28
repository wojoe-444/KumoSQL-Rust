//! The `/api/*` endpoints and the embedded frontend, against isolated servers and the fixture
//! Dataform project.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{load_fixture, restart, start, start_with, wait_for_analysis, Running};
use kumosql_ui::github::GitHubTransport;
use kumosql_ui::smoke::{fixture_files, fixture_jobs, FIXTURE_NODES};
use kumosql_ui::{live, Connections};
use serde_json::{json, Value};

const STG_ORDERS: &str = "fx-project.staging.stg_orders";
const REGION_REVENUE: &str = "fx-project.marts.region_revenue";

// ------------------------------------------------------------------------ assets

#[test]
fn pages_and_assets_are_served_from_the_binary() {
    let running = start();
    let mut client = running.client();
    for (path, marker) in [
        ("/", "Original SQL"),
        ("/assets/style.css", ".workspace"),
        ("/assets/app.js", "/api/transform"),
        ("/assets/shell.js", "kumosql-sidebar"),
        ("/assets/shell.css", ".rail"),
        ("/favicon.svg", "<svg"),
        ("/assets/settings.js", "/api/settings/format"),
        ("/graph", "insights.js"),
        ("/cost?x=1", "insights.js"),
        ("/changes", "insights.js"),
        ("/assets/insights.js", "/api/graph"),
        ("/assets/insights.css", ".graph-canvas"),
        ("/assets/evidence.js", "planner_checked"),
        ("/browse", "browse.js"),
        ("/browse/", "browse.js"),
        ("/refactor", "refactor.js"),
        ("/shared-models", "shared-models.js"),
        ("/reduce", "reduce.js"),
    ] {
        let response = client.get(path).unwrap();
        assert_eq!(response.status, 200, "{path}");
        assert!(response.text().contains(marker), "{path} lacks {marker}");
    }
    for path in ["/assets/lineage-view.js", "/assets/vendor/cytoscape.min.js"] {
        let response = client.get(path).unwrap();
        assert_eq!(response.status, 200);
        assert!(response
            .header("Content-Type")
            .unwrap()
            .starts_with("text/javascript"));
        assert!(response.body.len() > 1000);
    }
    let image = client.get("/assets/background.jpg").unwrap();
    assert_eq!(image.header("Content-Type"), Some("image/jpeg"));
    assert_eq!(&image.body[..2], &[0xFF, 0xD8]);
    for path in ["/graph", "/cost", "/changes", "/assets/insights.js"] {
        let page = client.get(path).unwrap().text();
        assert!(!page.to_lowercase().contains("sample data"), "{path}");
    }
    for path in ["/graph", "/cost", "/changes"] {
        let page = client.get(path).unwrap().text();
        assert!(
            page.contains(r#"id="scope-picker""#) && page.contains("/assets/scopes.js"),
            "{path}"
        );
    }
}

// ------------------------------------------------------------------------ rules and transform

#[test]
fn rules_are_listed_and_sql_is_transformed_with_verification() {
    let running = start();
    let rules = running.get("/api/rules");
    let names: Vec<&str> = rules
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["name"].as_str())
        .collect();
    assert!(
        names.contains(&"lift_subqueries") && names.contains(&"format_sql"),
        "{names:?}"
    );
    assert!(rules[0]["summary"].is_string());

    let result = running.post(
        "/api/transform",
        json!({"sql": "SELECT id FROM (SELECT id FROM t WHERE 1 = 1) AS x", "rules": ["lift_subqueries", "remove_trivial_predicates"]}),
    );
    assert_eq!(result["success"], true, "{result}");
    assert_eq!(result["verification"]["status"], "proven");
    assert!(result["verification"]["checks"].is_array());
    let sql = result["sql"].as_str().unwrap();
    assert!(sql.contains("WITH") && !sql.contains("1 = 1"), "{sql}");
    let steps: Vec<&str> = result["steps"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["rule"].as_str())
        .collect();
    assert_eq!(steps, ["lift_subqueries", "remove_trivial_predicates"]);
    assert!(result["steps"]
        .as_array()
        .unwrap()
        .iter()
        .all(|s| s["verification"]["checks"].is_array()));
}

#[test]
fn transform_refuses_bad_requests_and_withholds_failed_output() {
    let running = start();
    for (body, message) in [
        (
            json!({"sql": "SELECT 1", "rules": ["not_a_rule"]}),
            "unknown",
        ),
        (
            json!({"sql": "SELECT 1", "rules": ["format_sql", "format_sql"]}),
            "duplicate",
        ),
        (
            json!({"sql": "SELECT 1", "rules": []}),
            "select at least one",
        ),
        (
            json!({"sql": 5, "rules": ["format_sql"]}),
            "sql must be a string",
        ),
        (json!({"sql": "   ", "rules": ["format_sql"]}), "paste SQL"),
    ] {
        let response = running.api("POST", "/api/transform", Some(&body));
        assert_eq!(response.status, 400, "{body}");
        assert!(
            response.json()["error"].as_str().unwrap().contains(message),
            "{}",
            response.text()
        );
    }
    let failed = running.post(
        "/api/transform",
        json!({"sql": "SELECT * FROM", "rules": ["lift_subqueries"]}),
    );
    assert_eq!(failed["success"], false);
    assert_eq!(failed["rule_success"], false);
    assert_eq!(failed["sql"], "");
    assert!(
        failed["steps"][0]["diagnostics"]
            .as_array()
            .is_some_and(|d| !d.is_empty()),
        "{failed}"
    );
}

#[test]
fn formatting_uses_request_preferences_and_reports_complexity() {
    let running = start();
    let result = running.post(
        "/api/transform",
        json!({"sql": "select a,b from t join u on t.id=u.id", "rules": ["format_sql"], "format": {"keyword_case": "lower"}}),
    );
    assert_eq!(result["success"], true, "{result}");
    assert!(
        result["sql"].as_str().unwrap().starts_with("select"),
        "{result}"
    );
    assert_eq!(
        result["complexity"]["before"]["metrics"]["joins"], 1,
        "{result}"
    );
    assert_eq!(result["complexity"]["after"]["band"], "low");
    let ctes = running.post(
        "/api/transform",
        json!({"sql": "WITH a AS (SELECT 1 AS x), b AS (SELECT x FROM a) SELECT x FROM b", "rules": ["format_sql"]}),
    );
    assert_eq!(ctes["complexity"]["before"]["metrics"]["ctes"], 2, "{ctes}");
    let sqlx = running.post(
        "/api/transform",
        json!({"sql": "config { type: \"table\" }\nselect 1 as x", "rules": ["format_sql"]}),
    );
    assert_eq!(sqlx["verification"]["status"], "unchanged");
    assert_eq!(
        sqlx["steps"][0]["diagnostics"][0]["code"],
        "unsupported_sqlx"
    );
    let bad = running.api(
        "POST",
        "/api/transform",
        Some(
            &json!({"sql": "select 1", "rules": ["format_sql"], "format": {"max_line_length": 1}}),
        ),
    );
    assert_eq!(bad.status, 400);
    let rules = running.get("/api/sqlfluff/rules");
    assert!(rules
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["code"] == "LT01"));
}

// ------------------------------------------------------------------------ settings

#[test]
fn settings_persist_across_restarts_and_invalid_ones_are_refused() {
    let running = start();
    assert_eq!(running.get("/api/settings")["ui"], json!({}));
    running.put(
        "/api/settings/ui",
        json!({"theme": "dark", "enabled": ["format_sql"]}),
    );
    let scopes = json!([{"name": "My Team", "rule": {"field": "author", "op": "in", "value": ["ana@co.com"]}, "applies_to": ["jobs"]}]);
    assert_eq!(running.put("/api/settings/scopes", scopes.clone()), scopes);
    let legacy = running.put(
        "/api/settings/scopes",
        json!([{"name": "Old", "fields": {"author": ["ana@co.com"]}}]),
    );
    assert_eq!(legacy[0]["rule"]["op"], "in");
    assert_eq!(running.put("/api/settings/scopes", scopes.clone()), scopes);
    assert_eq!(
        running.put("/api/settings/format", json!({"keyword_case": "lower"}))["keyword_case"],
        "lower"
    );

    let running = restart(running);
    let settings = running.get("/api/settings");
    assert_eq!(settings["ui"]["theme"], "dark");
    assert_eq!(settings["scopes"], scopes);
    assert_eq!(settings["format"]["keyword_case"], "lower");
    for key in ["tag_rules", "catalogs", "data_sources"] {
        assert!(settings[key].is_array(), "{key}");
    }

    for (section, payload) in [
        ("scopes", json!([{"name": "x"}])),
        (
            "scopes",
            json!([{"name": "a", "fields": {"f": ["v"]}}, {"name": "A", "fields": {"f": ["v"]}}]),
        ),
        ("format", json!({"max_line_length": 1})),
        ("ui", json!([])),
        ("scopes", json!({})),
    ] {
        let response = running.api("PUT", &format!("/api/settings/{section}"), Some(&payload));
        assert_eq!(response.status, 400, "{section} {payload}");
    }
    assert_eq!(
        running
            .api("PUT", "/api/settings/other", Some(&json!({})))
            .status,
        404
    );
}

#[test]
fn solver_limits_and_schema_lookup_settings_round_trip() {
    let running = start();
    assert_eq!(running.get("/api/prover")["enabled"], true);
    let saved = running.put("/api/prover", json!({"enabled": false, "timeout_ms": 2000}));
    assert_eq!(
        (saved["enabled"].clone(), saved["timeout_ms"].clone()),
        (json!(false), json!(2000))
    );
    assert_eq!(running.get("/api/prover")["enabled"], false);
    for bad in [json!({"enabled": "yes"}), json!({"timeout_ms": 1})] {
        assert_eq!(running.api("PUT", "/api/prover", Some(&bad)).status, 400);
    }
    let limits = running.get("/api/lineage-limits");
    assert!(limits["model_seconds"].is_number() && limits["locked"].is_array());
    assert_eq!(
        running.put("/api/lineage-limits", json!({"model_seconds": 30}))["model_seconds"],
        30.0
    );
    assert_eq!(
        running
            .api(
                "PUT",
                "/api/lineage-limits",
                Some(&json!({"model_seconds": -1}))
            )
            .status,
        400
    );
    assert!(running.get("/api/schema-fetch")["enabled"].is_boolean());
    assert_eq!(
        running
            .api("PUT", "/api/schema-fetch", Some(&json!({"enabled": "on"})))
            .status,
        400
    );
}

#[test]
fn scope_fields_operators_and_domains_are_discovered() {
    let running = start();
    running.put(
        "/api/settings/scopes",
        json!([{"name": "Mine", "rule": {"field": "submitter", "op": "eq", "value": "ana"}}]),
    );
    let payload = running.get("/api/scope-fields");
    assert!(payload["fields"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["name"] == "submitter" && f["source"] == "saved"));
    let ops: Vec<&str> = payload["operators"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|o| o["op"].as_str())
        .collect();
    for op in ["in", "regex", "is_null", "in_query"] {
        assert!(ops.contains(&op), "{op}");
    }
    assert!(payload["domains"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["key"] == "models"));
    assert!(payload["loaded"].is_null());
}

#[test]
fn equivalences_are_saved_listed_and_removed() {
    let running = start();
    let body = json!({"left": "p.d.a", "right": "p.d.b", "columns": [["x", "y"]]});
    assert_eq!(
        running.post("/api/equivalences", body)["added"]["right"],
        "p.d.b"
    );
    assert_eq!(
        running.get("/api/equivalences")["equivalences"][0]["right"],
        "p.d.b"
    );
    assert_eq!(
        running.post("/api/equivalences/remove", json!({"right": "p.d.b"})),
        json!({"removed": true})
    );
    assert_eq!(running.get("/api/equivalences")["equivalences"], json!([]));
    let bad = running.api(
        "POST",
        "/api/equivalences/remove",
        Some(&json!({"entry": {"left": "a", "right": "a", "columns": [["x", "y"]]}})),
    );
    assert_eq!(bad.status, 400);
}

/// Settings > Solver shows the differs and missing records beside the equal declarations; a
/// row's Remove takes only its own entry (KumoSQL #964).
#[test]
fn crosswalk_records_are_listed_apart_and_removed_one_entry_at_a_time() {
    let running = start();
    for entry in [
        json!({"left": "old.orders", "right": "mart.orders", "columns": [["amt", "amount"]]}),
        json!({"left": "old.orders", "right": "mart.orders", "columns": [["ts", "ts_est"]], "status": "differs",
               "explanation": "timezone_utc_vs_est", "evidence": "SELECT 1", "verified_at": "2026-11-20"}),
        json!({"left": "old.orders", "right": "mart.orders", "columns": [["note", "note_text"]], "status": "differs"}),
        json!({"left": "old.orders", "right": "mart.orders", "columns": [["legacy", null]], "status": "missing"}),
        json!({"left": "old.weekly", "right": null, "status": "missing", "explanation": "retired"}),
    ] {
        running.post("/api/equivalences", entry);
    }
    let listed = running.get("/api/equivalences");
    let equal: Vec<(&Value, &Value)> = listed["equivalences"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (&e["status"], &e["label"]))
        .collect();
    assert_eq!(
        equal,
        [(
            &json!("equal"),
            &json!("old.orders ≡ mart.orders (amt = amount)")
        )]
    );
    let records = listed["crosswalk"].as_array().unwrap().clone();
    let statuses: Vec<&str> = records
        .iter()
        .filter_map(|e| e["status"].as_str())
        .collect();
    assert_eq!(statuses, ["differs", "differs", "missing", "missing"]);
    assert_eq!(
        records[0]["label"],
        "old.orders differs from mart.orders (ts vs ts_est) [timezone_utc_vs_est]"
    );
    assert_eq!(
        (&records[0]["evidence"], &records[0]["verified_at"]),
        (&json!("SELECT 1"), &json!("2026-11-20"))
    );
    assert_eq!(records[3]["label"], "old.weekly has no counterpart");
    assert!(records[3]["right"].is_null());

    // the records live apart from what a proof reads, in the files the analysis crate (and
    // KumoSQL, the command line and the agent server) share
    let home = running.home.path();
    assert_eq!(
        kumosql_analysis::equivalences::load(home).len(),
        1,
        "a proof reads only the equal declaration"
    );
    assert_eq!(kumosql_analysis::equivalences::load_all(home).len(), 5);
    assert!(!std::fs::read_to_string(home.join("equivalences.json"))
        .unwrap()
        .contains("differs"));

    // one row's Remove: the other differs entry of the same pair stays, and so does the equal one
    assert_eq!(
        running.post("/api/equivalences/remove", json!({"entry": records[0]})),
        json!({"removed": true})
    );
    assert_eq!(
        running.post("/api/equivalences/remove", json!({"entry": records[0]})),
        json!({"removed": false}),
        "already gone"
    );
    let after = running.get("/api/equivalences");
    let columns: Vec<&Value> = after["crosswalk"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| &e["columns"])
        .collect();
    assert_eq!(
        columns,
        [
            &json!([["note", "note_text"]]),
            &json!([["legacy", null]]),
            &json!([])
        ]
    );
    assert_eq!(after["equivalences"].as_array().unwrap().len(), 1);
    assert_eq!(
        running.post(
            "/api/equivalences/remove",
            json!({"entry": after["crosswalk"][2]})
        ),
        json!({"removed": true}),
        "a table on its own"
    );

    // saved across a restart
    let running = restart(running);
    let statuses = |running: &Running| -> Vec<String> {
        running.get("/api/equivalences")["crosswalk"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["status"].as_str().map(str::to_string))
            .collect()
    };
    assert_eq!(statuses(&running), ["differs", "missing"]);

    // the older form still removes only equal declarations unless a status is named
    assert_eq!(
        running.post("/api/equivalences/remove", json!({"right": "mart.orders"})),
        json!({"removed": true})
    );
    assert_eq!(statuses(&running), ["differs", "missing"]);
    assert_eq!(
        running.post(
            "/api/equivalences/remove",
            json!({"right": "mart.orders", "left": "old.orders", "status": "missing"})
        ),
        json!({"removed": true})
    );
    assert_eq!(statuses(&running), ["differs"]);
    // a null status removes every status of that table
    assert_eq!(
        running.post(
            "/api/equivalences/remove",
            json!({"right": "mart.orders", "status": null})
        ),
        json!({"removed": true})
    );
    assert_eq!(
        running.get("/api/equivalences"),
        json!({"equivalences": [], "crosswalk": []})
    );

    // what is not an entry, a table or a status is refused, saying why
    for (path, body, why) in [
        (
            "/api/equivalences/remove",
            json!({"entry": {"left": "a", "right": "a", "columns": [["x", "y"]]}}),
            "equivalent to itself",
        ),
        (
            "/api/equivalences/remove",
            json!({"right": "mart.orders", "status": "maybe"}),
            "status must be one of",
        ),
        (
            "/api/equivalences/remove",
            json!({"right": 3}),
            "right must be a table name",
        ),
        (
            "/api/equivalences",
            json!({"left": "a", "right": "b", "columns": [["x", "y"]], "explanation": "tz"}),
            "needs status differs or missing",
        ),
        (
            "/api/equivalences",
            json!({"left": "a", "right": "b", "columns": [["x", "y"]], "status": "differs", "verified_at": "2026-02-30"}),
            "not a calendar date",
        ),
        (
            "/api/equivalences",
            json!({"left": "a", "right": null, "columns": [["x", null]], "status": "missing"}),
            "takes no columns",
        ),
    ] {
        let response = running.api("POST", path, Some(&body));
        assert_eq!(response.status, 400, "{body}: {}", response.text());
        let error = response.json()["error"].as_str().unwrap_or("").to_string();
        assert!(error.contains(why), "{body}: {error}");
    }
}

#[test]
fn queries_are_proved_or_told_apart() {
    let running = start();
    let same = running.post("/api/prove-queries", json!({"left": "SELECT a FROM t WHERE a > 1 AND TRUE", "right": "SELECT a FROM t WHERE a > 1"}));
    assert_eq!(same["status"], "proven_equivalent", "{same}");
    let different = running.post(
        "/api/prove-queries",
        json!({"left": "SELECT a FROM t WHERE a > 1", "right": "SELECT a FROM t WHERE a > 2"}),
    );
    assert_ne!(different["status"], "proven_equivalent", "{different}");
    assert_eq!(
        running
            .api(
                "POST",
                "/api/prove-queries",
                Some(&json!({"left": "", "right": "SELECT 1"}))
            )
            .status,
        400
    );
}

// ------------------------------------------------------------------------ empty states

#[test]
fn views_answer_an_empty_state_without_a_project() {
    let running = start();
    for path in ["/api/graph", "/api/cost", "/api/changes?refresh=1"] {
        let payload = running.get(path);
        assert_eq!(payload["empty"], true, "{path}");
        assert_eq!(payload["needs"], "project");
        assert!(payload["message"].is_string());
        assert_eq!(payload["source"]["kind"], "none");
        assert!(payload.get("preview").is_none());
    }
    let scoped = running.get("/api/graph?scope=Anything");
    assert_eq!(scoped["scope"]["name"], "Anything");
    for path in ["/api/impact?node=a&column=b", "/api/overlaps?node=a"] {
        let response = running.api("GET", path, None);
        assert_eq!(response.status, 400, "{path}");
        assert_eq!(response.json()["error"], "load a project first");
    }
    assert_eq!(running.api("GET", "/api/impact?node=a", None).status, 400);
    assert_eq!(
        running.get("/api/shared-models"),
        json!({"loaded": false, "groups": []})
    );
    let reduce = running.get("/api/reduce");
    assert_eq!(reduce["loaded"], false);
    assert_eq!(running.get("/api/reduce/status")["state"], "idle");
    assert_eq!(running.get("/api/refactor/status")["state"], "idle");
    assert_eq!(running.get("/api/refactor")["models"], json!([]));
    let status = running.get("/api/status");
    assert_eq!(status["analysis"]["state"], "idle");
    assert!(status["busy"].is_array());
    let jobs = running.api(
        "POST",
        "/api/jobs",
        Some(&json!({"text": fixture_jobs(), "filename": "jobs.jsonl"})),
    );
    assert_eq!(jobs.status, 400);
    assert!(jobs.json()["error"]
        .as_str()
        .unwrap()
        .contains("load a project"));
}

// ------------------------------------------------------------------------ a loaded project

#[test]
fn a_loaded_project_serves_its_graph_impact_overlaps_cost_and_changes() {
    let running = start();
    let loaded = load_fixture(&running);
    assert_eq!(loaded["loaded"], true);
    assert_eq!(loaded["files"], fixture_files().len());
    assert_eq!(loaded["label"], "fixture");

    let graph = running.get("/api/graph");
    let ids: Vec<&str> = graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|n| n["id"].as_str())
        .collect();
    assert_eq!(ids.len(), FIXTURE_NODES, "{ids:?}");
    for key in [STG_ORDERS, REGION_REVENUE, "fx-project.raw.orders"] {
        assert!(ids.contains(&key), "{key} in {ids:?}");
    }
    assert!(!ids.iter().any(|id| id.contains(".fx_scratch.")), "{ids:?}");
    let edge = graph["edges"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["to"] == STG_ORDERS)
        .expect("an edge into stg_orders");
    assert_eq!(edge["from"], "fx-project.raw.orders");
    let node = graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == STG_ORDERS)
        .unwrap();
    assert_eq!(node["kind"], "view");
    assert_eq!(node["dataset"], "fx-project.staging");
    assert_eq!(node["dataform_tags"], json!(["daily"]));
    assert!(
        node["columns"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "amount"),
        "{node}"
    );
    assert_eq!(node["owned"], true);
    assert_eq!(graph["source"]["kind"], "project");
    assert_eq!(graph["source"]["git"], false);
    assert!(graph["completeness"]["complete"].is_boolean());
    assert!(graph["column_lineage"].is_array() && graph["gaps"].is_array());
    let raw = graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == "fx-project.raw.orders")
        .unwrap();
    assert_eq!(raw["kind"], "source");

    let impact = running.get(&format!(
        "/api/impact?node={STG_ORDERS}&column=amount&change=drop"
    ));
    assert_eq!(impact["source"]["kind"], "project");
    assert!(impact.get("kind").is_some(), "{impact}");
    let affected = impact.to_string();
    assert!(
        affected.contains("customer_revenue") && affected.contains("region_revenue"),
        "{impact}"
    );
    let bad_change = running.api(
        "GET",
        &format!("/api/impact?node={STG_ORDERS}&column=amount&change=explode"),
        None,
    );
    assert_eq!(bad_change.status, 400);

    let overlaps = running.get(&format!("/api/overlaps?node={REGION_REVENUE}"));
    assert_eq!(overlaps["node"], REGION_REVENUE);
    assert!(overlaps.get("status").is_some(), "{overlaps}");
    let not_model = running.api("GET", "/api/overlaps?node=fx-project.raw.orders", None);
    assert_eq!(not_model.status, 400);

    let status = wait_for_analysis(&running);
    assert_eq!(status["state"], "done", "{status}");
    let cost = running.get("/api/cost");
    assert!(cost.get("pending").is_none(), "{cost}");
    assert_eq!(cost["has_jobs"], false);
    assert_eq!(cost["needs_jobs"], true);
    assert!(cost["opportunities"].is_array() && cost["rules"].is_array());
    assert!(cost["validated"].is_object());
    let changes = running.get("/api/changes");
    assert_eq!(changes["can_compare"], false);
    assert!(changes["report"].is_null() && changes["proposals"].is_array());
    assert_eq!(changes["sources"][0]["name"], "Dataform project");
    let compare = running.api(
        "POST",
        "/api/changes/compare",
        Some(&json!({"base": "main"})),
    );
    assert_eq!(compare.status, 400);
    assert!(compare.json()["error"].as_str().unwrap().contains("git"));

    // job history adds measured cost and observed reads
    let jobs = running.post(
        "/api/jobs",
        json!({"text": fixture_jobs(), "filename": "jobs.jsonl"}),
    );
    assert_eq!(jobs["jobs"], 2);
    let cost = running.get("/api/cost");
    assert_eq!(cost["has_jobs"], true, "{cost}");
    assert_eq!(cost["source"]["jobs"]["count"], 2);
    let priced = running.get("/api/cost?rate=6.25");
    assert!(priced.get("currency").is_some());
    assert_eq!(running.api("GET", "/api/cost?rate=abc", None).status, 400);
    assert_eq!(running.api("GET", "/api/cost?rate=-1", None).status, 400);
    assert_eq!(running.get("/api/graph")["source"]["jobs"]["count"], 2);
    // the saved job history survives a restart of the server
    assert!(running
        .home
        .path()
        .join("job-history")
        .join("jobs.jsonl")
        .is_file());
    assert_eq!(
        running.post("/api/jobs/clear", json!({})),
        json!({"jobs": 0})
    );
    assert!(!running
        .home
        .path()
        .join("job-history")
        .join("jobs.jsonl")
        .exists());
    assert_eq!(
        running.post("/api/project/clear", json!({})),
        json!({"loaded": false})
    );
    assert_eq!(running.get("/api/graph")["empty"], true);
}

#[test]
fn scopes_limit_the_graph_and_unknown_scopes_are_errors() {
    let running = start();
    load_fixture(&running);
    running.put(
        "/api/settings/scopes",
        json!([
            {"name": "Marts", "rule": {"field": "dataset", "op": "eq", "value": "marts"}, "applies_to": ["models"]},
            {"name": "Team", "rule": {"field": "user_email", "op": "in", "value": ["ana@example.com"]}, "applies_to": ["jobs"]},
        ]),
    );
    let scoped = running.get("/api/graph?scope=Marts");
    assert_eq!(scoped["scope"]["name"], "Marts");
    let ids: Vec<&str> = scoped["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|n| n["id"].as_str())
        .collect();
    assert!(ids.contains(&REGION_REVENUE));
    assert!(!ids.contains(&"fx-project.raw.orders"), "{ids:?}");
    let unknown = running.api("GET", "/api/graph?scope=Nope", None);
    assert_eq!(unknown.status, 400);
    assert!(unknown.json()["error"]
        .as_str()
        .unwrap()
        .contains("no saved scope"));
    wait_for_analysis(&running);
    running.post(
        "/api/jobs",
        json!({"text": fixture_jobs(), "filename": "jobs.jsonl"}),
    );
    let team = running.get("/api/cost?scope=Team");
    assert_eq!(team["scope"]["name"], "Team", "{team}");
    let marts = running.get("/api/cost?scope=Marts");
    assert!(
        marts["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|n| n["node"].as_str().unwrap().contains(".marts.")),
        "{marts}"
    );
    let fields = running.get("/api/scope-fields");
    assert_eq!(fields["loaded"], "fixture");
    assert!(fields["fields"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["name"] == "user_email" && f["source"] == "job"));
}

#[test]
fn analysis_runs_in_the_background_and_is_reused_by_content() {
    let running = start();
    load_fixture(&running);
    let first = running.get("/api/status")["analysis"].clone();
    assert!(
        ["running", "done"].contains(&first["state"].as_str().unwrap()),
        "{first}"
    );
    assert_eq!(wait_for_analysis(&running)["state"], "done");
    let cache = running.home.path().join("analysis-cache");
    assert!(std::fs::read_dir(&cache).unwrap().count() >= 1);
    // the same files again: the saved analysis is reused, so it is done at once
    load_fixture(&running);
    assert_eq!(running.get("/api/status")["analysis"]["state"], "done");
    let timings = running.get("/api/status")["timings"].clone();
    assert!(
        timings
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["stage"] == "parse project"),
        "{timings}"
    );
}

#[test]
fn a_restart_shows_the_saved_graph_while_the_project_is_analysed_again() {
    let running = start();
    load_fixture(&running);
    let before = running.get("/api/graph");
    let key = live::loaded(running.server.app()).unwrap().key;
    assert!(running.home.path().join("graph-cache").is_dir());
    assert!(running.home.path().join("parse-cache").is_dir());
    let running = restart(running);
    assert!(live::restore_snapshot(
        running.server.app(),
        &key,
        "fixture",
        None
    ));
    let started = Instant::now();
    let after = running.get("/api/graph");
    assert!(started.elapsed() < Duration::from_secs(30));
    let ids = |g: &Value| -> Vec<String> {
        let mut v: Vec<String> = g["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|n| n["id"].as_str().map(str::to_string))
            .collect();
        v.sort();
        v
    };
    assert_eq!(ids(&before), ids(&after));
    assert!(!live::restore_snapshot(
        running.server.app(),
        "0123",
        "nothing saved",
        None
    ));
}

#[test]
fn a_project_folder_is_loaded_without_writing_into_it() {
    let folder = tempfile::tempdir().unwrap();
    kumosql_ui::smoke::write_fixture(folder.path()).unwrap();
    let listing = |dir: &std::path::Path| -> BTreeMap<String, Vec<u8>> {
        let mut out = BTreeMap::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for entry in std::fs::read_dir(&d).unwrap().flatten() {
                if entry.path().is_dir() {
                    stack.push(entry.path());
                } else {
                    out.insert(
                        entry.path().display().to_string(),
                        std::fs::read(entry.path()).unwrap(),
                    );
                }
            }
        }
        out
    };
    let before = listing(folder.path());
    let jobs = folder
        .path()
        .join("..")
        .join(format!("jobs-{}.jsonl", std::process::id()));
    std::fs::write(&jobs, fixture_jobs()).unwrap();
    let project = folder.path().to_path_buf();
    let jobs_path = jobs.clone();
    let running = start_with(move |o| {
        o.project = Some(project);
        o.jobs = Some(jobs_path);
    });
    let _ = std::fs::remove_file(&jobs);
    let graph = running.get("/api/graph");
    let ids: Vec<&str> = graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|n| n["id"].as_str())
        .collect();
    for key in [
        STG_ORDERS,
        REGION_REVENUE,
        "fx-project.raw.orders",
        "fx-project.marts.customer_revenue",
    ] {
        assert!(ids.contains(&key), "{key} in {ids:?}");
    }
    // the job history adds what it observed (the anonymous result table) beside the models
    assert!(ids.len() >= FIXTURE_NODES, "{ids:?}");
    assert_eq!(graph["source"]["jobs"]["count"], 2);
    wait_for_analysis(&running);
    running.get("/api/cost");
    running.get("/api/shared-models");
    assert_eq!(listing(folder.path()), before, "the project folder changed");
}

#[test]
fn shared_models_reduce_and_refactor_work_on_the_loaded_project() {
    let running = start();
    load_fixture(&running);
    let shared = running.get("/api/shared-models");
    assert_eq!(shared["loaded"], true);
    assert_eq!(shared["files_available"], true);
    let groups = shared["groups"].as_array().unwrap();
    assert!(!groups.is_empty(), "{shared}");
    let id = groups[0]["id"].as_str().unwrap().to_string();
    let patch = running.api(
        "POST",
        "/api/shared-models/patch",
        Some(&json!({"id": id, "name": "paid_orders"})),
    );
    assert_eq!(patch.status, 200, "{}", patch.text());
    assert!(
        patch.json().get("verdict").is_some() || patch.json().get("patch").is_some(),
        "{}",
        patch.text()
    );
    assert_eq!(
        running
            .api("POST", "/api/shared-models/patch", Some(&json!({})))
            .status,
        400
    );

    let reduce = running.get("/api/reduce");
    assert_eq!(reduce["loaded"], true);
    assert!(reduce["actions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["key"] == REGION_REVENUE));
    assert_eq!(
        running
            .api("POST", "/api/reduce/run", Some(&json!({"keep": ["nope"]})))
            .status,
        400
    );
    let started = running.post(
        "/api/reduce/run",
        json!({"keep": [REGION_REVENUE], "max_seconds": 60}),
    );
    assert!(
        ["running", "done", "error"].contains(&started["state"].as_str().unwrap()),
        "{started}"
    );
    let finished = running.server.app().reduction.wait();
    assert_eq!(finished["state"], "done", "{finished}");
    assert!(running.get("/api/reduce/status")["result"].is_object());

    let view = running.get("/api/refactor");
    assert!(view["models"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["key"] == REGION_REVENUE));
    let saved = running.put(
        "/api/settings/refactor",
        json!({"protected": {"models": [REGION_REVENUE]}, "editable": {"models": [STG_ORDERS]}}),
    );
    assert!(saved.is_object(), "{saved}");
    let run = running.post(
        "/api/refactor/run",
        json!({"max_states": 5, "max_seconds": 30}),
    );
    assert_eq!(run["state"], "running");
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut status = running.get("/api/refactor/status");
    while status["state"] == "running" && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
        status = running.get("/api/refactor/status");
    }
    assert!(
        ["done", "cancelled"].contains(&status["state"].as_str().unwrap()),
        "{status}"
    );
    assert!(status["result"]["front"].is_array());
    assert!(running
        .post("/api/refactor/cancel", json!({}))
        .get("state")
        .is_some());

    running.put("/api/prover", json!({"enabled": false}));
    let off = running.api(
        "POST",
        "/api/reduce/run",
        Some(&json!({"keep": [REGION_REVENUE]})),
    );
    assert_eq!(off.status, 400);
    assert!(off.json()["error"]
        .as_str()
        .unwrap()
        .contains("solver is turned off"));

    let proved = running.api(
        "POST",
        "/api/prove-tables",
        Some(&json!({"left": REGION_REVENUE, "right": REGION_REVENUE})),
    );
    assert_eq!(proved.status, 200, "{}", proved.text());
}

#[test]
fn tags_catalogs_data_sources_and_scope_queries_answer_offline() {
    let running = start();
    load_fixture(&running);
    let tags = running.get("/api/tags");
    assert!(tags["objects"].is_object() && tags["tags"].is_array());
    assert_eq!(tags["syncing"], false);
    let changed = running.put(
        "/api/tags",
        json!({"keys": [REGION_REVENUE], "add": ["Retired"]}),
    );
    assert!(
        changed["tags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["tag"] == "Retired"),
        "{changed}"
    );
    assert_eq!(
        running
            .api("PUT", "/api/tags", Some(&json!({"add": ["x"]})))
            .status,
        400
    );
    let rules = running.put(
        "/api/settings/tag_rules",
        json!([{"tag": "Marts", "rule": {"field": "dataset", "op": "eq", "value": "marts"}}]),
    );
    assert_eq!(rules[0]["tag"], "Marts");
    let preview = running.post(
        "/api/tag-rules/preview",
        json!({"tag": "Staging", "rule": {"field": "dataset", "op": "eq", "value": "staging"}}),
    );
    assert_eq!(preview["matched"], 2, "{preview}");
    let graph = running.get("/api/graph?scope=");
    assert!(graph["nodes"].is_array());

    let catalogs = running.get("/api/catalogs");
    assert!(
        catalogs["catalogs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "Dataform repository" && c["active"] == true),
        "{catalogs}"
    );
    let preview = running.post(
        "/api/catalogs/preview",
        json!({"name": "Marts", "rule": {"field": "dataset", "op": "eq", "value": "marts"}}),
    );
    assert_eq!(preview["matched"], 2, "{preview}");
    let saved = running.put(
        "/api/settings/catalogs",
        json!([{"name": "Marts", "rule": {"field": "dataset", "op": "eq", "value": "marts"}}]),
    );
    assert!(
        saved
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "Marts"),
        "{saved}"
    );
    assert_eq!(
        running.post("/api/catalogs/active", json!({"active": ["Marts"]}))["active"],
        json!(["Marts"])
    );
    let graph = running.get("/api/graph");
    let owned = graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == STG_ORDERS)
        .unwrap()["owned"]
        .clone();
    assert_eq!(owned, false, "a staging view is not in the Marts catalog");
    assert_eq!(graph["catalogs"], json!(["Marts"]));

    let sources = running.get("/api/data-sources");
    assert_eq!(sources["types"][0]["key"], "bigquery_sql");
    assert!(sources["sources"].is_array());
    let saved = running.put("/api/settings/data_sources", json!([{"name": "Owners", "type": "bigquery_sql", "query": "SELECT full_name, team FROM `p.d.owners`"}]));
    let id = saved[0]["id"].as_str().unwrap().to_string();
    let populate = running.api(
        "POST",
        "/api/data-sources/populate",
        Some(&json!({"id": id})),
    );
    assert_eq!(
        populate.status,
        400,
        "nothing runs without a warehouse: {}",
        populate.text()
    );
    assert_eq!(
        running
            .api(
                "POST",
                "/api/data-sources/populate",
                Some(&json!({"id": "missing"}))
            )
            .status,
        400
    );

    let queries = running.get("/api/scope-queries");
    assert!(queries["settings"].is_object() && queries["cached"].is_array());
    let status = running.post(
        "/api/scope-queries",
        json!({"query": "SELECT 1 AS x", "mode": "status"}),
    );
    assert_eq!(status["result"], Value::Null);
    for (body, code) in [
        (
            json!({"query": "DELETE FROM t WHERE TRUE", "mode": "status"}),
            400,
        ),
        (json!({"query": "", "mode": "status"}), 400),
        (json!({"query": "SELECT 1", "mode": "explode"}), 400),
        (json!({"query": "SELECT 1", "mode": "run"}), 400),
        (json!({"query": "SELECT 1", "mode": "check"}), 502),
    ] {
        assert_eq!(
            running
                .api("POST", "/api/scope-queries", Some(&body))
                .status,
            code,
            "{body}"
        );
    }
    let cap = running.put(
        "/api/settings/scope_queries",
        json!({"max_bytes_billed": 2_000_000_000u64}),
    );
    assert!(cap.is_object(), "{cap}");
}

#[test]
fn bigquery_catalog_endpoints_say_when_the_warehouse_is_unavailable() {
    let running = start();
    assert_eq!(
        running.get("/api/catalog/selection"),
        json!({"projects": []})
    );
    let settings = running.get("/api/catalog/settings");
    assert_eq!(settings["queryCacheHours"], 48.0);
    for path in [
        "/api/catalog/projects",
        "/api/catalog/datasets?project=p",
        "/api/catalog/tables?project=p&dataset=d",
        "/api/catalog/table?project=p&dataset=d&table=t",
    ] {
        let response = running.api("GET", path, None);
        assert_eq!(response.status, 502, "{path}");
        assert!(response.json()["error"]
            .as_str()
            .unwrap()
            .contains("not available"));
    }
    assert_eq!(running.api("GET", "/api/catalog/nope", None).status, 404);
    assert_eq!(
        running
            .api(
                "PUT",
                "/api/catalog/selection",
                Some(&json!({"projects": ["p"]}))
            )
            .status,
        502
    );
}

#[test]
fn bigquery_catalog_is_browsed_through_the_given_transport() {
    let mock = Arc::new(kumosql_bq::MockTransport::new());
    mock.on(
        kumosql_bq::transport::HttpMethod::Get,
        "/projects",
        200,
        json!({"projects": [{"id": "proj-a", "friendlyName": "A"}]}),
    );
    let access = kumosql_ui::BigQueryAccess {
        transport: mock.clone(),
        tokens: Arc::new(kumosql_bq::Authenticator::new(mock.clone()).with_token("test-token")),
    };
    let running = start_with(move |o| {
        o.connections = Connections {
            bigquery: Some(access),
            github: None,
        };
    });
    let projects = running.get("/api/catalog/projects");
    assert_eq!(projects["data"][0]["id"], "proj-a", "{projects}");
    let again = running.get("/api/catalog/projects");
    assert_eq!(again["cached"], true);
    assert_eq!(mock.requests_to("/projects").len(), 1);
}

struct FakeGitHub;

impl GitHubTransport for FakeGitHub {
    fn get_json(&self, url: &str) -> Result<Value, String> {
        use base64::Engine;
        let encode = |t: &str| base64::engine::general_purpose::STANDARD.encode(t);
        Ok(match url {
            "https://api.github.com/repos/o/r" => {
                json!({"default_branch": "main", "full_name": "o/r"})
            }
            "https://api.github.com/repos/o/r/git/trees/main?recursive=1" => json!({"tree": [
                {"path": "workflow_settings.yaml", "type": "blob"},
                {"path": "definitions/a.sqlx", "type": "blob"},
            ]}),
            "https://api.github.com/repos/o/r/contents/definitions/a.sqlx?ref=main" => {
                json!({"type": "file", "content": encode("config { type: \"view\" }\nSELECT 1 AS a")})
            }
            other => return Err(format!("unexpected request {other}")),
        })
    }
}

#[test]
fn github_browsing_uses_only_the_given_transport() {
    let offline = start();
    let response = offline.api(
        "POST",
        "/api/github/connect",
        Some(&json!({"url": "https://github.com/o/r"})),
    );
    assert_eq!(response.status, 400);
    assert!(response.json()["error"]
        .as_str()
        .unwrap()
        .contains("not available"));

    let running = start_with(|o| {
        o.connections = Connections {
            bigquery: None,
            github: Some(Arc::new(FakeGitHub)),
        };
    });
    let listing = running.post(
        "/api/github/connect",
        json!({"url": "https://github.com/o/r"}),
    );
    assert_eq!(listing["files"], json!(["definitions/a.sqlx"]));
    let file = running.post(
        "/api/github/file",
        json!({"url": "https://github.com/o/r", "branch": "main", "path": "definitions/a.sqlx"}),
    );
    assert!(file["content"].as_str().unwrap().contains("SELECT 1"));
    let bad = running.api(
        "POST",
        "/api/github/connect",
        Some(&json!({"url": "https://example.com/o/r"})),
    );
    assert_eq!(bad.status, 400);
}

#[test]
fn storage_and_repositories_are_saved_settings() {
    let running = start();
    let storage = running.get("/api/storage");
    assert_eq!(storage["configured"], false);
    assert!(storage["suggested"].is_string());
    let refused = running.api(
        "POST",
        "/api/repositories",
        Some(&json!({"repositories": [{"url": "https://github.com/o/r.git"}]})),
    );
    assert_eq!(refused.status, 400);
    assert!(refused.json()["error"]
        .as_str()
        .unwrap()
        .contains("data folder"));
    assert_eq!(
        running
            .api(
                "POST",
                "/api/storage",
                Some(&json!({"folder": "relative/path"}))
            )
            .status,
        400
    );
    let data = running.home.path().join("data");
    let saved = running.post(
        "/api/storage",
        json!({"folder": data.display().to_string()}),
    );
    assert_eq!(saved["configured"], true);
    assert!(data.is_dir());
    let listed = running.post(
        "/api/repositories",
        json!({"repositories": [{"url": "https://github.com/o/r.git", "branch": "main"}]}),
    );
    let id = listed["active"].as_str().unwrap().to_string();
    assert_eq!(listed["repositories"][0]["branch"], "main");
    assert_eq!(running.get("/api/repositories")["active"], id.as_str());
    let schedules = running.get("/api/workflow-configs");
    assert_eq!(schedules["repositories"][&id]["state"], "needs_projects");
    let configured = running.post(
        "/api/workflow-configs/settings",
        json!({"id": id, "projects": "proj-a", "location": "europe-west1"}),
    );
    assert_eq!(configured["state"], "not_loaded");
    assert_eq!(
        running
            .api(
                "POST",
                "/api/workflow-configs/refresh",
                Some(&json!({"id": "nope"}))
            )
            .status,
        400
    );
    for bad in [
        "https://user:secret@github.com/o/r.git",
        "--upload-pack=evil",
        "ext::sh -c evil",
    ] {
        assert_eq!(
            running
                .api(
                    "POST",
                    "/api/repositories",
                    Some(&json!({"repositories": [{"url": bad}]}))
                )
                .status,
            400,
            "{bad}"
        );
    }
    assert_eq!(
        running
            .api(
                "POST",
                "/api/repositories/activate",
                Some(&json!({"id": "nope"}))
            )
            .status,
        400
    );
    let cleared = running.post("/api/repositories/clear", json!({}));
    assert_eq!(cleared["removed"], 1);
    assert_eq!(running.get("/api/repositories")["repositories"], json!([]));
    // after a restart the chosen folder is still used
    let running = restart(running);
    assert_eq!(running.get("/api/storage")["configured"], true);
}

#[test]
fn uploads_with_unsafe_paths_are_refused() {
    let running = start();
    for (path, text) in [
        ("../escape.sqlx", "SELECT 1"),
        ("C:/x.sqlx", "SELECT 1"),
        ("/abs.sqlx", "SELECT 1"),
        ("definitions/a.txt", "SELECT 1"),
        ("definitions\\a.sqlx", "SELECT 1"),
    ] {
        let response = running.api(
            "POST",
            "/api/project",
            Some(&json!({"files": {path: text}})),
        );
        assert_eq!(response.status, 400, "{path}: {}", response.text());
    }
    assert_eq!(
        running
            .api("POST", "/api/project", Some(&json!({"files": {}})))
            .status,
        400
    );
    assert_eq!(
        running
            .api(
                "POST",
                "/api/project",
                Some(&json!({"files": {"a.sqlx": 5}}))
            )
            .status,
        400
    );
    assert!(running.get("/api/graph")["empty"] == true);
}

#[test]
fn version_status_and_diagnostics_never_leak_names() {
    let running = start();
    load_fixture(&running);
    running.get(&format!("/api/impact?node={STG_ORDERS}&column=amount"));
    let version = running.get("/api/version");
    assert_eq!(version["version"], kumosql_core::VERSION);
    let diagnostics = running.get("/api/diagnostics");
    assert_eq!(diagnostics["redacted"], true);
    let text = diagnostics["text"].as_str().unwrap();
    assert!(text.contains("KumoSQL"));
    assert!(
        !text.contains("stg_orders") && !text.contains(&running.token()),
        "{text}"
    );
    let log = std::fs::read_to_string(running.home.path().join("ui.log")).unwrap();
    assert!(log.contains("GET /api/impact?node,column 200"), "{log}");
    assert!(!log.contains("stg_orders") && !log.contains(&running.token()));
}

#[test]
fn the_smoke_test_passes_end_to_end_offline() {
    let work = tempfile::tempdir().unwrap();
    let report = kumosql_ui::smoke::run(&kumosql_ui::SmokeOptions {
        work_dir: Some(work.path().to_path_buf()),
        print: false,
        timeout: Duration::from_secs(300),
        ..Default::default()
    });
    let failures: Vec<String> = report
        .failures()
        .iter()
        .map(|s| format!("{}: {}", s.name, s.detail))
        .collect();
    assert!(report.ok(), "{failures:#?}");
    assert!(report.steps.len() > 30, "{}", report.steps.len());
    let saved: Value =
        serde_json::from_slice(&std::fs::read(work.path().join("smoke-report.json")).unwrap())
            .unwrap();
    assert_eq!(saved["ok"], true);
}
