//! `types`, `check` with a schema or a gate, `query-cost` and `snapshot-check`, through the binary.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Output};

use kumosql_cli::Command;
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const SCHEMA: &str = "CREATE TABLE shop.orders (id INT64 NOT NULL, customer_id INT64, status STRING, ts TIMESTAMP) PARTITION BY DATE(ts) OPTIONS (require_partition_filter = TRUE);
CREATE TABLE shop.customers (id INT64 NOT NULL, name STRING, tags ARRAY<STRING>);
";

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Folder {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-type-tools")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("schema.sql"), SCHEMA).unwrap();
        Folder(dir)
    }

    fn spawn(&self, args: &[&str]) -> Output {
        Process::new(BIN)
            .current_dir(&self.0)
            .args(args)
            .output()
            .unwrap()
    }

    /// The document of a call that ends with `code`, checked against the command's schema.
    fn report(&self, command: Command, code: i32, args: &[&str]) -> Value {
        let out = self.spawn(&[&[command.name()], args].concat());
        let document: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|_| panic!("{args:?}: {}", String::from_utf8_lossy(&out.stderr)));
        assert_eq!(out.status.code(), Some(code), "{document:#}");
        let schema: Value = serde_json::from_str(command.json_schema()).unwrap();
        jsonschema::meta::validate(&schema).unwrap();
        let errors: Vec<String> = jsonschema::validator_for(&schema)
            .unwrap()
            .iter_errors(&document)
            .map(|e| format!("{}: {e}", e.instance_path()))
            .collect();
        assert!(errors.is_empty(), "{errors:#?}\n{document:#}");
        document
    }

    /// The error of a refused call: exit status 2, and no text of the input.
    fn refused(&self, args: &[&str]) -> String {
        let out = self.spawn(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let text = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
        assert!(!text.contains("secret"), "{text}");
        text
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn codes(findings: &Value, member: &str) -> Vec<String> {
    findings
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f[member].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn types_names_every_output_column_with_its_type() {
    let folder = Folder::new("types");
    fs::write(
        folder.0.join("functions.sql"),
        "CREATE TEMP FUNCTION cents(x NUMERIC) RETURNS INT64 AS (CAST(x * 100 AS INT64));\n",
    )
    .unwrap();
    let query = "SELECT o.id, tags, COUNT(*) AS n, cents(1) AS c FROM shop.orders AS o JOIN shop.customers AS u ON o.customer_id = u.id GROUP BY 1, 2";
    let document = folder.report(
        Command::Types,
        0,
        &[
            query,
            "--schema",
            "schema.sql",
            "--functions",
            "functions.sql",
        ],
    );
    let columns = document["columns"].as_array().unwrap();
    let types: Vec<(&str, &str)> = columns
        .iter()
        .map(|c| (c["name"].as_str().unwrap(), c["type"].as_str().unwrap()))
        .collect();
    assert_eq!(
        types,
        [
            ("id", "INT64"),
            ("tags", "ARRAY<STRING>"),
            ("n", "INT64"),
            ("c", "INT64")
        ]
    );
    assert_eq!(document["complete"], true);
    assert_eq!(document["findings"], json!([]));
    assert!(document["tables"]
        .as_array()
        .unwrap()
        .iter()
        .all(|t| t["known"] == true));

    // Without declarations a type is not guessed.
    let document = folder.report(Command::Types, 0, &["SELECT id FROM shop.orders"]);
    assert_eq!(document["complete"], false);
    assert_eq!(document["columns"][0]["type"], Value::Null);
    assert_eq!(
        document["tables"],
        json!([{"name": "shop.orders", "known": false}])
    );
}

#[test]
fn types_reports_errors_and_can_fail_on_them() {
    let folder = Folder::new("errors");
    let query = "SELECT no_such_column, status = id AS odd FROM shop.orders";
    let schema = ["--schema", "schema.sql"];
    let document = folder.report(Command::Types, 0, &[&[query], &schema[..]].concat());
    let found = codes(&document["findings"], "code");
    assert!(found.contains(&"unknown_column".into()), "{document:#}");
    assert!(
        found.contains(&"incompatible_operands".into()),
        "{document:#}"
    );
    let document = folder.report(
        Command::Types,
        3,
        &[query, "--schema", "schema.sql", "--fail-on", "findings"],
    );
    assert_eq!(document["gates"][0]["gate"], "findings");
    assert_eq!(document["gates"][0]["passed"], false);

    // A table the schema lacks is a gap, unless the schema is said to be complete.
    let other = "SELECT x FROM shop.missing";
    let document = folder.report(Command::Types, 0, &[&[other], &schema[..]].concat());
    assert_eq!(document["findings"], json!([]));
    assert!(!document["unknown"].as_array().unwrap().is_empty());
    let document = folder.report(
        Command::Types,
        0,
        &[other, "--schema", "schema.sql", "--complete-schema"],
    );
    assert_eq!(codes(&document["findings"], "code"), ["unknown_table"]);
}

#[test]
fn types_can_qualify_the_columns_of_a_query() {
    let folder = Folder::new("qualify");
    let document = folder.report(
        Command::Types,
        0,
        &[
            "SELECT status, name -- kept\nFROM shop.orders AS o JOIN shop.customers AS c ON customer_id = c.id",
            "--schema",
            "schema.sql",
            "--qualify",
        ],
    );
    let qualified = &document["qualified"];
    assert_eq!(qualified["qualified"], 3);
    let sql = qualified["sql"].as_str().unwrap();
    assert!(
        sql.starts_with("SELECT o.status, c.name -- kept\n") && sql.contains("ON o.customer_id"),
        "{sql}"
    );
}

#[test]
fn check_reads_the_schema_for_partitions_nulls_and_types() {
    let folder = Folder::new("check");
    let query = "SELECT id FROM shop.orders WHERE CAST(DATE(ts) AS STRING) = '2025-01-01' AND id NOT IN (SELECT customer_id FROM shop.orders WHERE DATE(ts) = '2025-01-01')";
    let plain = folder.report(Command::Check, 0, &[query]);
    assert!(plain.get("types").is_none() && plain.get("gates").is_none());
    assert!(!plain.to_string().contains("partition_filter_required"));

    let document = folder.report(Command::Check, 0, &[query, "--schema", "schema.sql"]);
    let found = codes(&document["findings"], "check");
    assert!(
        found.iter().any(|c| c.starts_with("partition_")),
        "{document:#}"
    );
    assert!(found.contains(&"not_in_null".into()), "{document:#}");
    assert_eq!(document["types"]["columns"][0]["type"], "INT64");

    let document = folder.report(
        Command::Check,
        3,
        &[query, "--schema", "schema.sql", "--fail-on", "findings"],
    );
    assert_eq!(document["gates"][0]["passed"], false);
    let document = folder.report(
        Command::Check,
        3,
        &["SELECT id FROM t LIMIT 5", "--fail-on", "ties"],
    );
    assert_eq!(document["gates"][0]["gate"], "ties");
    let clean = folder.report(
        Command::Check,
        0,
        &[
            "SELECT id FROM t",
            "--fail-on",
            "ties",
            "--fail-on",
            "findings",
        ],
    );
    assert!(clean["gates"]
        .as_array()
        .unwrap()
        .iter()
        .all(|g| g["passed"] == true));
}

#[test]
fn check_explains_a_reserved_word_that_stops_the_parser() {
    let folder = Folder::new("reserved");
    let document = folder.report(Command::Check, 0, &["SELECT id AS order FROM t"]);
    assert_eq!(codes(&document["findings"], "check"), ["reserved_alias"]);
    assert!(document["ties"]["unsupported"].is_string());
    folder.refused(&["check", "SELECT secret FROM"]);
}

#[test]
fn snapshot_check_describes_an_export_and_its_age() {
    let folder = Folder::new("snapshot");
    fs::write(
        folder.0.join("columns.csv"),
        "table_schema,table_name,column_name,data_type,is_nullable,is_partitioning_column,exported_at\n\
         shop,orders,id,INT64,NO,NO,2020-01-01T00:00:00Z\n\
         shop,orders,day,DATE,YES,YES,2020-01-01T00:00:00Z\n\
         shop,orders,odd,NOT A TYPE,YES,NO,2020-01-01T00:00:00Z\n\
         shop,,lost,INT64,YES,NO,2020-01-01T00:00:00Z\n",
    )
    .unwrap();
    let document = folder.report(Command::SnapshotCheck, 0, &["columns.csv"]);
    assert_eq!(document["file"], "columns.csv");
    assert_eq!(document["tables"], 1);
    assert_eq!(document["columns"], 3);
    assert_eq!(document["skipped_rows"], 1);
    assert_eq!(document["partitioned_tables"], 1);
    assert_eq!(document["has_clustering"], false);
    assert_eq!(
        document["unread_types"],
        json!([{"table": "shop.orders", "column": "odd", "data_type": "NOT A TYPE"}])
    );
    assert_eq!(document["age"]["source"], "exported");

    let document = folder.report(
        Command::SnapshotCheck,
        3,
        &["columns.csv", "--max-age-days", "30"],
    );
    assert_eq!(document["gates"][0]["gate"], "stale");
    let document = folder.report(
        Command::SnapshotCheck,
        0,
        &["columns.csv", "--max-age-days", "100000"],
    );
    assert_eq!(document["gates"][0]["passed"], true);
}

/// `items` has one row per order line, `daily` computes a ratio and `monthly` averages it.
fn project(name: &str) -> Folder {
    let folder = Folder::new(name);
    let table = |config: &str, sql: &str| format!("config {{ type: \"table\"{config} }}\n{sql}\n");
    for (file, text) in [
        (
            "workflow_settings.yaml",
            "defaultProject: acme\ndefaultDataset: shop\n".to_string(),
        ),
        (
            "definitions/raw_items.sqlx",
            "config { type: \"declaration\", schema: \"raw\", name: \"raw_items\" }\n".to_string(),
        ),
        (
            "definitions/items.sqlx",
            table(
                ", assertions: { uniqueKey: [\"order_id\", \"line\"] }",
                "select order_id, line, qty, paid, date(sold_at, 'UTC') as sold_on from ${ref(\"raw_items\")}",
            ),
        ),
        (
            "definitions/daily.sqlx",
            table(
                "",
                "select sold_on, safe_divide(sum(paid), sum(qty)) as price from ${ref(\"items\")} group by sold_on",
            ),
        ),
        (
            "definitions/monthly.sqlx",
            table(
                "",
                "select date_trunc(sold_on, month) as month, avg(price) as price, current_date() as built_on from ${ref(\"daily\")} group by month",
            ),
        ),
        ("definitions/broken.sqlx", table("", "select secret, from where")),
        (
            "columns.csv",
            "table_catalog,table_schema,table_name,column_name,data_type,is_nullable\n\
             acme,raw,raw_items,order_id,INT64,YES\n\
             acme,raw,raw_items,line,INT64,YES\n\
             acme,raw,raw_items,qty,INT64,YES\n\
             acme,raw,raw_items,paid,NUMERIC,YES\n\
             acme,raw,raw_items,sold_at,TIMESTAMP,YES\n\
             acme,shop,items,order_id,INT64,YES\n\
             acme,shop,items,line,INT64,YES\n\
             acme,shop,items,qty,INT64,YES\n\
             acme,shop,items,paid,FLOAT64,YES\n\
             acme,shop,items,sold,DATE,YES\n"
                .to_string(),
        ),
    ] {
        let path = folder.0.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    folder
}

const DOUBLED: &str = "SELECT a.order_id, SUM(a.qty) AS qty FROM ${ref(\"items\")} AS a JOIN ${ref(\"items\")} AS b ON a.order_id = b.order_id GROUP BY 1";

#[test]
fn check_finds_joins_that_repeat_rows() {
    let folder = Folder::new("fan-out");
    let query = "SELECT o.id, SUM(o.amount) AS total FROM shop.o AS o JOIN shop.l AS l ON o.id = l.order_id GROUP BY 1";
    let plain = folder.report(Command::Check, 0, &[query]);
    assert_eq!(plain["findings"], json!([]));
    let facts = r#"{"shop.o": {"unique_keys": [["id"]]}, "shop.l": {"unique_keys": [["order_id", "line"]]}}"#;
    let document = folder.report(
        Command::Check,
        3,
        &[query, "--facts-json", facts, "--fail-on", "findings"],
    );
    let found = codes(&document["findings"], "check");
    assert!(found.contains(&"fan_out".into()), "{document:#}");
    // one row of `l` per order: nothing repeats
    let facts =
        r#"{"shop.o": {"unique_keys": [["id"]]}, "shop.l": {"unique_keys": [["order_id"]]}}"#;
    let document = folder.report(
        Command::Check,
        0,
        &[query, "--facts-json", facts, "--fail-on", "findings"],
    );
    assert_eq!(document["findings"], json!([]));

    let today = "SELECT id FROM shop.o WHERE day = CURRENT_DATE()";
    let document = folder.report(Command::Check, 3, &[today, "--fail-on", "cautions"]);
    assert_eq!(document["gates"][0]["gate"], "cautions");
    assert_eq!(document["cautions"].as_array().unwrap().len(), 1);
}

#[test]
fn check_and_types_read_the_tables_of_a_project() {
    let folder = project("project");
    let from = ["--project", "."];
    let document = folder.report(Command::Check, 0, &[&[DOUBLED], &from[..]].concat());
    let found = codes(&document["findings"], "check");
    assert!(found.contains(&"fan_out".into()), "{document:#}");
    assert_eq!(document["project"]["folder"], ".");
    let one_row = folder.report(
        Command::Check,
        0,
        &[&[DOUBLED, "--assume-grain", "items=order_id"], &from[..]].concat(),
    );
    assert_eq!(one_row["findings"], json!([]), "{one_row:#}");
    assert!(!one_row["assumptions"].as_array().unwrap().is_empty());

    let average = "SELECT AVG(price) AS price FROM ${ref(\"daily\")}";
    let document = folder.report(Command::Check, 0, &[&[average], &from[..]].concat());
    assert!(
        document["cautions"][0].to_string().contains("sum(paid)"),
        "{document:#}"
    );

    let mine = "SELECT order_id, qty, paid FROM ${self()}";
    let document = folder.report(
        Command::Types,
        0,
        &[
            &[
                mine,
                "--self-table",
                "items",
                "--schema-snapshot",
                "columns.csv",
            ],
            &from[..],
        ]
        .concat(),
    );
    assert_eq!(document["columns"][1]["type"], "INT64", "{document:#}");
    assert_eq!(document["findings"], json!([]));

    folder.refused(&[
        "check",
        "SELECT 1 FROM ${ref(\"secret\")}",
        "--project",
        ".",
    ]);
    folder.refused(&["types", "SELECT ${secret.x} FROM t", "--project", "."]);
    for grain in ["secret=order_id", "items=secret"] {
        let args = ["check", DOUBLED, "--project", ".", "--assume-grain", grain];
        assert!(folder.refused(&args).contains("--assume-grain"));
    }
    for option in [
        "--assume-grain=items=order_id",
        "--docs=.",
        "--self-table=items",
    ] {
        let text = folder.refused(&["check", "SELECT 1", option]);
        assert!(text.contains("--project"), "{text}");
    }
}

#[test]
fn snapshot_check_compares_the_deployed_tables_with_the_project() {
    let folder = project("drift");
    let document = folder.report(
        Command::SnapshotCheck,
        3,
        &[
            "columns.csv",
            "--project",
            ".",
            "--fail-on",
            "drift",
            "--fail-on",
            "missing",
        ],
    );
    let deployed = &document["deployed"];
    assert_eq!(deployed["differing"], 1, "{document:#}");
    let tables = deployed["tables"].as_array().unwrap();
    let of = |name: &str| tables.iter().find(|t| t["table"] == name).unwrap();
    let items = of("acme.shop.items");
    assert_eq!(items["state"], "differs");
    assert_eq!(
        items["possible_renames"],
        json!([{"deployed": "sold", "project": "sold_on"}])
    );
    assert_eq!(items["type_differences"][0]["deployed"], "FLOAT64");
    assert_eq!(of("acme.shop.daily")["state"], "not_in_snapshot");
    let gates = codes(&document["gates"], "gate");
    assert_eq!(gates, ["drift", "missing"]);
    let text = folder.refused(&["snapshot-check", "columns.csv", "--fail-on", "drift"]);
    assert!(text.contains("--project"), "{text}");
}

#[test]
fn project_checks_take_one_check_and_can_fail_on_findings() {
    let folder = project("project-checks");
    let all = folder.report(Command::ProjectChecks, 0, &["."]);
    let found = codes(&all["findings"], "check");
    for check in ["ratio_reaggregated", "loader_diagnostics"] {
        assert!(found.contains(&check.into()), "{check}: {all:#}");
    }
    assert!(!found.contains(&"time_zone_default".into()));
    assert!(all.get("gates").is_none());

    let one = |check: &str, code: i32| {
        let args = [".", "--check", check, "--fail-on", "findings"];
        folder.report(Command::ProjectChecks, code, &args)
    };
    let zones = one("time_zone_default", 3);
    assert_eq!(zones["findings"][0]["table"], "acme.shop.monthly");
    assert_eq!(zones["gates"][0]["passed"], false);
    let broken = one("loader_diagnostics", 3);
    assert_eq!(broken["findings"][0]["file"], "definitions/broken.sqlx");
    assert!(!broken.to_string().contains("secret"), "{broken:#}");
    assert_eq!(one("defined_twice", 0)["gates"][0]["passed"], true);
    let text = folder.refused(&["project-checks", ".", "--check", "secret"]);
    assert!(text.contains("loader_diagnostics"), "{text}");
}

#[test]
fn query_cost_prices_one_query_from_saved_files() {
    let folder = Folder::new("query-cost");
    let write = |name: &str, text: &str| fs::write(folder.0.join(name), text).unwrap();
    const TIB: u64 = 1 << 40;
    write(
        "sizes.csv",
        &format!(
            "table_schema,table_name,table_type,total_logical_bytes\n\
             shop,orders,BASE TABLE,{}\nshop,live,VIEW,0\n",
            2 * TIB
        ),
    );
    write(
        "partitions.csv",
        &format!(
            "table_schema,table_name,partition_id,total_logical_bytes\n\
             shop,orders,20260101,{TIB}\nshop,orders,20260102,{TIB}\n"
        ),
    );
    let cost = |code, args: &[&str]| folder.report(Command::QueryCost, code, args);
    let whole = "SELECT id FROM shop.orders";
    let sizes = ["--stats", "sizes.csv", "--usd-per-tb", "5"];
    let plain = cost(0, &[&[whole][..], &sizes].concat());
    assert_eq!(plain["bytes"]["value"], 2 * TIB);
    assert_eq!(plain["money"]["value"], 10.0);
    assert!(plain["slot_ms"]["missing"].is_string());

    // the schema says how the table is partitioned
    let day = "SELECT id FROM shop.orders WHERE ts = TIMESTAMP '2026-01-01'";
    let parts = [&[day][..], &sizes, &["--stats", "partitions.csv"]].concat();
    assert_eq!(cost(0, &parts)["bytes"]["value"], 2 * TIB);
    let pruned = [&parts[..], &["--schema", "schema.sql"]].concat();
    let document = cost(0, &pruned);
    assert_eq!(document["bytes"]["value"], TIB, "{document:#}");
    assert_eq!(document["reads"][0]["partitions"]["matched"], 1);

    // so does a project, whose tables ref() names
    fs::create_dir_all(folder.0.join("p/definitions")).unwrap();
    write("p/workflow_settings.yaml", "defaultDataset: shop\n");
    write(
        "p/definitions/orders.sqlx",
        "config { type: \"table\", bigquery: { partitionBy: \"DATE(ts)\" } }\n\
         SELECT 1 AS id, CURRENT_TIMESTAMP() AS ts",
    );
    let drafted = day.replace("shop.orders", "${ref(\"orders\")}");
    let project = [&[drafted.as_str()][..], &parts[1..], &["--project", "p"]].concat();
    assert_eq!(cost(0, &project)["bytes"]["value"], TIB);
    let mine = [
        &["SELECT 1 FROM ${self()}"][..],
        &sizes,
        &["--project", "p"],
    ]
    .concat();
    folder.refused(&[&["query-cost"], &mine[..]].concat());
    let named = cost(0, &[&mine[..], &["--self-table", "orders"]].concat());
    assert_eq!(named["bytes"]["value"], 2 * TIB);

    // a view has no size of its own, and an unknown size fails the gate
    let live = ["SELECT * FROM shop.live", "--stats", "sizes.csv"];
    let unknown = cost(3, &[&live[..], &["--max-bytes", "10"]].concat());
    assert!(unknown["bytes"]["missing"]
        .as_str()
        .unwrap()
        .contains("shop.live"));
    let most = (2 * TIB).to_string();
    let gate = |code, most: &str| {
        let args = [&[whole][..], &sizes, &["--max-bytes", most]].concat();
        cost(code, &args)["gates"][0]["passed"].clone()
    };
    assert_eq!(gate(0, &most), true);
    assert_eq!(gate(3, "10"), false);

    // the hash is the key of a dry-run file, which wins over the statistics
    let hash = plain["sql_hash"].as_str().unwrap();
    write("dry.json", &json!({ hash: 1234 }).to_string());
    let measured = cost(0, &[whole, "--dry-run-bytes", "dry.json"]);
    assert_eq!(measured["bytes"]["value"], 1234);
    assert_eq!(measured["bytes"]["source"], "dry_run");

    // the rates of kumosql.yaml count
    write("kumosql.yaml", "cost_rates: { usd_per_tb: 3 }\n");
    let configured = cost(0, &[whole, "--stats", "sizes.csv"]);
    assert_eq!(configured["money"]["value"], 6.0);

    let text = folder.refused(&["query-cost", "SELECT 1"]);
    assert!(text.contains("--stats"), "{text}");
    folder.refused(&["query-cost", "SELECT secret FROM", "--stats", "sizes.csv"]);
    let text = folder.refused(&[&["query-cost"], &live[..], &["--self-table", "secret"]].concat());
    assert!(text.contains("--self-table needs --project"), "{text}");
}

#[test]
fn a_query_that_cannot_be_parsed_is_placed_but_not_quoted() {
    let folder = Folder::new("place");
    let bad = "SELECT id,\n  secret +\nFROM t";
    let good = "SELECT 1";
    for args in [
        &["check", bad][..],
        &["types", bad],
        &["sql-complexity", bad],
        &["simplify-fd", bad],
        &["prove", bad, good],
        &["prove", good, bad],
        &["difference", good, bad],
        &["query-containment", good, bad],
    ] {
        let text = folder.refused(args);
        assert!(text.contains("line 3"), "{args:?}: {text}");
    }
    let text = folder.refused(&["prove", good, bad]);
    assert!(text.contains("RIGHT"), "{text}");
    // these two answer that the query cannot be judged
    for command in [Command::Ties, Command::SqlValidate] {
        let text = folder.report(command, 0, &[bad]).to_string();
        assert!(text.contains("line 3"), "{text}");
        assert!(!text.contains("secret"), "{text}");
    }
}

#[test]
fn bad_files_are_named_without_their_text() {
    let folder = Folder::new("bad");
    fs::write(folder.0.join("odd.csv"), "secret_header,other\n1,2\n").unwrap();
    fs::write(folder.0.join("odd.sql"), "SELECT secret FROM t;\n").unwrap();
    let text = folder.refused(&["snapshot-check", "odd.csv"]);
    assert!(text.contains("odd.csv"), "{text}");
    let text = folder.refused(&["types", "SELECT 1", "--functions", "odd.sql"]);
    assert!(text.contains("odd.sql"), "{text}");
    let text = folder.refused(&["types", "SELECT 1", "--complete-schema"]);
    assert!(text.contains("--schema"), "{text}");
    folder.refused(&["types", "SELECT secret FROM"]);
    folder.refused(&["check", "SELECT 1", "--schema", "nowhere.sql"]);
}
