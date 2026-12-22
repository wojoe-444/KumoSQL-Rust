//! `--views` and the `views` key through the binary: views that the project reads, or that read its
//! tables, and that only the warehouse defines.

use kumosql_cli::Command;
use serde_json::{json, Value};

use crate::job_procedures::Folder;

/// `rpt` reads the view `ops.daily`, which reads `stg`; the view `bi.dash` reads `rpt`.
const VIEWS: &str = "CREATE VIEW ops.daily (id, total) AS SELECT id, amount FROM shop.stg;
    CREATE VIEW `acme.bi.dash` AS SELECT total FROM `acme.shop.rpt`;
    CREATE VIEW acme.bi.alone AS SELECT x FROM acme.bi.elsewhere;";

fn project(name: &str) -> Folder {
    let folder = Folder::new(name);
    folder.write(
        "definitions/stg.sqlx",
        "config { type: \"table\" }\nselect id, amount, note from ${ref(\"raw\", \"orders\")}\n",
    );
    folder.write("views/nested/all.sql", VIEWS);
    folder
}

fn lineage(folder: &Folder, more: &[&str]) -> Value {
    let args = ["--project", ".", "--model", "rpt", "--column", "total"];
    folder.report(Command::Lineage, &args, more)
}

/// The far end of each upstream hop of `rpt.total`, and what said so.
fn upstream(report: &Value) -> Vec<(&str, &str, &str)> {
    let edges = report["edges"].as_array().unwrap().iter();
    edges
        .filter(|e| e["direction"] == "upstream")
        .map(|e| {
            (
                e["from"]["node"].as_str().unwrap(),
                e["from"]["column"].as_str().unwrap(),
                e["source"].as_str().unwrap(),
            )
        })
        .collect()
}

#[test]
fn lineage_goes_on_through_a_view_outside_the_project() {
    let folder = project("views-lineage");
    let daily = ("acme.ops.daily", "total", "project");
    assert_eq!(upstream(&lineage(&folder, &[])), [daily]);

    let through = [
        daily,
        ("acme.shop.stg", "amount", "views"),
        ("acme.raw.orders", "amount", "project"),
    ];
    let row = |schema: &str, name: &str, query: &str| {
        json!({"table_catalog": "acme", "table_schema": schema, "table_name": name,
            "view_definition": query, "use_standard_sql": "YES"})
    };
    let daily = "SELECT id, amount AS total FROM shop.stg";
    let ddl = json!({"table_schema": "ops", "table_name": "daily", "table_type": "VIEW",
        "ddl": "CREATE VIEW `acme.ops.daily` (id, total) AS SELECT id, amount FROM shop.stg;"});
    let table = json!({"table_schema": "raw", "table_name": "orders",
        "ddl": "CREATE TABLE `acme.raw.orders` (id INT64)"});
    for (path, text) in [
        ("views/nested/all.sql", VIEWS.to_string()),
        (
            "views.json",
            json!([row("ops", "daily", daily)]).to_string(),
        ),
        (
            "views.csv",
            format!("TABLE_CATALOG,TABLE_SCHEMA,TABLE_NAME,VIEW_DEFINITION\nacme,ops,daily,\"{daily}\"\n"),
        ),
        ("tables.jsonl", format!("{table}\n{ddl}\n")),
    ] {
        folder.write(path, &text);
        let given = path.strip_suffix("/nested/all.sql").unwrap_or(path);
        let report = lineage(&folder, &["--views", given]);
        assert_eq!(upstream(&report), through, "{path}: {report:#}");
        assert_eq!(report["complete"], true, "{path}");
    }
    let report = lineage(&folder, &["--views", "views"]);
    assert_eq!(
        report["target"]["downstream_models"],
        json!(["acme.bi.dash"])
    );
    // a view that has nothing to do with the project is left out
    let all = folder.report(
        Command::Lineage,
        &["--project", "."],
        &["--views", "views", "--table-statuses"],
    );
    assert!(!all.to_string().contains("alone"));

    // a view in legacy SQL stops the trace
    let mut legacy = row("ops", "daily", "SELECT id FROM [acme:shop.stg]");
    legacy["use_standard_sql"] = json!("NO");
    folder.write("legacy.json", &json!([legacy]).to_string());
    let report = lineage(&folder, &["--views", "legacy.json"]);
    assert_eq!(report["complete"], false, "{report:#}");
    assert_eq!(upstream(&report), [("acme.ops.daily", "total", "project")]);
}

#[test]
fn a_compiled_graph_and_its_jobs_take_views_and_functions() {
    let folder = project("views-compiled");
    let graph = json!({
        "projectConfig": {"defaultDatabase": "acme", "defaultSchema": "shop"},
        "tables": [{
            "target": {"database": "acme", "schema": "shop", "name": "rpt"}, "type": "table",
            "query": "select id, acme.util.pick(total, id) as total from `acme.ops.daily`"}]});
    folder.write("graph.json", &graph.to_string());
    folder.write(
        "udfs.sql",
        "CREATE FUNCTION acme.util.pick(a INT64, b INT64) AS (a * 2);",
    );
    // the job writes `stg`, which only the view reads
    let job = json!([{"job_id": "load", "creation_time": "2026-12-01T08:00:00Z", "state": "DONE",
        "statement_type": "CREATE_TABLE_AS_SELECT",
        "query": "CREATE OR REPLACE TABLE acme.shop.stg AS SELECT id, amount FROM acme.raw.orders"}]);
    folder.write("load.json", &job.to_string());
    let graph = [
        "--compiled-graph",
        "graph.json",
        "--model",
        "rpt",
        "--column",
        "total",
    ];
    let ends = |more: &[&str]| -> Vec<(String, String)> {
        let report = folder.report(Command::Lineage, &graph, more);
        let edges = upstream(&report).into_iter();
        edges
            .map(|(node, column, source)| (format!("{node}.{column}"), source.to_string()))
            .collect()
    };
    let hop = |column: &str, source: &str| (column.to_string(), source.to_string());
    let (id, total) = (
        hop("acme.ops.daily.id", "project"),
        hop("acme.ops.daily.total", "project"),
    );
    assert_eq!(ends(&[]), [id, total.clone()]);
    assert_eq!(
        ends(&["--functions", "udfs.sql"]),
        std::slice::from_ref(&total)
    );
    assert_eq!(
        ends(&[
            "--functions",
            "udfs.sql",
            "--views",
            "views",
            "--jobs",
            "load.json"
        ]),
        [
            total,
            hop("acme.shop.stg.amount", "views"),
            hop("acme.raw.orders.amount", "jobs"),
        ]
    );
}

#[test]
fn impact_and_unused_columns_count_the_views_that_read_the_project() {
    let folder = project("views-readers");
    let args = [".", "--target", "shop.stg.amount"];
    let plain = folder.report(Command::Impact, &args, &[]);
    assert_eq!(plain["affected"], json!([]));
    let report = folder.report(Command::Impact, &args, &["--views", "views"]);
    let affected: Vec<(&str, &Value)> = report["affected"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["model"].as_str().unwrap(), &m["owned"]))
        .collect();
    assert_eq!(
        affected,
        [
            ("acme.ops.daily", &json!(false)),
            ("acme.shop.rpt", &json!(true)),
            ("acme.bi.dash", &json!(false)),
        ]
    );
    assert_eq!(report["not_owned"], 2);

    let unused = |more: &[&str]| {
        let report = folder.report(Command::UnusedColumns, &["."], more);
        (report["tables"].clone(), report["not_checked"].clone())
    };
    let (tables, not_checked) = unused(&[]);
    assert_eq!(tables, json!([]));
    assert_eq!(not_checked.as_array().unwrap().len(), 2);
    let (tables, not_checked) = unused(&["--views", "views"]);
    assert_eq!(not_checked, json!([]));
    let found: Vec<(&Value, &Value)> = tables
        .as_array()
        .unwrap()
        .iter()
        .map(|t| (&t["table"], &t["unused"]))
        .collect();
    assert_eq!(
        found,
        [
            (&json!("acme.shop.rpt"), &json!(["id"])),
            (&json!("acme.shop.stg"), &json!(["note"])),
        ]
    );
}

#[test]
fn a_change_report_lists_views_as_consumers_and_never_as_changes() {
    let folder = Folder::new("views-change");
    for side in ["base", "head"] {
        folder.write(
            &format!("{side}/workflow_settings.yaml"),
            "defaultProject: acme\ndefaultDataset: shop\n",
        );
        folder.write(
            &format!("{side}/definitions/stg.sqlx"),
            &format!("config {{ type: \"table\" }}\nselect 1 as id, '{side}' as amount\n"),
        );
    }
    folder.write(
        "head/definitions/fresh.sqlx",
        "config { type: \"table\" }\nselect 2 as id\n",
    );
    folder.write(
        "views.sql",
        "CREATE VIEW bi.old AS SELECT amount FROM shop.stg;
         CREATE VIEW bi.late AS SELECT id FROM shop.fresh;",
    );
    folder.write("kumosql.yaml", "views: [views.sql]\n");
    let args = ["base", "head", "--config", "kumosql.yaml"];
    for command in [Command::ChangeReport, Command::CiCheck] {
        let report = folder.report(command, &args, &["--overlaps"]);
        let changes: Vec<(&Value, Vec<&str>)> = report["changes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                let consumers = &c["consumers"];
                let models = consumers["models"].as_array().or(consumers.as_array());
                let models = models.unwrap().iter().map(|m| m.as_str().unwrap());
                (&c["model"], models.collect())
            })
            .collect();
        assert_eq!(
            changes,
            [
                (&json!("shop.fresh"), vec!["bi.late"]),
                (&json!("shop.stg"), vec!["bi.old"]),
            ],
            "{report:#}"
        );
    }
}

#[test]
fn the_config_key_reaches_only_the_commands_with_the_flag() {
    let folder = project("views-config");
    folder.write("kumosql.yaml", "views: [views]\n");
    assert_eq!(upstream(&lineage(&folder, &[])).len(), 3);
    let args = ["--model", "rpt", "--column", "total"];
    let report = folder.report(Command::MetricDefinition, &["."], &args);
    assert_eq!(
        report["definitions"][0]["measure"]["expression"], "col:acme.raw.orders.amount",
        "{report:#}"
    );
    let config = folder.report(Command::Config, &["--explain"], &[]);
    assert_eq!(config["settings"]["views"], json!(["views"]));
    assert_eq!(config["origins"]["views"], "file");
    // a command that plans changes to the project sees the project only
    let graph = folder.report(Command::PipelineGraph, &["."], &[]);
    assert!(!graph.to_string().contains("dash"));

    folder.write(
        "arguments.json",
        r#"{"table": "shop.stg", "column": "amount"}"#,
    );
    let args = [
        "mcp",
        "call",
        ".",
        "impact",
        "--arguments",
        "arguments.json",
    ];
    let answer = folder.output(&args);
    assert_eq!(answer["result"]["counts"]["affected"], 3, "{answer:#}");
}

/// A model over a view and a model over the table of the view are the same query.
#[test]
fn a_proof_reads_through_a_view_outside_the_project() {
    let folder = project("views-proof");
    folder.write(
        "views/nested/all.sql",
        "CREATE VIEW ops.daily AS SELECT id, amount AS total FROM shop.stg",
    );
    folder.write(
        "definitions/through.sqlx",
        "config { type: \"table\" }\nselect id, total from ops.daily\n",
    );
    folder.write(
        "definitions/direct.sqlx",
        "config { type: \"table\" }\nselect id, amount as total from ${ref(\"stg\")}\n",
    );
    let status = |more: &[&str]| {
        let models = [".", "through", "direct"];
        folder.report(Command::ProveModels, &models, more)["status"].take()
    };
    assert_ne!(status(&[]), "equivalent");
    assert_eq!(status(&["--views", "views"]), "equivalent");
    let metric = |more: &[&str]| {
        let pair = [".", "--left", "through.total", "--right", "direct.total"];
        folder.report(Command::MetricProof, &pair, more)["verdict"].take()
    };
    let through = metric(&["--views", "views"]);
    folder.write("kumosql.yaml", "views: [views]\n");
    assert_eq!(status(&[]), "equivalent");
    assert_eq!(metric(&[]), through);
}

#[test]
fn warehouse_lineage_follows_a_view_between_jobs() {
    let folder = project("views-jobs");
    let job = |id: &str, query: &str| {
        json!({"job_id": id, "creation_time": "2026-12-01T08:00:00Z", "state": "DONE",
            "statement_type": "CREATE_TABLE_AS_SELECT", "query": query})
    };
    let jobs = json!([
        job(
            "a",
            "CREATE OR REPLACE TABLE acme.shop.stg AS SELECT id, amount FROM acme.raw.orders"
        ),
        job(
            "b",
            "CREATE OR REPLACE TABLE acme.shop.out AS SELECT total FROM acme.ops.daily"
        ),
    ]);
    folder.write("history.json", &jobs.to_string());
    folder.write(
        "full.sql",
        "CREATE VIEW acme.ops.daily (id, total) AS SELECT id, amount FROM acme.shop.stg;",
    );
    let source = |more: &[&str]| {
        let args = ["--jobs", "history.json", "--target", "acme.shop.out"];
        folder
            .report(Command::WarehouseLineage, &args, more)
            .to_string()
            .contains("acme.raw.orders")
    };
    assert!(!source(&[]));
    assert!(source(&["--views", "full.sql"]));
}

#[test]
fn views_that_cannot_be_used_are_refused() {
    let folder = project("no-views");
    folder.write("none.sql", "select secret from secret_table");
    folder.write("bare.sql", "CREATE VIEW secret AS SELECT 1 AS secret");
    folder.write("broken.sql", "CREATE VIEW a.b AS SELEC secret");
    folder.write(
        "rows.json",
        r#"[{"table_name": "secret", "table_schema": "s"}]"#,
    );
    folder.write("rows.txt", "secret");
    for path in [
        "none.sql",
        "bare.sql",
        "broken.sql",
        "rows.json",
        "rows.txt",
        "missing.sql",
    ] {
        let error = folder.refused(&["impact", ".", "--table", "stg", "--views", path]);
        assert!(error.contains("--views"), "{path}: {error}");
    }
    // It says how a project is read, so a query alone does not take it.
    folder.refused(&["lineage", "select secret", "--views", "views"]);
}
