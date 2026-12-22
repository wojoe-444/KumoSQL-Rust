//! Parts of an answer that the engine has and the command says too, through the binary: the tables
//! and fields a schema change touches, the places of tables before and after a change, and why
//! something was not read, run or rewritten.

use kumosql_cli::Command;
use serde_json::{json, Value};

use crate::job_procedures::Folder;

fn find<'a>(rows: &'a Value, key: &str, value: &str) -> &'a Value {
    rows.as_array()
        .unwrap()
        .iter()
        .find(|row| row[key] == value)
        .unwrap_or_else(|| panic!("no {key} {value}: {rows:#}"))
}

#[test]
fn a_schema_change_names_tables_fields_and_renames() {
    let folder = Folder::new("schema-change-all");
    folder.write(
        "definitions/gone.sqlx",
        "config { type: \"declaration\", schema: \"raw\", name: \"gone\" }\n",
    );
    folder.write(
        "definitions/of_gone.sqlx",
        "config { type: \"table\" }\nselect x from ${ref(\"raw\", \"gone\")}\n",
    );
    folder.write(
        "definitions/of_orders.sqlx",
        "config { type: \"table\" }\nselect id, note from ${ref(\"raw\", \"orders\")}\n",
    );
    let field = |name: &str, ty: &str| json!({"name": name, "type": ty});
    let place = |zip: &str| {
        json!({"name": "place", "type": "RECORD",
            "fields": [field("city", "STRING"), field("zip", zip)]})
    };
    let before = json!({"tables": {
        "raw.orders": {"fields": [field("id", "INT64"), field("note", "STRING"), place("STRING")]},
        "raw.gone": {"fields": [field("x", "INT64")]},
    }});
    let after = json!({"tables": {
        "raw.orders": {"fields": [field("id", "INT64"), field("remark", "STRING"), place("INT64")]},
        "raw.fresh": {"fields": [field("x", "INT64")]},
    }});
    folder.write("before.json", &before.to_string());
    folder.write("after.json", &after.to_string());
    let args = [".", "--before", "before.json", "--after", "after.json"];

    let plain = folder.report(Command::SchemaChange, &args, &[]);
    let gone = find(&plain["tables"], "table", "raw.gone");
    assert_eq!(gone["change"], "removed");
    assert_eq!(gone["readers"][0]["model"], "acme.shop.of_gone");
    assert_eq!(gone["readers"][0]["severity"], "breaks");
    assert_eq!(
        find(&plain["tables"], "table", "raw.fresh")["change"],
        "added"
    );
    let zip = find(&plain["nested_fields"], "field", "place.zip");
    assert_eq!(
        (&zip["change"], &zip["to"]),
        (&json!("retyped"), &json!("INT64"))
    );
    let kinds = |document: &Value| -> Vec<String> {
        let effects = document["effects"].as_array().unwrap();
        effects
            .iter()
            .map(|e| e["change"]["kind"].as_str().unwrap().to_string())
            .collect()
    };
    assert!(!kinds(&plain).contains(&"rename_column".to_string()));

    let renamed = folder.report(
        Command::SchemaChange,
        &args,
        &["--rename", "raw.orders.note=remark"],
    );
    assert_eq!(kinds(&renamed), ["rename_column"]);
    assert_eq!(
        renamed["effects"][0]["breaks"][0]["model"],
        "acme.shop.of_orders"
    );
    for wrong in ["raw.orders.secret=remark", "secret"] {
        let args = [&["schema-change"], &args[..], &["--rename", wrong]].concat();
        assert!(folder.refused(&args).contains("--rename"));
    }
}

#[test]
fn a_schema_change_reaches_the_readers_of_a_table_the_project_does_not_declare() {
    let folder = Folder::new("schema-change-undeclared");
    folder.write(
        "definitions/stg.sqlx",
        "config { type: \"table\" }\nselect id, amount from acme.raw.events\n",
    );
    // the schema may leave out the project
    for name in ["acme.raw.events", "raw.events"] {
        let schema = |columns: &str| format!("CREATE TABLE `{name}` ({columns});");
        folder.write("before.sql", &schema("id INT64, amount INT64"));
        folder.write("after.sql", &schema("id INT64"));
        let args = [".", "--before", "before.sql", "--after", "after.sql"];
        let report = folder.report(Command::SchemaChange, &args, &[]);
        let breaks = &report["effects"][0]["breaks"];
        assert_eq!(breaks[0]["model"], "acme.shop.stg", "{name}: {report:#}");
        assert_eq!(breaks[0]["broken"], json!(["amount"]), "{name}");
    }
}

#[test]
fn fingerprints_follow_the_tables_to_where_they_are() {
    let folder = Folder::new("fingerprint-places");
    let table = |name: &str, body: &str| {
        folder.write(
            &format!("{name}/workflow_settings.yaml"),
            "defaultProject: acme\ndefaultDataset: shop\n",
        );
        folder.write(
            &format!("{name}/definitions/daily.sqlx"),
            &format!("config {{ type: \"table\" }}\nselect {body}\n"),
        );
    };
    table("one", "1 as id, 2 as total");
    table("two", "1 as id, 'x' as label");
    folder.write(
        "two/definitions/added.sqlx",
        "config { type: \"table\" }\nselect 1 as id\n",
    );
    let one = ["--project", "one"];
    let places = [
        "--after-dataset-suffix",
        "_dev",
        "--after-table-prefix",
        "pr7_",
        "--after-gcp-project",
        "acme-dev",
    ];
    let moved = folder.report(Command::FingerprintSql, &one, &places);
    let daily = &moved["tables"][0];
    assert_eq!(daily["before_table"], "acme.shop.daily");
    assert_eq!(daily["after_table"], "acme-dev.shop_dev.pr7_daily");
    assert!(moved.get("one_query").is_none());

    // the edited project says what the tables hold after the change
    let edited = [&places[..2], &["--after-project", "two", "--one-query"]].concat();
    let edited = folder.report(Command::FingerprintSql, &one, &edited);
    let daily = &edited["tables"][0];
    assert_eq!(daily["columns"], json!(["id"]));
    assert_eq!(daily["only_before"], json!(["total"]));
    assert_eq!(daily["only_after"], json!(["label"]));
    let all = edited["one_query"].to_string();
    assert!(all.contains("shop_dev"), "{all}");
    assert!(edited.to_string().contains("added"), "{edited:#}");

    let refused = folder.refused(&["fingerprint-sql", "--project", "one"]);
    assert!(
        refused.contains("where the tables of the two sides are"),
        "{refused}"
    );
}

#[test]
fn eval_reads_tables_and_table_functions_from_files_and_says_what_failed() {
    let folder = Folder::new("eval-files");
    folder.write("t.csv", "id,v\n1,2\n2,3\n");
    folder.write(
        "above.sql",
        "CREATE TABLE FUNCTION above(least INT64) AS SELECT v FROM t WHERE v > least;",
    );
    let files = ["--table", "t=t.csv", "--table-function", "above.sql"];
    let sum = folder.report(Command::Eval, &["SELECT SUM(v) AS s FROM t"], &files);
    assert_eq!(sum["rows"], json!([[5]]));
    let above = folder.report(Command::Eval, &["SELECT * FROM above(2)"], &files);
    assert_eq!(above["rows"], json!([[3]]));

    for (sql, why) in [
        ("SELECT v / (id - 1) FROM t", "a division by zero"),
        (
            "SELECT secret FROM t",
            "a column of the query is not in its tables",
        ),
        (
            "SELECT t.secret FROM t",
            "a column of the query is not in its tables",
        ),
        ("SELECT v FROM secret", "a table of the query has no rows"),
        (
            "SELECT secret(v) FROM t",
            "a function that the offline evaluator does not know",
        ),
        ("SELECT ST_GEOGPOINT(v, v) FROM t", "function ST_GEOGPOINT"),
        ("SELECT CAST('secret' AS INT64)", "a text is not an INT64"),
    ] {
        let refused = folder.refused(&["eval", sql, "--table", "t=t.csv"]);
        assert!(refused.contains(why), "{sql}: {refused}");
    }
    for wrong in ["t", "t=nowhere.csv"] {
        assert!(folder
            .refused(&["eval", "SELECT 1", "--table", wrong])
            .contains("--table"));
    }
}

#[test]
fn an_unreordered_join_an_unread_model_and_an_untyped_column_say_why() {
    let folder = Folder::new("reasons");
    for name in ["a.csv", "b.csv"] {
        folder.write(name, "x,y\n1,2\n2,3\n");
    }
    let tables = ["--table", "a=a.csv", "--table", "b=b.csv"];
    let outer = "SELECT a.y FROM a LEFT JOIN b ON a.x = b.x";
    let refused = folder.refused(&[&["join-order", outer], &tables[..]].concat());
    assert!(
        refused.contains("outer joins are not supported"),
        "{refused}"
    );

    let refused = folder.refused(&["incremental", "--sqlx", "secret"]);
    assert!(refused.contains("has no query"), "{refused}");
    // a model that reads no table has no rows to change
    let constant = "config { type: \"incremental\" }\nselect 1 as x";
    folder.report(Command::Incremental, &["--sqlx", constant], &[]);

    folder.write(
        "types.sql",
        "CREATE TABLE t (id INT64, secret GEOGRAPHY); CREATE TABLE u (id INT64);",
    );
    let schema = ["--schema", "types.sql"];
    let sample = [&["sample-data", "SELECT secret FROM t"], &schema[..]].concat();
    let refused = folder.refused(&sample);
    assert!(refused.contains("the type GEOGRAPHY"), "{refused}");
    let refused = folder.refused(&["sample-data", "SELECT * FROM t"]);
    assert!(refused.contains("reads * from a table"), "{refused}");

    for (more, why) in [
        (
            &["t", "--key", "secret_id"][..],
            "a --key column is not in the table",
        ),
        (
            &["t", "--key", "id", "--join", "u", "--on", "secret_id=id"],
            "the left side of --on",
        ),
    ] {
        let refused = folder.refused(&[&["key-check-sql"], more, &schema].concat());
        assert!(refused.contains(why), "{refused}");
    }

    for (sql, why) in [
        ("FROM t |> LIMIT 1", "pipe syntax"),
        (
            "SELECT ROW_NUMBER() OVER w AS r FROM t WINDOW w AS (ORDER BY x)",
            "named windows",
        ),
        ("SELECT ${secret()} FROM t", "compile the SQLX first"),
    ] {
        let ties = folder.report(Command::Ties, &[sql], &[]);
        let unsupported = ties["unsupported"].as_str().unwrap();
        assert!(unsupported.contains(why), "{unsupported}");
    }

    // a form that is not proven comes with the prover's reason
    let nested =
        "SELECT id FROM (SELECT id, MAX(id) AS m FROM u GROUP BY id) WHERE id > 1 AND m > 2";
    let tried = folder.report(Command::Optimize, &[nested, "--candidates"], &schema);
    for candidate in tried["candidates"].as_array().unwrap() {
        assert!(!candidate["reason"].as_str().unwrap().is_empty());
    }
}

#[test]
fn a_file_that_is_not_read_has_a_line() {
    let folder = Folder::new("unread-lines");
    folder.write(
        "broken.sqlx",
        "config { type: \"table\" }\n\nselect x from (select 1 as x\n",
    );
    for command in [Command::Format, Command::Fix] {
        let document = folder.report(command, &["--path", "broken.sqlx"], &[]);
        let file = &document["files"][0];
        assert_eq!(file["status"], "skipped", "{file:#}");
        assert!(file["line"].as_u64().unwrap() >= 3, "{file:#}");
    }
    let kept = folder.report(Command::Format, &["select 1; selec 2; select 3"], &[]);
    assert_eq!(kept["unparsed_statements"], 1);
    let read = folder.report(Command::Format, &["select 1; select 3"], &[]);
    assert!(read.get("unparsed_statements").is_none());

    folder.write(
        "dynamic.sql",
        "BEGIN\n  SELECT 1;\n  EXECUTE IMMEDIATE 'SELEC secret FRM';\nEND;",
    );
    let script = folder.report(Command::ScriptLineage, &["dynamic.sql"], &[]);
    let message = script["problem"]["message"].as_str().unwrap();
    assert!(message.contains("dynamic.sql:1.body.2 line 1"), "{message}");
    assert!(!message.contains("secret"), "{message}");

    folder.write("bad.json", "{\n \"a\": 1,\n \"b\": }\n");
    folder.write(
        "changes.jsonl",
        "{\"id\": \"a\", \"deployed_at\": \"2026-01-01T00:00:00Z\", \"nodes\": [\"x\"]}\n{\"id\": \"secret\"}\n",
    );
    let savings = ["measured-savings", ".", "--jobs", "jobs.json", "--changes"];
    for (args, place) in [
        ([&savings[..], &["bad.json"]].concat(), "(line 3, column 7)"),
        ([&savings[..], &["changes.jsonl"]].concat(), "(record 2)"),
        (
            vec!["semantic-coverage", ".", "--dashboards", "bad.json"],
            "(line 3, column 7)",
        ),
        (
            vec!["semantic-coverage", ".", "--profile", "bad.json"],
            "(line 3, column 7)",
        ),
    ] {
        let refused = folder.refused(&args);
        assert!(refused.contains(place), "{args:?}: {refused}");
    }

    // the message about an unknown column list names what this command can be given
    let star = ["SELECT * FROM t", "SELECT * FROM t WHERE x > 1"];
    let parity = folder.report(Command::SemanticParity, &star, &["--key", "id"]);
    let unknown = parity["unknown"].to_string();
    assert!(
        unknown.contains("supply a schema of its tables"),
        "{unknown}"
    );
    assert!(!unknown.contains("`columns`"), "{unknown}");
}

#[test]
fn a_contract_check_that_did_not_run_says_why() {
    let folder = Folder::new("check-detail");
    let mined = folder.report(
        Command::MineFacts,
        &["select id, count(*) as n from shop.orders group by id having count(*) > 1"],
        &[],
    );
    folder.write("facts.json", &mined.to_string());
    folder.write("orders.csv", "secret\n1\n");
    let checked = folder.report(
        Command::ContractsCheck,
        &[
            "--contracts",
            "facts.json",
            "--table",
            "shop.orders=orders.csv",
        ],
        &[],
    );
    let contract = &checked["contracts"][0];
    assert_eq!(contract["reason"], "query_failed");
    let detail = contract["detail"].as_str().unwrap();
    assert!(
        detail.contains("a column of the query is not in its tables"),
        "{detail}"
    );
    assert!(!checked.to_string().contains("secret"));
}
