//! Options that reach engine settings no command offered before, one run of the binary each:
//! `ci-check --usage`, `fingerprint-sql --where/--model-where/--key` over a project, partitioned
//! tables of `project-checks --schema`, `incremental --changing-table` and `--timeout-seconds`,
//! `pipeline-graph --jobs-where`, `minimize --stats`, `serve --seeds`, `untangle --endpoint`, `rollups --mapping`
//! and `lineage --schema` on one query. Invented names, offline.

use kumosql_cli::Command;
use serde_json::{json, Value};

use crate::job_procedures::Folder;

const DAILY: &str = "config { type: \"table\" }\n\
    select id, day, sum(amount) as total from ${ref(\"raw\", \"orders\")} group by id, day\n";
const CHANGED: &str = "config { type: \"table\" }\n\
    select id, day, sum(amount) + 1 as total from ${ref(\"raw\", \"orders\")} group by id, day\n";

/// The projects `base` and `head`: `head` changes `shop.daily`.
fn two_projects(name: &str) -> Folder {
    let folder = Folder::new(name);
    for (side, daily) in [("base", DAILY), ("head", CHANGED)] {
        folder.write(
            &format!("{side}/workflow_settings.yaml"),
            "defaultProject: acme\ndefaultDataset: shop\n",
        );
        folder.write(
            &format!("{side}/definitions/orders.sqlx"),
            "config { type: \"declaration\", schema: \"raw\", name: \"orders\" }\n",
        );
        folder.write(&format!("{side}/definitions/daily.sqlx"), daily);
        folder.write(
            &format!("{side}/definitions/gen.js"),
            "const made = require(\"includes/made\");\nmade.publish(3);\n",
        );
        folder.write(
            &format!("{side}/includes/made.js"),
            &format!("module.exports = {{ side: \"{side}\" }};\n"),
        );
    }
    folder
}

fn find<'a>(rows: &'a Value, key: &str, value: &str) -> &'a Value {
    let rows = rows.as_array().unwrap_or_else(|| panic!("{rows:#}"));
    rows.iter()
        .find(|row| row[key] == value)
        .unwrap_or_else(|| panic!("no {value} in {rows:#?}"))
}

#[test]
fn a_change_names_outside_readers_and_unread_files() {
    let folder = two_projects("usage");
    folder.write(
        "usage.csv",
        "consumer,type,table\nweekly board,tableau,shop.daily\n",
    );
    let report = folder.report(
        Command::CiCheck,
        &["base", "head"],
        &["--usage", "usage.csv"],
    );
    let readers = &report["changes"][0]["external_consumers"];
    assert_eq!(readers[0]["consumer"], "weekly board", "{report:#}");
    let comment = report["comment"].as_str().unwrap();
    assert!(
        comment.contains("outside the project: weekly board"),
        "{comment}"
    );
    let plain = folder.report(Command::CiCheck, &["base", "head"], &[]);
    assert!(plain["changes"][0].get("external_consumers").is_none());

    // the include may publish models, so the comparison is not complete
    for command in [Command::ChangeReport, Command::CiCheck] {
        let report = folder.report(command, &["base", "head"], &[]);
        let unread = find(&report["diagnostics"], "code", "unread_definitions");
        assert_eq!(unread["asset"], "definitions/gen.js", "{report:#}");
    }
}

#[test]
fn a_project_fingerprint_is_limited_and_keyed() {
    let folder = two_projects("fingerprint");
    folder.write(
        "schema.sql",
        "create table acme.raw.orders (id INT64, day DATE, amount INT64);",
    );
    let args = [
        "--project",
        "head",
        "--schema",
        "schema.sql",
        "--before-dataset",
        "old",
        "--after-dataset",
        "new",
    ];
    let run = |more: &[&str]| folder.report(Command::FingerprintSql, &args, more);
    let sql_of = |report: &Value| report["tables"][0].to_string();

    let day = run(&["--where", "day = '2026-12-01'", "--key", "id"]);
    assert!(sql_of(&day).contains("2026-12-01"), "{day:#}");
    assert!(day["tables"][0]["diff_sql"].is_string(), "{day:#}");
    let own = run(&[
        "--where",
        "day = '2026-12-01'",
        "--model-where",
        "daily=day = '2026-11-30'",
    ]);
    assert!(sql_of(&own).contains("2026-11-30"), "{own:#}");
    assert!(!sql_of(&own).contains("2026-12-01"), "{own:#}");
    let keyless = run(&["--key", "secret_key"]);
    assert!(
        keyless.to_string().contains("key_not_in_columns"),
        "{keyless:#}"
    );
    assert!(keyless["tables"][0]["diff_sql"].is_null());

    let refused = |more: &[&str]| folder.refused(&[&["fingerprint-sql"], &args[..], more].concat());
    refused(&["--column", "secret"]);
    refused(&["--model-where", "secret=true"]);
}

#[test]
fn project_checks_read_partitions_from_the_schema() {
    let folder = Folder::new("partitions");
    folder.write(
        "definitions/recent.sqlx",
        "config { type: \"table\" }\nselect id from ${ref(\"raw\", \"orders\")}\n",
    );
    folder.write(
        "schema.sql",
        "create table acme.raw.orders (id INT64, day DATE) partition by day \
         options (require_partition_filter = true);",
    );
    let codes = |more: &[&str]| {
        folder
            .report(Command::ProjectChecks, &["."], more)
            .to_string()
            .matches("partition_filter_required")
            .count()
    };
    assert_eq!(codes(&[]), 0);
    assert!(codes(&["--schema", "schema.sql"]) > 0);
}

#[test]
fn an_append_is_safe_when_the_dimension_never_changes() {
    let folder = Folder::new("changing");
    folder.write(
        "definitions/stores.sqlx",
        "config { type: \"declaration\", schema: \"raw\", name: \"stores\" }\n",
    );
    folder.write(
        "definitions/sales.sqlx",
        "config { type: \"incremental\" }\n\
         select o.id, o.created_at, s.region from ${ref(\"raw\", \"orders\")} o\n\
         left join ${ref(\"raw\", \"stores\")} s on o.store_id = s.store_id\n\
         ${when(incremental(), `where o.created_at > coalesce((select max(created_at) \
         from ${self()}), timestamp \"1970-01-01\")`)}\n",
    );
    folder.write(
        "schema.sql",
        "create table acme.raw.orders (id INT64, store_id INT64, created_at TIMESTAMP);\n\
         create table acme.raw.stores (store_id INT64, region STRING);",
    );
    let args = [".", "--schema", "schema.sql"];
    let run = |more: &[&str]| folder.report(Command::Incremental, &args, more);
    let outcome = |report: &Value| {
        let row = find(&report["models"], "model", "acme.shop.sales");
        row["verdicts"]["append_only"]["outcome"].clone()
    };
    assert_ne!(outcome(&run(&[])), "safe");
    let frozen = run(&["--changing-table", "raw.orders"]);
    assert_eq!(outcome(&frozen), "safe", "{frozen:#}");
    folder.refused(&["incremental", ".", "--changing-table", "raw.secret"]);
}

/// No rule proves this model safe when rows arrive twice, and no sequence shows a difference, so
/// the search runs until its sequences or its time are used up.
#[test]
fn a_longer_search_of_incremental_can_be_given_its_time() {
    let folder = Folder::new("search-time");
    folder.write(
        "definitions/latest.sqlx",
        "config { type: \"incremental\", uniqueKey: [\"id\"] }\n\
         select id, max(created_at) as created_at from ${ref(\"raw\", \"orders\")} group by id\n",
    );
    let verdict = |more: &[&str]| {
        let report = folder.report(Command::Incremental, &["."], more);
        let row = find(&report["models"], "model", "acme.shop.latest");
        row["verdicts"]["late_and_duplicate"].clone()
    };
    assert_eq!(verdict(&["--timeout-seconds", "600"])["outcome"], "unknown");
    let cut = verdict(&["--seeds", "100000000", "--timeout-seconds", "0.05"]);
    assert_eq!(cut["outcome"], "timeout", "{cut:#}");
    let detail = cut["detail"].as_str().unwrap();
    assert!(
        detail.ends_with(" of 100000000 random sequences"),
        "{cut:#}"
    );
    for seconds in ["0", "3601"] {
        let message = folder.refused(&["incremental", ".", "--timeout-seconds", seconds]);
        assert!(message.contains("--timeout-seconds"), "{message}");
    }
}

#[test]
fn the_graph_uses_only_the_chosen_jobs() {
    let folder = Folder::new("jobs-where");
    let table = |dataset: &str, name: &str| json!({"project_id": "acme", "dataset_id": dataset, "table_id": name});
    let job = |id: &str, user: &str| {
        json!({"job_id": id, "user_email": user, "creation_time": "2026-12-01T08:00:00Z",
            "referenced_tables": [table("raw", "orders")],
            "destination_table": table("shop", "rpt")})
    };
    let jobs = json!([job("a", "etl@example.com"), job("b", "bi@example.com")]);
    folder.write("reads.json", &jobs.to_string());
    let args = [".", "--jobs", "reads.json"];
    let all = folder.report(Command::PipelineGraph, &args, &[]);
    assert_eq!(all["observations"]["reads"], 2, "{all:#}");
    let one = folder.report(
        Command::PipelineGraph,
        &args,
        &["--jobs-where", "user_email=etl@example.com"],
    );
    assert_eq!(one["observations"]["filtered"], 1, "{one:#}");
    folder.refused(
        &[
            &["pipeline-graph"],
            &args[..],
            &["--jobs-where", "secret=1"],
        ]
        .concat(),
    );
}

#[test]
fn a_move_of_minimize_has_the_bytes_it_saves() {
    let folder = Folder::new("minimize");
    let tables = json!({"d.a": "select id, amount from raw.orders",
        "d.b": "select id, amount from raw.orders"});
    folder.write("tables.json", &tables.to_string());
    let stats = json!([{"table_schema": "raw", "table_name": "orders", "total_rows": 1000,
        "total_logical_bytes": 64000}]);
    folder.write("stats.json", &stats.to_string());
    let args = ["tables.json", "--protect", "d.b"];
    let plain = folder.report(Command::Minimize, &args, &[]);
    assert!(!plain.to_string().contains("scan_bytes"));
    let sized = folder.report(Command::Minimize, &args, &["--stats", "stats.json"]);
    assert!(sized.to_string().contains("\"scan_bytes\""), "{sized:#}");
}

#[test]
fn serve_takes_the_number_of_datasets_and_the_time_limit() {
    let folder = Folder::new("serve");
    folder.write(
        "runs.malloy",
        "source: orders is bigquery.table('acme.raw.orders') extend { measure: n is count() }\n\
         run: orders -> { group_by: id aggregate: n }\n",
    );
    let sql = "select id, count(*) as n from acme.raw.orders group by id";
    let args = ["runs.malloy", "--target-sql", sql];
    let limits = [
        "--synthetic",
        "--seeds",
        "2",
        "--equivalence",
        "--timeout-seconds",
        "5",
    ];
    let report = folder.report(Command::Serve, &args, &limits);
    assert!(
        report.to_string().contains("on 2 synthetic datasets"),
        "{report:#}"
    );
    for more in [
        &["--synthetic", "--seeds", "0"][..],
        &["--synthetic", "--seeds", "1001"],
        &["--seeds", "2"],
        &["--timeout-seconds", "5"],
        &["--equivalence", "--timeout-seconds", "0"],
    ] {
        folder.refused(&[&["serve"], &args[..], more].concat());
    }
}

#[test]
fn untangle_takes_models_made_for_outside_readers() {
    let folder = Folder::new("endpoint");
    folder.write(
        "definitions/board.sqlx",
        "config { type: \"view\" }\nselect * from ${ref(\"rpt\")}\n",
    );
    let model = |more: &[&str], key: &str| {
        let report = folder.report(Command::Untangle, &["."], more);
        find(&report["models"], "model", key).clone()
    };
    let plain = model(&[], "acme.shop.board");
    let board = model(&["--endpoint", "board"], "acme.shop.board");
    assert_ne!(plain, board);
    let made = model(&["--generated-model", "shop.rpt"], "acme.shop.rpt");
    assert_eq!(made["generated"], true, "{made:#}");
}

#[test]
fn a_mapping_can_state_that_it_is_fixed_and_complete() {
    let folder = Folder::new("rollups");
    folder.write(
        "definitions/by_store.sqlx",
        "config { type: \"table\" }\n\
         select store_id, sum(amount) as total from ${ref(\"raw\", \"orders\")} group by store_id\n",
    );
    let target = "select region, sum(amount) as total from acme.raw.orders group by region";
    let run = |facts: &str| {
        let mapping = format!("col:acme.raw.orders.store_id=col:acme.raw.orders.region{facts}");
        folder.report(
            Command::Rollups,
            &[".", "--sql", target],
            &["--mapping", &mapping],
        )
    };
    let (open, stated) = (run("").to_string(), run(",fixed,complete").to_string());
    assert!(open.len() > stated.len(), "{open}\n{stated}");
    folder.refused(&["rollups", ".", "--sql", target, "--mapping", "secret=b"]);
}

#[test]
fn lineage_of_one_query_expands_stars_with_a_schema() {
    let folder = Folder::new("stars");
    folder.write(
        "schema.sql",
        "create table acme.raw.orders (id INT64, amount INT64);",
    );
    let sql = "select * from acme.raw.orders";
    let plain = folder.report(Command::Lineage, &[sql], &[]);
    assert!(plain["columns"].as_array().unwrap().is_empty() || !plain["opaque"].is_null());
    let known = folder.report(Command::Lineage, &[sql], &["--schema", "schema.sql"]);
    let names: Vec<&Value> = known["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|column| &column["name"])
        .collect();
    assert_eq!(names, ["id", "amount"], "{known:#}");
}
