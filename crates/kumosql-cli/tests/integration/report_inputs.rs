//! What a report can be told through the binary: costs and overlaps in `ci-check` and
//! `change-report`, a job history in `repeated-work`, the branches of a `UNION` in
//! `metric-definition`, a declared grain in `serve`, and row identity in `checks` and
//! `business-checks`.

use kumosql_cli::Command;
use serde_json::{json, Value};

use crate::job_procedures::Folder;

const SALES: &str = "SELECT region, SUM(amount) AS revenue FROM ${ref(\"raw\", \"orders\")} \
    WHERE status = 'paid' GROUP BY region";

fn model(folder: &Folder, path: &str, sql: &str) {
    folder.write(path, &format!("config {{ type: \"table\" }}\n{sql}\n"));
}

/// `base` has `sales` and `counts`; `head` renames `sales` to `sales_by_region` and edits `counts`.
fn snapshots(name: &str) -> Folder {
    let folder = Folder::new(name);
    for side in ["base", "head"] {
        folder.write(
            &format!("{side}/workflow_settings.yaml"),
            "defaultProject: acme\ndefaultDataset: shop\n",
        );
        folder.write(
            &format!("{side}/definitions/orders.sqlx"),
            "config { type: \"declaration\", schema: \"raw\", name: \"orders\" }\n",
        );
    }
    let counts = "SELECT region, COUNT(*) AS n FROM ${ref(\"raw\", \"orders\")} GROUP BY region";
    model(&folder, "base/definitions/sales.sqlx", SALES);
    model(&folder, "base/definitions/counts.sqlx", counts);
    model(&folder, "head/definitions/sales_by_region.sqlx", SALES);
    let edited = counts.replace("GROUP BY", "WHERE region IS NOT NULL GROUP BY");
    model(&folder, "head/definitions/counts.sqlx", &edited);
    let orders = json!({"projectId": "acme", "datasetId": "raw", "tableId": "orders"});
    let stats = json!({"tableReference": orders, "numBytes": "53687091200", "numRows": "10"});
    folder.write("stats.json", &stats.to_string());
    folder.write(
        "costs.json",
        r#"{"shop.counts": {"basis": "measured", "before": 5, "after": 2.5}, "other.t": {"basis": "estimate", "after": 1}}"#,
    );
    folder
}

fn change<'a>(report: &'a Value, model: &str) -> &'a Value {
    let changes = report["changes"].as_array().unwrap();
    changes.iter().find(|c| c["model"] == model).unwrap()
}

/// The matches of a change's `overlaps`: the table, how it matches, and whether it goes away.
fn matches(change: &Value) -> Vec<(&str, &str, bool)> {
    let found = change["overlaps"]["matches"].as_array().unwrap();
    found
        .iter()
        .map(|m| {
            (
                m["table"].as_str().unwrap(),
                m["kind"].as_str().unwrap(),
                m["retiring"].as_bool().unwrap(),
            )
        })
        .collect()
}

#[test]
fn ci_check_shows_costs_and_overlaps() {
    let folder = snapshots("ci-costs");
    let plain = folder.report(Command::CiCheck, &["base", "head"], &[]);
    let comment = plain["comment"].as_str().unwrap();
    assert!(comment.contains("unavailable") && !comment.contains("Already done"));
    assert_eq!(change(&plain, "shop.counts").get("cost_estimate"), None);

    let more = ["--costs", "costs.json", "--stats", "stats.json"];
    let costed = folder.report(Command::CiCheck, &["base", "head"], &more);
    let comment = costed["comment"].as_str().unwrap();
    // the caller's figures win over the estimate
    assert!(comment.contains("| 5 to 2.5 (measured) |"), "{comment}");
    assert!(comment.contains("new: 50 GiB (estimate)"), "{comment}");
    assert!(comment.contains("removed: 50 GiB (estimate)"), "{comment}");
    let priced = ["--stats", "stats.json", "--usd-per-tb", "6.4"];
    let priced = folder.report(Command::CiCheck, &["base", "head"], &priced);
    let comment = priced["comment"].as_str().unwrap();
    assert!(
        comment.contains("$0.3125 to $0.3125 (estimate)"),
        "{comment}"
    );

    let overlaps = folder.report(Command::CiCheck, &["base", "head"], &["--overlaps"]);
    let comment = overlaps["comment"].as_str().unwrap();
    assert!(comment.contains("Already done elsewhere"), "{comment}");
    assert!(comment.contains("retired in this change"), "{comment}");
    let renamed = change(&overlaps, "shop.sales_by_region");
    assert!(matches(renamed).contains(&("acme.shop.sales", "same_meaning", true)));
    assert_eq!(renamed["overlaps"].get("rollups"), None);
}

#[test]
fn change_report_takes_supplied_costs_and_names_what_a_model_replaces() {
    let folder = snapshots("change-costs");
    let more = ["--costs", "costs.json", "--overlaps"];
    let report = folder.report(Command::ChangeReport, &["base", "head"], &more);
    let counts = change(&report, "shop.counts");
    assert_eq!(
        counts["cost"],
        json!({"basis": "measured", "before": 5, "after": 2.5})
    );
    let renamed = change(&report, "shop.sales_by_region");
    assert_eq!(renamed["cost"]["basis"], "unavailable");
    assert!(matches(renamed).contains(&("acme.shop.sales", "same_meaning", true)));
    let first = &renamed["overlaps"]["matches"][0];
    assert_eq!(first["role"]["role"], "fact", "{first:#}");
    assert!(renamed["overlaps"]["rollups"].is_array());

    let args = ["change-report", "base", "head", "--costs", "bad.json"];
    for bad in [
        r#"["secret"]"#,
        r#"{"shop.counts": {"basis": "secret", "before": 1}}"#,
        r#"{"shop.counts": {"basis": "measured"}}"#,
        r#"{"shop.counts": {"basis": "measured", "before": 1, "secret": 2}}"#,
        r#"{"shop.secret": {"basis": "measured", "before": 1}}"#,
    ] {
        folder.write("bad.json", bad);
        let refused = folder.refused(&args);
        assert!(refused.contains("--costs"), "{refused}");
    }
}

#[test]
fn repeated_work_adds_the_measured_cost_of_its_models() {
    let folder = Folder::new("repeated-costs");
    for (name, filter) in [
        ("a", "status = 'paid'"),
        ("b", "status = 'paid'"),
        ("c", "status = 'open' AND amount > 5"),
        ("d", "status = 'open' AND amount > 5"),
    ] {
        let sql = SALES.replace("status = 'paid'", filter);
        model(&folder, &format!("definitions/{name}.sqlx"), &sql);
    }
    model(
        &folder,
        "definitions/top.sqlx",
        "SELECT region FROM ${ref(\"c\")}",
    );
    let table = |name: &str| json!({"project_id": "acme", "dataset_id": "shop", "table_id": name});
    let job = |id: &str, billed: u64, target: Option<&str>, reads: Value| {
        json!({"job_id": id, "creation_time": "2026-11-01T06:00:00Z", "state": "DONE",
            "statement_type": "SELECT", "total_bytes_billed": billed, "total_bytes_processed": billed,
            "total_slot_ms": 7, "destination_table": target.map(table), "referenced_tables": reads})
    };
    let tib = 1_099_511_627_776_u64;
    let history = json!([
        job("1", tib, Some("a"), json!([])),
        job("2", 2 * tib, Some("c"), json!([])),
        job("3", tib, Some("d"), json!([])),
        // reading a model is not building it
        job("4", 50 * tib, None, json!([table("a")])),
    ]);
    folder.write("history.json", &history.to_string());

    let args = ["."];
    let few = ["--min-nodes", "5", "--min-readers", "9"];
    let plain = folder.report(Command::RepeatedWork, &args, &few);
    assert_eq!(plain.get("measured"), None);
    assert_eq!(plain["opportunities"][0].get("measured"), None);

    let more = [
        &few[..],
        &["--jobs", "history.json", "--usd-per-tb", "5"][..],
    ]
    .concat();
    let costed = folder.report(Command::RepeatedWork, &args, &more);
    assert_eq!(costed["measured"]["unit"], "usd");
    let identical: Vec<&Value> = costed["opportunities"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o["kind"] == "identical_logic")
        .collect();
    let first = identical[0];
    assert_eq!(first["models"], json!(["acme.shop.c", "acme.shop.d"]));
    assert_eq!(first["measured"]["cost"], 15.0, "{first:#}");
    assert_eq!(first["measured"]["downstream_tables"], 1);
    let second = &identical[1]["measured"];
    assert_eq!(second["cost"], 5.0, "{second:#}");
    assert_eq!(second["jobs"], 1);
    assert_eq!(second["models_without_jobs"], 1);

    let refused = folder.refused(&["repeated-work", ".", "--usd-per-tb", "5"]);
    assert!(refused.contains("--jobs"), "{refused}");
}

#[test]
fn metric_definition_reads_each_branch_of_a_union() {
    let folder = Folder::new("branches");
    model(
        &folder,
        "definitions/channels.sqlx",
        "SELECT 'web' AS channel, SUM(amount) AS revenue FROM raw.web WHERE status = 'paid'\n\
         UNION ALL\nSELECT 'store', SUM(net) FROM raw.store",
    );
    let column = ["--model", "channels", "--column", "revenue"];
    let plain = folder.report(Command::MetricDefinition, &["."], &column);
    assert_eq!(plain.get("branches"), None);
    let more = [&column[..], &["--branches"][..]].concat();
    let report = folder.report(Command::MetricDefinition, &["."], &more);
    assert_eq!(report["definitions"], plain["definitions"]);
    let branches = report["branches"].as_array().unwrap();
    let measures: Vec<&Value> = branches
        .iter()
        .map(|b| &b["measure"]["expression"])
        .collect();
    assert_eq!(measures, ["col:raw.web.amount", "col:raw.store.net"]);
    assert_eq!(branches[0]["row_scope"].as_array().unwrap().len(), 1);
    assert_eq!(branches[1]["row_scope"], json!([]));

    // a column of no UNION has one definition
    model(&folder, "definitions/sales.sqlx", SALES);
    let more = ["--model", "sales", "--column", "revenue", "--branches"];
    let single = folder.report(Command::MetricDefinition, &["."], &more);
    assert_eq!(single["branches"], single["definitions"]);
    folder.refused(&["metric-definition", ".", "--model", "sales", "--branches"]);
}

#[test]
fn serve_takes_the_grain_its_target_does_not_show() {
    let folder = Folder::new("grain");
    folder.write(
        "schema.sql",
        "CREATE TABLE `proj.raw.orders` (id INT64, status STRING)",
    );
    folder.write(
        "runs.malloy",
        "source: orders is bigquery.table('proj.raw.orders') extend {\n  measure: order_count is count()\n}\n\
         run: orders -> {\n  group_by: status\n  aggregate: order_count\n}\n",
    );
    let sql = "SELECT status, id AS order_count FROM `proj.raw.orders`";
    let args = ["runs.malloy", "--schema", "schema.sql", "--target-sql", sql];
    let plain = folder.report(Command::Serve, &args, &[]);
    assert_eq!(plain["grain"]["target_status"], "unknown", "{plain:#}");
    let told = folder.report(Command::Serve, &args, &["--target-grain", "status"]);
    assert_eq!(told["grain"]["target_status"], "declared");
    assert_eq!(told["grain"]["target"], json!(["status"]));
    let both = ["--target-grain", "status, order_count"];
    let both = folder.report(Command::Serve, &args, &both);
    assert_eq!(both["grain"]["target"], json!(["status", "order_count"]));

    let refused = folder.refused(&[&["serve"], &args[..], &["--target-grain", "status,"]].concat());
    assert!(refused.contains("--target-grain"), "{refused}");
}

#[test]
fn checks_name_the_rows_and_the_tables() {
    let folder = Folder::new("check-names");
    let fact = json!({"kind": "not_null", "relation": "shop.orders", "column": "email"});
    let manifest =
        json!({"schema": "kumosql/contracts/v1", "contracts": [{"id": "email", "fact": fact}]});
    folder.write("contracts.json", &manifest.to_string());
    let sql = |report: &Value, part: &str| {
        let check = &report["checks"][0][part];
        check["sql"]
            .as_str()
            .or(check["source"].as_str())
            .unwrap_or_else(|| panic!("{check:#}"))
            .to_string()
    };
    let plain = folder.report(Command::Checks, &["contracts.json"], &[]);
    assert!(sql(&plain, "violation_sql").contains("violating_rows"));

    let more = [
        "--identity",
        "shop.orders=order_id,line",
        "--table",
        "shop.orders=live-project.shop.orders",
    ];
    let named = folder.report(Command::Checks, &["contracts.json"], &more);
    let query = sql(&named, "violation_sql");
    assert!(query.contains("live-project.shop.orders"), "{query}");
    assert!(
        query.contains("order_id") && query.contains("line"),
        "{query}"
    );
    assert!(!query.contains("violating_rows"), "{query}");
    // the assertion returns the same rows and still refers to the action
    let assertion = sql(&named, "dataform_assertion");
    assert!(assertion.contains("order_id"), "{assertion}");
    assert!(
        assertion.contains("ref(\"shop\", \"orders\")"),
        "{assertion}"
    );

    for bad in [
        ["--identity", "shop.orders"],
        ["--identity", "shop.orders=a,"],
        ["--identity", "secret.table=id"],
        ["--table", "secret.table=x.y"],
        ["--table", "shop.orders=a.b,c.d"],
    ] {
        let refused = folder.refused(&[&["checks", "contracts.json"], &bad[..]].concat());
        assert!(refused.contains(bad[0]), "{refused}");
    }
}

#[test]
fn business_checks_take_row_identity_and_amount_types() {
    let folder = Folder::new("business-options");
    let join = json!({"id": "customers", "check": "join_match", "matching": "sql",
        "identity": ["order_id"],
        "child": {"relation": "shop.orders", "columns": ["customer_id"]},
        "parent": {"relation": "shop.customers", "columns": ["id"]}});
    let invoice = |id: &str, tolerance: &str, lines: &str| {
        json!({"id": id, "check": "invoice_reconciliation", "tolerance": tolerance,
            "amount_types": {"headers": "numeric", "lines": lines},
            "headers": {"table": "shop.invoices", "key": ["id"], "amount": "total"},
            "lines": {"table": "shop.lines", "key": ["invoice_id"], "amount": "amount"}})
    };
    let request =
        |checks: Value| json!({"request": "kumosql/business-checks-request/v1", "checks": checks});
    let checks = json!([
        join,
        invoice("exact", "0", "int64"),
        invoice("loose", "0.01", "float64")
    ]);
    folder.write("request.json", &request(checks).to_string());
    let report = folder.report(Command::BusinessChecks, &["request.json"], &[]);
    let checks = report["checks"].as_array().unwrap();
    assert_eq!(checks[0]["columns"][0], "order_id", "{:#}", checks[0]);
    assert_eq!(checks[0].get("exact_totals"), None);
    assert_eq!(checks[1]["exact_totals"]["reading"], "exact");
    assert_eq!(
        checks[2]["exact_totals"],
        json!({"reading": "withheld", "reasons": [
            {"reason": "nonzero_tolerance"}, {"reason": "inexact_amount", "side": "lines"}]})
    );
    // every kind of check is also a Dataform assertion
    for check in checks {
        let source = check["assertion"]["source"].as_str().unwrap();
        assert!(source.contains(check["sql"].as_str().unwrap()), "{source}");
    }

    let mut misplaced = invoice("x", "0", "int64");
    misplaced["identity"] = json!(["secret"]);
    let mut untyped = invoice("x", "0", "int64");
    untyped["amount_types"] = json!({"headers": "secret", "lines": "int64"});
    let mut empty = join.clone();
    empty["identity"] = json!([]);
    for (bad, names) in [
        (misplaced, "identity"),
        (untyped, "amount_types"),
        (empty, "identity"),
    ] {
        folder.write("bad.json", &request(json!([bad])).to_string());
        let refused = folder.refused(&["business-checks", "bad.json"]);
        assert!(refused.contains(names), "{refused}");
    }
}
