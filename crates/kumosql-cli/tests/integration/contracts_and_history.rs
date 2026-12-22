//! Contracts read from a check, compared with rows and handed to the MCP tools; counterexamples
//! as data; job histories in several files with a time window; outside readers of metrics;
//! catalogs compared with Malloy and a project. One run of the binary each, offline.

use kumosql_cli::Command;
use serde_json::{json, Value};

use crate::job_procedures::Folder;

const DUPLICATE_KEYS: &str = "select id from shop.orders group by id having count(*) > 1";
const NEGATIVE: &str = "select * from shop.orders where amount < 0";

fn find<'a>(rows: &'a Value, key: &str, value: &str) -> &'a Value {
    let rows = rows.as_array().unwrap_or_else(|| panic!("{rows:#}"));
    rows.iter()
        .find(|row| row[key] == value)
        .unwrap_or_else(|| panic!("no {value} in {rows:#?}"))
}

/// The document of a run that a gate failed.
fn gated(folder: &Folder, args: &[&str]) -> Value {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_kumosql"))
        .current_dir(&folder.0)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "{args:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn facts_of_a_check_are_compared_with_rows() {
    let folder = Folder::new("contract-rows");
    let mined = folder.report(Command::MineFacts, &[DUPLICATE_KEYS], &[]);
    assert_eq!(mined["facts"][0]["kind"], "unique", "{mined:#}");
    assert_eq!(mined["declined"], json!([]));
    // a report of mine-facts is a contracts file as it is
    folder.write("facts.json", &mined.to_string());
    folder.write("good.csv", "id,amount\n1,5\n2,7\n");
    folder.write("bad.csv", "id,amount\n1,5\n1,secret\n");

    let check = |more: &[&str]| {
        folder.report(
            Command::ContractsCheck,
            &["--contracts", "facts.json"],
            more,
        )
    };
    let holds = check(&["--table", "shop.orders=good.csv"]);
    assert_eq!(holds["contracts"][0]["status"], "holds", "{holds:#}");
    let broken = check(&["--table", "shop.orders=bad.csv"]);
    assert_eq!(broken["contracts"][0]["status"], "violated", "{broken:#}");
    assert!(!broken.to_string().contains("secret"), "{broken:#}");
    let other = check(&["--table", "shop.customers=good.csv"]);
    let unchecked = &other["contracts"][0];
    assert_eq!(unchecked["status"], "not_checked");
    assert_eq!(unchecked["reason"], "table_not_given");

    for (table, gate) in [
        ("shop.orders=bad.csv", "violated"),
        ("shop.customers=good.csv", "not-checked"),
    ] {
        let command = ["contracts-check", "--contracts", "facts.json", "--table"];
        let doc = gated(
            &folder,
            &[&command[..], &[table, "--fail-on", gate]].concat(),
        );
        assert_eq!(doc["gates"][0]["passed"], false, "{doc:#}");
    }

    // a check that states no fact says why
    let none = folder.report(Command::MineFacts, &["select 1"], &[]);
    assert_eq!(none["facts"], json!([]));
    assert!(!none["declined"].as_array().unwrap().is_empty(), "{none:#}");
    let range = folder.report(Command::MineFacts, &[NEGATIVE], &[]);
    assert_eq!(range["facts"][0]["kind"], "row_predicate", "{range:#}");
}

#[test]
fn a_counterexample_is_printed_as_rows() {
    let folder = Folder::new("counterexample");
    let pair = ["select distinct id from t", "select id from t"];
    let plain = folder.report(Command::Prove, &pair, &[]);
    assert!(plain.get("counterexample").is_none(), "{plain:#}");
    let shown = folder.report(Command::Prove, &pair, &["--counterexample"]);
    let rows = &shown["counterexample"]["tables"];
    assert!(!rows.is_null(), "{shown:#}");

    let pair = ["select id from t", "select id from t where id > 5"];
    let shown = folder.report(Command::QueryContainment, &pair, &["--counterexample"]);
    assert!(!shown["counterexample"].is_null(), "{shown:#}");
}

#[test]
fn an_mcp_call_rests_on_a_contracts_file() {
    let folder = Folder::new("mcp-contracts");
    let mined = folder.report(Command::MineFacts, &[DUPLICATE_KEYS], &[]);
    folder.write("facts.json", &mined.to_string());
    let pair = json!({"left": "select distinct id from shop.orders",
        "right": "select id from shop.orders"});
    folder.write("pair.json", &pair.to_string());
    let call = [
        "mcp",
        "call",
        ".",
        "compare_queries",
        "--arguments",
        "pair.json",
    ];
    let verdict = |more: &[&str]| {
        let doc = folder.output(&[&call[..], more].concat());
        doc["result"]["verdict"].as_str().unwrap().to_string()
    };
    assert_eq!(verdict(&[]), "not_equivalent");
    let with = ["--contracts", "facts.json"];
    assert_eq!(verdict(&with), "equivalent");
    let exploratory = [&with[..], &["--contracts-policy", "exploratory"]].concat();
    assert_eq!(verdict(&exploratory), "not_equivalent");
    folder.refused(&[&call[..], &["--contracts-policy", "strict"]].concat());
}

/// A read of `raw.orders` on a day of December 2026.
fn read(id: &str, day: u8, bytes: u64) -> Value {
    json!({"job_id": id, "creation_time": format!("2026-12-{day:02}T08:00:00Z"),
        "statement_type": "SELECT", "state": "DONE", "query": format!("select {id} from acme.raw.orders"),
        "total_bytes_billed": bytes, "total_slot_ms": 1,
        "referenced_tables": [{"projectId": "acme", "datasetId": "raw", "tableId": "orders"}]})
}

#[test]
fn job_histories_add_up_within_a_window() {
    let folder = Folder::new("job-window");
    let write = |name: &str, jobs: &[Value]| folder.write(name, &json!(jobs).to_string());
    write("one.json", &[read("a", 1, 100), read("b", 5, 1000)]);
    write("two.json", &[read("b", 5, 1000), read("c", 9, 10000)]);
    let both = ["--jobs", "one.json", "--jobs", "two.json"];
    let window = ["--from", "2026-12-02", "--to", "2026-12-06T00:00:00Z"];

    // the job in both files counts once
    let costs = |more: &[&str]| {
        let doc = folder.report(Command::ModelCosts, &[".", both[0], both[1]], more);
        doc["total"].clone()
    };
    assert_eq!(costs(&[])["jobs"], 2);
    let all = costs(&both[2..]);
    assert_eq!(
        (&all["jobs"], &all["bytes_billed"]),
        (&json!(3), &json!(11100))
    );
    let some = costs(&[&both[2..], &window].concat());
    assert_eq!(
        (&some["jobs"], &some["bytes_billed"]),
        (&json!(1), &json!(1000))
    );

    let args = [&["."], &both[..]].concat();
    let usage = folder.report(Command::TableUsage, &args, &window);
    assert_eq!(usage["records_total"], 1, "{usage:#}");
    let workload = folder.report(Command::Workload, &args, &window);
    assert_eq!(workload["window"]["start"], "2026-12-05T08:00:00Z");
    let repeated = folder.report(Command::RepeatedWork, &args, &window);
    assert_eq!(
        repeated["measured"]["window"]["end"],
        "2026-12-05T08:00:00Z"
    );
    let advice = folder.report(Command::Advisor, &args, &window);
    let window_read = &advice["materialization"]["workload"]["window"];
    assert_eq!(window_read["start"], "2026-12-05T08:00:00Z", "{advice:#}");

    // a job without a time is not left out in silence
    write(
        "late.json",
        &[json!({"job_id": "x", "query": "select 'secret'"})],
    );
    let args = ["model-costs", ".", "--jobs", "late.json"];
    let text = folder.refused(&[&args[..], &window].concat());
    assert!(text.contains("creation_time"), "{text}");
    let text = folder.refused(&["model-costs", ".", "--jobs", "one.json", "--from", "soon"]);
    assert!(text.contains("--from"), "{text}");
    let text = folder.refused(&["repeated-work", ".", "--from", "2026-12-01"]);
    assert!(text.contains("--jobs"), "{text}");
}

#[test]
fn lineage_joins_several_job_files() {
    let folder = Folder::new("job-files");
    let writes = |table: &str| {
        json!([{"job_id": table, "creation_time": "2026-12-01T08:00:00Z", "state": "DONE",
            "statement_type": "CREATE_TABLE_AS_SELECT",
            "query": format!("create or replace table acme.ops.{table} as select id, amount from acme.raw.orders")}])
        .to_string()
    };
    folder.write("one.json", &writes("daily"));
    folder.write("two.json", &writes("weekly"));
    let both = ["--jobs", "one.json", "--jobs", "two.json"];
    let lineage = folder.report(Command::Lineage, &["--project", "."], &both);
    for table in ["acme.ops.daily", "acme.ops.weekly"] {
        find(&lineage["column_lineage"], "node", table);
    }
    let args = [".", "--table", "raw.orders", "--column", "amount"];
    let impact = folder.report(Command::Impact, &args, &both);
    for table in ["acme.ops.daily", "acme.ops.weekly"] {
        find(&impact["affected"], "model", table);
    }
    let unused = folder.report(Command::UnusedColumns, &["."], &both);
    assert!(unused["history"].is_object(), "{unused:#}");
}

#[test]
fn outside_readers_count_among_the_readers_of_a_metric() {
    let folder = Folder::new("metric-usage");
    for (name, from) in [("sales", "raw.orders"), ("bookings", "raw.orders")] {
        folder.write(
            &format!("definitions/{name}.sqlx"),
            &format!("config {{ type: \"table\" }}\nselect day, sum(amount) as revenue from {from} group by day\n"),
        );
    }
    folder.write(
        "usage.csv",
        "consumer,consumer_type,table,columns\nweekly board,dashboard,shop.sales,revenue\nweekly board,dashboard,shop.bookings,revenue\nmystery,dashboard,shop.sales,\n",
    );
    let usage = ["--usage", "usage.csv"];
    let expected = json!({"consumers": 1, "metrics": 2, "reads_without_columns": 1});
    let candidates = folder.report(Command::MetricCandidates, &["."], &usage);
    assert_eq!(candidates["usage"], expected, "{candidates:#}");
    assert!(candidates.to_string().contains("dashboard:weekly board"));
    let plain = folder.report(Command::MetricCandidates, &["."], &[]);
    assert!(plain.get("usage").is_none());
    let args = ["metrics", "consistency", "."];
    let consistency = folder.output(&[&args[..], &usage].concat());
    assert_eq!(consistency["usage"], expected, "{consistency:#}");
}

#[test]
fn a_catalog_is_compared_with_measures_and_tables() {
    let folder = Folder::new("catalog-sources");
    folder.write(
        "definitions/sales.sqlx",
        "config { type: \"table\" }\nselect day, sum(amount) as revenue from ${ref(\"raw\", \"orders\")} group by day\n",
    );
    folder.write(
        "models/orders.malloy",
        "source: orders is duckdb.table('shop.sales') extend {\n  measure: total is sum(revenue)\n}\n",
    );
    folder.write(
        "catalog.yaml",
        "schema: kumosql/catalog/v1\nmetrics:\n  - {name: total, source_ref: orders.total}\n  - {name: revenue, source_ref: sales.revenue}\n  - {name: lost, source_ref: orders.lost}\ntables:\n  - {name: shop.sales}\n  - {name: shop.gone}\n",
    );
    let check = |more: &[&str]| {
        let doc = folder.output(&[&["catalog", "check", "catalog.yaml"], more].concat());
        let schema: Value = serde_json::from_str(Command::CatalogCheck.json_schema()).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        let errors: Vec<String> = validator.iter_errors(&doc).map(|e| e.to_string()).collect();
        assert!(errors.is_empty(), "{errors:?}\n{doc:#}");
        let findings = doc["findings"].as_array().unwrap().iter();
        let missing: Vec<String> = findings
            .map(|f| f["reference"].as_str().unwrap().to_string())
            .collect();
        (missing, doc)
    };
    assert_eq!(check(&[]).0, Vec::<String>::new());
    let (malloy, project) = (["--malloy", "models"], ["--project", "."]);
    assert_eq!(check(&malloy).0, ["sales.revenue", "orders.lost"]);
    let (missing, doc) = check(&project);
    assert_eq!(missing, ["shop.gone"]);
    assert_eq!(doc["sources"]["checked"], json!(["tables"]));
    let (missing, doc) = check(&[malloy, project].concat());
    assert_eq!(missing, ["orders.lost", "shop.gone"]);
    assert_eq!(doc["valid"], false);
    assert_eq!(doc["sources"]["measures"], 1, "{doc:#}");
    let args = ["catalog", "check", "catalog.yaml", "--project", "."];
    gated(&folder, &[&args[..], &["--fail-on", "findings"]].concat());
}

#[test]
fn a_notebook_scan_completes_short_table_names() {
    let folder = Folder::new("notebook-names");
    let cell = json!({"cell_type": "code", "metadata": {}, "outputs": [], "execution_count": null,
        "source": ["%%bigquery\n", "select id from orders"]});
    let notebook = json!({"nbformat": 4, "nbformat_minor": 5, "metadata": {}, "cells": [cell]});
    folder.write("look.ipynb", &notebook.to_string());
    let names = ["--project", "acme", "--dataset", "raw"];
    let scan = folder.report(Command::Assets, &["notebook", "look.ipynb"], &names);
    assert_eq!(
        scan["references"][0]["table"], "acme.raw.orders",
        "{scan:#}"
    );
    folder.write("board.twb", "<workbook/>");
    folder.refused(&["assets", "tableau", "board.twb", "--dataset", "raw"]);
}
