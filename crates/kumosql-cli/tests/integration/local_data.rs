//! The checks that read rows (`data-profile`, `key-check`, `reconcile`, `rules-check`,
//! `compare-outputs`, `audit-columns`) through the real binary, over data files of their own, and
//! `profile-sql`, whose results `data-profile` reads back.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Output};

use kumosql_cli::Command;
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const OLD: &str = "id,region,amount,loaded_at\n\
    1,EU,10.5,2026-01-01 00:00:00\n\
    2,US,20.0,2026-01-01 00:00:00\n\
    3,US,30.0,2026-01-01 00:00:00\n\
    4,,40.0,2026-01-01 00:00:00\n";
/// Row 2 differs in amount, row 3 is gone, row 5 is new and every load time moved.
const NEW: &str = r#"[
    {"order_id": 1, "region": "EU", "amount": 10.5, "loaded_at": "2026-01-02 00:00:00"},
    {"order_id": 2, "region": "US", "amount": 21.0, "loaded_at": "2026-01-02 00:00:00"},
    {"order_id": 4, "region": null, "amount": 40.0, "loaded_at": "2026-01-02 00:00:00"},
    {"order_id": 5, "region": "EU", "amount": 50.0, "loaded_at": "2026-01-02 00:00:00"}
]"#;
const RULES: &str = "\
- name: repriced
  predicate: l.region = 'US' AND l.amount IS DISTINCT FROM r.amount AND r.order_id IS NOT NULL
  verified_at: 2026-01-01
  verified_count: 1
- name: dropped
  predicate: r.order_id IS NULL
  verified_at: 2026-01-01
";

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Folder {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-local-data")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let folder = Folder(dir);
        folder.write("old.csv", OLD);
        folder.write("new.json", NEW);
        folder.write("rules.yml", RULES);
        folder
    }

    fn write(&self, name: &str, text: &str) {
        fs::write(self.0.join(name), text).unwrap();
    }

    fn spawn(&self, args: &[&str]) -> Output {
        Process::new(BIN)
            .current_dir(&self.0)
            .args(args)
            .args(["--offline", "--no-config"])
            // a mistake in the test must not reach the user's own data folder
            .env("KUMOSQL_HOME", self.0.join("home"))
            .output()
            .unwrap()
    }

    fn document(&self, command: Command, args: &[&str], code: i32) -> Value {
        let out = self.spawn(args);
        let document: Value = serde_json::from_slice(&out.stdout).unwrap();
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

    fn ok(&self, command: Command, args: &[&str]) -> Value {
        self.document(command, args, 0)
    }

    fn refused(&self, args: &[&str]) -> String {
        let out = self.spawn(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let document: Value = serde_json::from_slice(&out.stdout).unwrap();
        document["error"]["message"].as_str().unwrap().to_string()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn profile_sql_writes_the_queries_of_a_profile() {
    let folder = Folder::new("profile-sql");
    folder.write(
        "schema.sql",
        "CREATE TABLE `acme.Shop.Orders` (id INT64, region STRING, amount NUMERIC, tags ARRAY<STRING>);
         CREATE TABLE `acme.Shop.Lines` (id INT64);",
    );
    let from = ["--schema", "schema.sql"];
    let write = |args: &[&str]| {
        let args = [&["profile-sql"], args, &from].concat();
        folder.ok(Command::ProfileSql, &args)
    };
    let both = write(&["acme.Shop.Orders", "acme.Shop.Lines"]);
    assert_eq!(both["executed"], false);
    assert_eq!(both["tables"].as_array().unwrap().len(), 2);
    let orders = &both["tables"][0];
    assert_eq!(orders["columns"][4]["name"], "tags[]");
    assert_eq!(orders["columns"][4]["unit"], "elements");
    let sql = |table: &Value| {
        let queries = table["queries"].as_array().unwrap();
        let texts: Vec<_> = queries.iter().map(|q| q["sql"].as_str().unwrap()).collect();
        texts.join("\n")
    };
    let text = sql(orders);
    // BigQuery table names are case-sensitive
    assert!(text.contains("FROM `acme.Shop.Orders`"), "{text}");
    assert!(text.contains("COUNT(DISTINCT k0) AS c0_d"), "{text}");
    assert!(text.contains("kumo_col"), "{text}");

    let narrow = write(&[
        "acme.Shop.Orders",
        "--column",
        "id,region,amount",
        "--exclude",
        "amount",
        "--sample-percent",
        "5",
        "--where",
        "amount > 3",
        "--no-values",
        "--approximate",
    ]);
    let table = &narrow["tables"][0];
    assert_eq!(table["columns"].as_array().unwrap().len(), 2);
    let text = sql(table);
    for part in [
        "TABLESAMPLE SYSTEM (5 PERCENT)",
        "WHERE (amount > 3)",
        "APPROX_COUNT_DISTINCT",
    ] {
        assert!(text.contains(part), "{text}");
    }
    assert!(
        !text.contains("kumo_col") && !text.contains("c1_min,"),
        "{text}"
    );
    let few = write(&[
        "acme.Shop.Orders",
        "--top-values",
        "0",
        "--max-columns",
        "1",
    ]);
    let table = &few["tables"][0];
    assert_eq!(table["queries"].as_array().unwrap().len(), 1);
    assert_eq!(table["skipped"][0]["reason"], "over_column_limit");

    let refused = |args: &[&str]| folder.refused(&[&["profile-sql"], args].concat());
    assert!(refused(&["secret", "--schema", "schema.sql"]).contains("schema.sql"));
    assert!(refused(&["acme.Shop.Orders"]).contains("--schema"));
    for more in [["--column", "secret"], ["--where", "secret IN (SELECT 1)"]] {
        let text = refused(&[&["acme.Shop.Orders"], &from[..], &more].concat());
        assert!(!text.contains("secret"), "{text}");
    }

    // the other queries written for a warehouse spell the table the same way
    let keys = ["key-check-sql", "acme.Shop.Orders", "--key", "id"];
    let keys = folder.ok(Command::KeyCheckSql, &[&keys[..], &from].concat());
    assert_eq!(keys["table"]["source"], "`acme.Shop.Orders`");
}

/// The rows of a printed query, from the built-in evaluator, as `bq query --format=json` writes
/// them: every value is text.
fn returned(folder: &Folder, sql: &str, file: &str) {
    let tables = [
        "--table",
        "shop.old=old.csv",
        "--table",
        "shop.new=new.json",
    ];
    let result = folder.ok(Command::Eval, &[&["eval", sql][..], &tables].concat());
    let names: Vec<&str> = result["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    let text = |value: &Value| match value {
        Value::Null | Value::String(_) => value.clone(),
        other => json!(other.to_string()),
    };
    let rows: Vec<Value> = result["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            let cells = row.as_array().unwrap().iter().map(text);
            names
                .iter()
                .map(|n| n.to_string())
                .zip(cells)
                .collect::<serde_json::Map<_, _>>()
                .into()
        })
        .collect();
    folder.write(file, &Value::from(rows).to_string());
}

const SHOP: &str =
    "CREATE TABLE shop.old (id INT64, region STRING, amount FLOAT64, loaded_at STRING);
    CREATE TABLE shop.new (order_id INT64, region STRING, amount FLOAT64, loaded_at STRING);";

#[test]
fn a_check_reads_what_the_warehouse_returned_for_its_query() {
    let folder = Folder::new("results");
    folder.write("shop.sql", SHOP);
    let schema = ["--schema", "shop.sql"];
    let local = [
        "--table",
        "shop.old=old.csv",
        "--table",
        "shop.new=new.json",
    ];
    let same = |command: Command, args: &[&str], results: &[&str]| {
        let here = folder.ok(command, &[args, &local].concat());
        let mut there = folder.ok(command, &[args, &schema, results].concat());
        assert_eq!(there["dialect"], "bigquery");
        assert_eq!(there["files"], json!([]));
        for key in ["dialect", "files"] {
            there[key] = here[key].clone();
        }
        assert_eq!(there, here);
    };

    let keys = ["--key", "region", "--join", "shop.new", "--include-samples"];
    let split = ["--split", "left:id"];
    let args = [&["key-check-sql", "shop.old"][..], &keys, &split, &schema].concat();
    let sql = folder.ok(Command::KeyCheckSql, &args);
    returned(&folder, sql["sql"].as_str().unwrap(), "keys.json");
    returned(&folder, sql["join_sql"].as_str().unwrap(), "split.json");
    let check = [&["key-check", "shop.old"][..], &keys, &split].concat();
    // the files are told apart by their columns, not by their order
    let results = ["--results", "split.json", "--results", "keys.json"];
    same(Command::KeyCheck, &check, &results);

    let sides = [
        "--left",
        "shop.old",
        "--right",
        "shop.new",
        "--key",
        "id=order_id",
    ];
    let rules = ["--rules", "rules.yml", "--standalone", "--include-samples"];
    let args = [&["reconcile-sql"][..], &sides, &rules, &schema].concat();
    let sql = folder.ok(Command::ReconcileSql, &args);
    returned(&folder, sql["sql"].as_str().unwrap(), "compared.json");
    let results = ["--results", "compared.json"];
    let check = [&["reconcile"][..], &sides, &["--rules", "rules.yml"]].concat();
    same(Command::Reconcile, &check, &results);
    let check = [&["rules-check", "rules.yml"][..], &sides].concat();
    same(Command::RulesCheck, &check, &results);
    // a gate reads the saved rows too
    let gate = ["--fail-on", "unexplained"];
    let args = [&["reconcile"][..], &sides, &schema, &results, &gate].concat();
    let text = folder.refused(&args);
    assert!(text.starts_with("--results: no file holds"), "{text}");
    let args = [&args[..], &["--rules", "rules.yml"]].concat();
    folder.document(Command::Reconcile, &args, 3);

    // rows asked for with other options, or not of the query at all
    let key = ["key-check", "shop.old", "--key", "id"];
    folder.write("none.json", "[]");
    folder.write("secret.json", r#"[{"secret": 1}]"#);
    for file in ["split.json", "compared.json", "none.json", "secret.json"] {
        let args = [&key[..], &schema, &["--results", file]].concat();
        let text = folder.refused(&args);
        assert!(text.contains("no file holds the rows of query 1"), "{text}");
        assert!(!text.contains("secret"), "{text}");
    }
    let args = [&key[..], &["--results", "keys.json"]].concat();
    assert!(folder.refused(&args).contains("--schema"));
}

#[test]
fn a_profile_is_built_from_what_the_warehouse_returned() {
    let folder = Folder::new("profile-results");
    folder.write("shop.sql", SHOP);
    let from = ["shop.old", "--column", "id,region", "--schema", "shop.sql"];
    let sql = folder.ok(Command::ProfileSql, &[&["profile-sql"], &from[..]].concat());
    assert_eq!(sql["tables"][0]["queries"].as_array().unwrap().len(), 2);
    let figures = "rows_total,c0_n,c0_d,c0_min,c0_max,c0_mean,c0_sd,c0_p25,c0_med,c0_p75,\
        c1_n,c1_d,c1_min,c1_max,c1_minlen,c1_maxlen,c1_meanlen\n\
        4,4,4,1,4,2.5,1.29,1,2,3,3,2,007,US,2,3,2.3\n";
    let common = "kumo_col,kumo_v,kumo_n\n1,007,1\n1,US,2\n0,1,1\n0,2,1\n0,3,1\n0,4,1\n";
    let results = folder.0.join("results");
    fs::create_dir_all(&results).unwrap();
    folder.write("results/a.csv", figures);
    folder.write("results/b.csv", common);
    let read = [&["data-profile"], &from[..], &["--results", "results"]].concat();
    let document = folder.ok(Command::DataProfile, &read);
    let profile = &document["profiles"][0];
    assert_eq!(profile["table"], "shop.old");
    assert_eq!(profile["dialect"], "bigquery");
    assert_eq!(profile["row_count"], 4);
    let region = &profile["columns"][1];
    assert_eq!(region["null_count"], 1);
    // a text stays a text, and the most common value comes first in any order of the rows
    assert_eq!(region["min"], "007");
    assert_eq!(region["values"], json!(["007", "US"]));
    assert_eq!(region["top_values"][0]["value"], "US");
    assert_eq!(document["key_candidates"][0]["columns"], json!(["id"]));
    let approximate = [&read[..], &["--approximate"]].concat();
    let counted = folder.ok(Command::DataProfile, &approximate);
    assert_eq!(counted["profiles"][0]["approximate_distinct"], true);

    // `bq query` stops at 100 rows, and a list that was cut off is not every value
    folder.write("results/b.csv", "kumo_col,kumo_v,kumo_n\n0,1,1\n0,2,1\n");
    assert!(folder.refused(&read).contains("--max_rows"));
    folder.write("results/b.csv", common);
    folder.write("results/c.csv", "x\n1\n");
    assert!(folder.refused(&read).contains("c.csv"));
    let two = [&read[..], &["shop.new"]].concat();
    assert!(folder.refused(&two).contains("one table at a time"));
}

#[test]
fn a_profile_feeds_containment_and_is_saved_only_on_request() {
    let folder = Folder::new("profile");
    let command = ["data-profile", "old.csv", "shop.regions=regions.tsv"];
    folder.write("regions.tsv", "code\tname\nEU\tEurope\nUS\tUnited States\n");
    let document = folder.ok(Command::DataProfile, &command);
    let old = &document["profiles"][0];
    assert_eq!(old["table"], "old");
    assert_eq!(old["row_count"], 4);
    let region = &old["columns"][1];
    assert_eq!(region["null_count"], 1);
    assert_eq!(region["values"], json!(["EU", "US"]));
    assert_eq!(document["profiles"][1]["table"], "shop.regions");
    let candidates = document["key_candidates"].as_array().unwrap();
    assert!(
        candidates
            .iter()
            .any(|key| key["table"] == "old" && key["columns"] == json!(["id"])),
        "{document:#}"
    );
    assert!(document.get("saved").is_none());
    assert!(!folder.0.join("home").exists());

    // the printed document is what containment reads
    folder.write("profiles.json", &document.to_string());
    let contained = folder.ok(
        Command::Containment,
        &[
            "containment",
            "profiles.json",
            "old.region",
            "shop.regions.code",
        ],
    );
    assert_eq!(contained["status"], "contained");

    let quiet = folder.ok(
        Command::DataProfile,
        &[
            "data-profile",
            "old.csv",
            "--no-values",
            "--where",
            "amount > 15",
            "--column",
            "id,region",
            "--markdown",
            "--save",
            "--profiles",
            "kept",
        ],
    );
    assert_eq!(quiet["profiles"][0]["row_count"], 3);
    assert_eq!(quiet["profiles"][0]["columns"].as_array().unwrap().len(), 2);
    assert!(!quiet.to_string().contains("US"), "{quiet:#}");
    assert!(quiet["markdown"].as_str().unwrap().contains("old"));
    assert_eq!(quiet["saved"][0]["table"], "old");
    assert!(folder.0.join("kept/old.json").is_file());
    // the saved file is a profile too
    folder.ok(
        Command::Containment,
        &["containment", "kept", "old.id", "old.region"],
    );
}

#[test]
fn a_key_check_counts_duplicates_nulls_and_fan_out() {
    let folder = Folder::new("key");
    folder.write("lines.csv", "order_id,sku\n1,a\n1,b\n2,a\n9,c\n");
    let unique = folder.ok(Command::KeyCheck, &["key-check", "old.csv", "--key", "id"]);
    assert_eq!(unique["ok"], true);
    assert_eq!(
        unique["files"],
        json!([{"table": "old", "file": "old.csv"}])
    );

    let fans = folder.document(
        Command::KeyCheck,
        &[
            "key-check",
            "old.csv",
            "--key",
            "id",
            "--join",
            "lines.csv",
            "--on",
            "id=order_id",
            "--fail-on",
            "problems",
        ],
        3,
    );
    assert_eq!(fans["problems"], json!(["join_fans_out"]));
    assert_eq!(fans["join"]["fan_out"]["added_rows"], 1);
    assert_eq!(fans["gates"][0]["passed"], false);

    let split = |by: &str| {
        let join = ["--key", "id", "--join", "lines.csv", "--on", "id=order_id"];
        let args = [&["key-check", "old.csv"], &join[..], &["--split", by]].concat();
        folder.ok(Command::KeyCheck, &args)["join"]["split"].take()
    };
    // 3 (US) and 4 (no region) have no line, and line 9 has no order
    let left = split("left:region");
    assert_eq!(left["side"], "left");
    assert_eq!(left["column"], "region");
    let mut regions: Vec<&Value> = left["unmatched"].as_array().unwrap().iter().collect();
    regions.sort_by_key(|row| row["value"].to_string());
    assert_eq!(regions[0]["value"], "US", "{left:#}");
    assert_eq!(regions[0]["rows"], 2);
    assert_eq!(regions[0]["unmatched"], 1);
    assert_eq!(regions[1]["value"], Value::Null);
    let right = json!([{"value": "c", "rows": 1, "unmatched": 1}]);
    assert_eq!(split("right:sku")["unmatched"], right);
    let join = ["key-check", "old.csv", "--key", "id", "--join", "lines.csv"];
    for by in ["left:secret", "middle:region", "region"] {
        let on = ["--on", "id=order_id", "--split", by];
        let message = folder.refused(&[&join[..], &on].concat());
        assert!(message.contains("--split"), "{message}");
        assert!(!message.contains("secret"), "{message}");
    }

    let region = folder.ok(
        Command::KeyCheck,
        &["key-check", "old.csv", "--key", "region"],
    );
    assert_eq!(region["problems"], json!(["duplicate_keys", "null_keys"]));
    assert!(
        !region.to_string().contains("\"US\""),
        "a key value is data: {region:#}"
    );
    let shown = folder.ok(
        Command::KeyCheck,
        &[
            "key-check",
            "old.csv",
            "--key",
            "region",
            "--include-samples",
        ],
    );
    assert_eq!(
        shown["duplicates"]["largest_groups"][0]["key"]["region"],
        "US"
    );
}

#[test]
fn a_reconciliation_sorts_every_row() {
    let folder = Folder::new("reconcile");
    let sides = [
        "--left",
        "old.csv",
        "--right",
        "new.json",
        "--key",
        "id=order_id",
        "--ignore",
        "loaded_at",
    ];
    let run = |extra: &[&str], code: i32| {
        let mut args = vec!["reconcile"];
        args.extend(sides);
        args.extend(extra);
        folder.document(Command::Reconcile, &args, code)
    };
    let plain = run(&["--fail-on", "unexplained"], 3);
    assert_eq!(plain["matched_rows"], 2, "{plain:#}");
    assert_eq!(
        plain["unexplained_by_kind"],
        json!({"only_left": 1, "only_right": 1, "value_mismatch": 1})
    );
    assert_eq!(plain["column_mismatches"], json!({"amount": 1}));
    assert_eq!(plain["samples"], Value::Null);

    let ruled = run(&["--rules", "rules.yml", "--include-samples"], 0);
    assert_eq!(ruled["explained_rows"], 2);
    assert_eq!(ruled["unexplained_rows"], 1);
    assert_eq!(ruled["samples"]["only_right"].as_array().unwrap().len(), 1);

    // a tolerance absorbs the price change
    let loose = run(&["--tolerance", "amount=1"], 0);
    assert_eq!(loose["matched_rows"], 3);

    // the printed document is what the MCP tool summarizes
    fs::create_dir_all(folder.0.join("project/definitions")).unwrap();
    folder.write("project/workflow_settings.yaml", "");
    folder.write("arguments.json", &json!({"result": ruled}).to_string());
    let summary = folder.ok(
        Command::McpCall,
        &[
            "mcp",
            "call",
            "project",
            "reconcile_summary",
            "--arguments",
            "arguments.json",
        ],
    );
    assert_eq!(summary["result"]["is_error"], Value::Null, "{summary:#}");
    assert!(summary.to_string().contains("unexplained"), "{summary:#}");
}

#[test]
fn queries_and_a_crosswalk_can_shape_the_sides() {
    let folder = Folder::new("shape");
    folder.write(
        "map.json",
        r#"[{"left": "before", "right": "after", "columns": [["id", "order_id"], ["total", "amount"]]}]"#,
    );
    folder.write(
        "left.sql",
        "SELECT id, amount AS total FROM before WHERE id <> 3",
    );
    let document = folder.ok(
        Command::Reconcile,
        &[
            "reconcile",
            "--table",
            "before=old.csv",
            "--table",
            "after=new.json",
            "--left",
            "left.sql",
            "--right",
            "SELECT order_id AS id, amount AS total FROM after WHERE order_id <> 5",
            "--key",
            "id",
        ],
    );
    assert_eq!(document["matched_rows"], 2, "{document:#}");
    assert_eq!(document["unexplained_rows"], 1);
    let mapped = folder.ok(
        Command::Reconcile,
        &[
            "reconcile",
            "--table",
            "before=old.csv",
            "--table",
            "after=new.json",
            "--left",
            "before",
            "--right",
            "after",
            "--key",
            "id",
            "--map",
            "map.json",
            "--ignore",
            "loaded_at",
        ],
    );
    assert_eq!(mapped["keys_both"], 3, "{mapped:#}");
}

#[test]
fn a_rule_that_stopped_explaining_is_flagged() {
    let folder = Folder::new("rules");
    let args = [
        "rules-check",
        "rules.yml",
        "--left",
        "old.csv",
        "--right",
        "new.json",
        "--key",
        "id=order_id",
        "--ignore",
        "loaded_at",
    ];
    let fresh = folder.ok(Command::RulesCheck, &args);
    assert_eq!(fresh["summary"]["ok"], 2, "{fresh:#}");
    folder.write("old.csv", &OLD.replace("20.0", "21.0"));
    let mut gated = args.to_vec();
    gated.extend(["--fail-on", "flagged"]);
    let stale = folder.document(Command::RulesCheck, &gated, 3);
    assert_eq!(stale["rules"][0]["flags"], json!(["no_longer_explains"]));
}

#[test]
fn saved_fingerprints_say_which_tables_match() {
    let folder = Folder::new("outputs");
    let rows = |loaded: &str, amount: &str| {
        format!(
            "model,column_name,row_count,checksum\n\
             orders,*,4,{loaded}{amount}\norders,amount,4,{amount}\norders,loaded_at,4,{loaded}\n\
             regions,*,2,7\nregions,code,2,7\n"
        )
    };
    folder.write("first.csv", &rows("1", "5"));
    folder.write("before.csv", &rows("2", "5"));
    folder.write("after.csv", &rows("3", "5"));
    let document = folder.document(
        Command::CompareOutputs,
        &[
            "compare-outputs",
            "--before",
            "before.csv",
            "--after",
            "after.csv",
            "--previous",
            "first.csv",
            "--fail-on",
            "difference",
        ],
        3,
    );
    assert_eq!(document["counts"], json!({"match": 1, "mismatch": 1}));
    assert_eq!(
        document["models"][0]["mismatched_columns"],
        json!(["loaded_at"])
    );
    let audit = &document["audit_columns"][0];
    assert_eq!(audit["column"], "loaded_at");
    assert_eq!(audit["confidence"], "high", "three runs agree");
    assert_eq!(audit["suggested"], "--ignore-column loaded_at");

    // the rows of compare_sql, as `bq query --format=json` prints them
    folder.write(
        "compared.json",
        r#"[{"model": "orders", "column_name": "*", "before_rows": "4", "after_rows": "4",
             "before_checksum": "9", "after_checksum": "9", "matches": "true"}]"#,
    );
    let same = folder.ok(
        Command::CompareOutputs,
        &["compare-outputs", "compared.json"],
    );
    assert_eq!(same["matches"], true);
    assert!(folder
        .refused(&["compare-outputs", "old.csv"])
        .contains("compare_sql"));
}

#[test]
fn load_times_are_proposed_from_snapshots() {
    let folder = Folder::new("audit");
    folder.write("mid.csv", &OLD.replace("2026-01-01", "2026-01-02"));
    folder.write("new.csv", &OLD.replace("2026-01-01", "2026-01-03"));
    let command = [
        "audit-columns",
        "old.csv",
        "mid.csv",
        "new.csv",
        "--key",
        "id",
    ];
    let document = folder.ok(Command::AuditColumns, &command);
    assert_eq!(document["audit_columns"][0]["column"], "loaded_at");
    assert_eq!(document["audit_columns"][0]["confidence"], "high");
    let same = folder.ok(
        Command::AuditColumns,
        &["audit-columns", "old.csv", "old.csv", "--key", "id"],
    );
    assert_eq!(same["audit_columns"], json!([]));
    assert!(same["note"].is_string());
}

/// A message names files and flags, never a value: the first line of a file with no header is
/// data.
#[test]
fn a_refusal_names_no_value() {
    let folder = Folder::new("refused");
    folder.write("bare.csv", "secret@example.com,1\nother@example.com,2\n");
    folder.write("bad.json", "[1, \"secret\"]");
    let refused = [
        folder.refused(&["key-check", "bare.csv", "--key", "id"]),
        folder.refused(&["key-check", "missing.csv", "--key", "id"]),
        folder.refused(&["key-check", "orders", "--key", "id"]),
        folder.refused(&["data-profile", "bad.json"]),
        folder.refused(&["data-profile", "bare.csv", "--column", "id"]),
        folder.refused(&[
            "key-check",
            "SELECT CAST(region AS INT64) AS id FROM t",
            "--table",
            "t=old.csv",
            "--key",
            "id",
        ]),
        folder.refused(&[
            "reconcile",
            "--left",
            "bare.csv",
            "--right",
            "old.csv",
            "--key",
            "id",
        ]),
        folder.refused(&[
            "reconcile",
            "--left",
            "old.csv",
            "--right",
            "new.json",
            "--key",
            "id",
            "--data-dir",
            "home",
            "--map",
            "map.json",
        ]),
        folder.refused(&["data-profile", "old.csv", "--duckdb", "missing.duckdb"]),
    ];
    for message in refused {
        for hidden in ["secret", "other@", "'EU'", "\"EU\"", "region"] {
            assert!(!message.contains(hidden), "{message}");
        }
    }
}

#[test]
fn fingerprint_sql_leaves_out_models_and_columns() {
    let folder = Folder::new("scope");
    fs::create_dir_all(folder.0.join("project/definitions")).unwrap();
    folder.write(
        "project/workflow_settings.yaml",
        "defaultProject: shop\ndefaultDataset: core\n",
    );
    for name in ["orders", "returns"] {
        folder.write(
            &format!("project/definitions/{name}.sqlx"),
            "config { type: \"table\" }\nSELECT id, loaded_at FROM `shop.raw.events`\n",
        );
    }
    let project = [
        "fingerprint-sql",
        "--project",
        "project",
        "--before-dataset",
        "old",
        "--after-dataset",
        "new",
        "--ignore-column",
        "loaded_at",
        "--model",
    ];
    let mut one = project.to_vec();
    one.push("orders");
    let document = folder.ok(Command::FingerprintSql, &one);
    let tables = document["tables"].as_array().unwrap();
    assert_eq!(tables.len(), 1, "{document:#}");
    assert_eq!(tables[0]["columns"], json!(["id"]));
    assert_eq!(tables[0]["ignored"], json!(["loaded_at"]));
    let mut unknown = project.to_vec();
    unknown.push("nothing");
    assert!(folder.refused(&unknown).contains("--model"));

    let pair = ["fingerprint-sql", "--before", "a.t", "--after", "b.t"];
    let mut scoped = pair.to_vec();
    scoped.extend(["--column", "id", "--column", "loaded_at"]);
    scoped.extend(["--ignore-column", "LOADED_AT"]);
    let document = folder.ok(Command::FingerprintSql, &scoped);
    assert_eq!(document["tables"][0]["ignored"], json!(["loaded_at"]));
    let sql = document["tables"][0]["compare_sql"].as_str().unwrap();
    assert!(!sql.contains("loaded_at"), "{sql}");
    let mut blind = pair.to_vec();
    blind.extend(["--ignore-column", "loaded_at"]);
    assert!(folder.refused(&blind).contains("--schema"));
}
