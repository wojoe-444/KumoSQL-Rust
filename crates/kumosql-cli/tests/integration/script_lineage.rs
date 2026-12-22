//! `script-lineage` through the real binary: scripts with procedural control flow, definitions
//! from SQL files and warehouse exports, child jobs, and the record that is missing.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Output, Stdio};

use kumosql_cli::Command;
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const FILES: [(&str, &str); 10] = [
    (
        "load.sql",
        "DECLARE full_load BOOL DEFAULT @full;\n\
         CREATE TEMP TABLE staged AS SELECT id, amount FROM shop.raw.orders;\n\
         IF full_load THEN\n  INSERT INTO shop.mart.orders (id, total) SELECT id, amount FROM staged;\n\
         ELSE\n  INSERT INTO shop.mart.orders (id, total) SELECT id, 0 FROM shop.raw.late;\nEND IF;\n",
    ),
    (
        "schema.json",
        r#"{"shop.raw.orders": ["id", "amount"], "shop.raw.late": ["id"], "shop.mart.orders": ["id", "total"]}"#,
    ),
    ("steps/1_build.sql", "CREATE TABLE mart.a AS SELECT id AS key FROM raw.late;"),
    ("steps/nested/2_copy.sql", "CREATE TABLE mart.b AS SELECT * FROM mart.a;"),
    ("call.sql", "CALL shop.ops.fill();\nCREATE TABLE shop.mart.c AS SELECT * FROM shop.mart.v;"),
    (
        "definitions/fill.sql",
        "CREATE PROCEDURE shop.ops.fill()\nBEGIN\n  CREATE TABLE shop.mart.filled AS SELECT id FROM shop.raw.orders;\nEND;",
    ),
    (
        "views.json",
        r#"[{"table_catalog": "shop", "table_schema": "mart", "table_name": "v",
             "view_definition": "SELECT amount AS price FROM shop.raw.orders", "use_standard_sql": "YES"},
            {"table_catalog": "shop", "table_schema": "mart", "table_name": "old",
             "view_definition": "SELECT x FROM [shop:raw.orders]", "use_standard_sql": "NO"}]"#,
    ),
    (
        "dynamic.sql",
        "DECLARE command STRING;\n\
         SET command = (SELECT text FROM shop.ops.commands LIMIT 1);\n\
         EXECUTE IMMEDIATE command;\n",
    ),
    (
        "jobs.json",
        r#"[{"job_id": "parent", "query": "DECLARE command STRING;\nSET command = (SELECT text FROM shop.ops.commands LIMIT 1);\nEXECUTE IMMEDIATE command;\n", "statement_type": "SCRIPT"},
            {"job_id": "child", "parent_job_id": "parent", "statement_type": "CREATE_TABLE_AS_SELECT",
             "query": "CREATE TABLE shop.mart.dynamic AS SELECT amount AS paid FROM shop.raw.orders"}]"#,
    ),
    ("load_files.sql", "LOAD DATA INTO shop.raw.files FROM FILES (format = 'CSV', uris = ['gs://bucket/x.csv']);"),
];

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Folder {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-script-lineage")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let folder = Folder(dir);
        for (file, text) in FILES {
            folder.write(file, text);
        }
        folder
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.0.join(name)).unwrap()
    }

    fn spawn(&self, args: &[&str], stdin: &str) -> Output {
        let mut child = Process::new(BIN)
            .current_dir(&self.0)
            .arg("script-lineage")
            .args(args)
            .arg("--offline")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A command that fails on its arguments may exit before it reads.
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        child.wait_with_output().unwrap()
    }

    fn report(&self, args: &[&str], code: i32) -> Value {
        let out = self.spawn(args, "");
        let document: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|_| panic!("{args:?}: {}", String::from_utf8_lossy(&out.stderr)));
        assert_eq!(out.status.code(), Some(code), "{args:?}: {document:#}");
        assert_schema(Command::ScriptLineage, &document);
        document
    }

    fn refused(&self, args: &[&str], says: &str) {
        let out = self.spawn(args, "");
        let text = [out.stdout, out.stderr].concat();
        let text = String::from_utf8_lossy(&text);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {text}");
        assert!(text.contains(says), "{args:?}: {text}");
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn assert_schema(command: Command, document: &Value) {
    let schema: Value = serde_json::from_str(command.json_schema()).unwrap();
    jsonschema::meta::validate(&schema).unwrap();
    let errors: Vec<String> = jsonschema::validator_for(&schema)
        .unwrap()
        .iter_errors(document)
        .map(|e| format!("{}: {e}", e.instance_path()))
        .collect();
    assert!(errors.is_empty(), "{errors:#?}\n{document:#}");
}

/// The table and first path entry of each source column.
fn sources(column: &Value) -> Vec<String> {
    column["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| match s["origin"]["kind"].as_str().unwrap() {
            "column" => format!(
                "{}.{}",
                s["origin"]["table"].as_str().unwrap(),
                s["origin"]["path"][0].as_str().unwrap()
            ),
            other => other.to_string(),
        })
        .collect()
}

fn table<'a>(document: &'a Value, name: &str) -> &'a Value {
    document["tables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["table"] == name)
        .unwrap_or_else(|| panic!("no {name}: {document:#}"))
}

#[test]
fn both_branches_of_a_script_reach_the_column() {
    let folder = Folder::new("branches");
    let document = folder.report(&["load.sql", "--schema", "schema.json"], 0);
    assert_eq!(document["complete"], true, "{document:#}");
    let id = &table(&document, "shop.mart.orders")["columns"][0];
    let from = sources(id);
    for source in ["shop.raw.orders.id", "shop.raw.late.id"] {
        assert!(from.iter().any(|s| s == source), "{source}: {from:?}");
    }

    let narrowed = folder.report(
        &[
            "load.sql",
            "--schema",
            "schema.json",
            "--table",
            "mart.orders",
            "--column",
            "TOTAL",
        ],
        0,
    );
    assert_eq!(narrowed["tables"].as_array().unwrap().len(), 1);
    assert_eq!(
        narrowed["tables"][0]["columns"].as_array().unwrap().len(),
        1
    );
    assert_eq!(narrowed["tables"][0]["columns"][0]["column"], "total");
    folder.refused(
        &["load.sql", "--schema", "schema.json", "--table", "nowhere"],
        "--table names no table",
    );
}

#[test]
fn a_folder_runs_in_path_order_and_stdin_is_a_script() {
    let folder = Folder::new("folder");
    let document = folder.report(
        &["steps", "--schema", "schema.json", "--project", "shop"],
        0,
    );
    assert_eq!(document["scripts"][0]["name"], "1_build.sql");
    assert_eq!(document["scripts"][1]["name"], "nested/2_copy.sql");
    let key = &table(&document, "shop.mart.b")["columns"][0];
    assert_eq!(key["column"], "key");
    assert_eq!(sources(key), ["shop.raw.late.id"]);

    let out = folder.spawn(
        &["-", "--schema", "schema.json"],
        "CREATE TABLE d.t AS SELECT id FROM shop.raw.late",
    );
    let document: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_schema(Command::ScriptLineage, &document);
    assert_eq!(document["scripts"][0]["name"], "stdin");
    assert_eq!(
        sources(&table(&document, "d.t")["columns"][0]),
        ["shop.raw.late.id"]
    );
}

#[test]
fn definitions_open_procedures_and_views() {
    let folder = Folder::new("definitions");
    let missing = folder.report(&["call.sql", "--schema", "schema.json"], 0);
    assert_eq!(missing["complete"], false);
    assert_eq!(missing["problem"]["reason"], "missing_routine");
    assert_eq!(missing["problem"]["record"], "shop.ops.fill");
    assert_eq!(missing["tables"].as_array().unwrap().len(), 0);

    let gated = folder.report(
        &[
            "call.sql",
            "--schema",
            "schema.json",
            "--fail-on",
            "incomplete",
        ],
        3,
    );
    assert_eq!(gated["gates"][0]["passed"], false);

    let document = folder.report(
        &[
            "call.sql",
            "--schema",
            "schema.json",
            "--definitions",
            "definitions",
            "--definitions",
            "views.json",
            "--fail-on",
            "incomplete",
        ],
        0,
    );
    assert_eq!(document["complete"], true, "{document:#}");
    assert_eq!(document["records"]["views"], 1);
    assert_eq!(document["records"]["routines"], 1);
    assert_eq!(document["records"]["definitions_skipped"], 1);
    let price = &table(&document, "shop.mart.c")["columns"][0];
    assert_eq!(price["column"], "price");
    assert_eq!(sources(price), ["shop.raw.orders.amount"]);
    assert_eq!(
        sources(&table(&document, "shop.mart.filled")["columns"][0]),
        ["shop.raw.orders.id"]
    );
}

#[test]
fn child_jobs_say_what_dynamic_sql_ran() {
    let folder = Folder::new("dynamic");
    let missing = folder.report(&["dynamic.sql"], 0);
    assert_eq!(missing["problem"]["reason"], "missing_child_jobs");
    for args in [
        &["dynamic.sql", "--jobs", "jobs.json", "--job-id", "parent"][..],
        &["--jobs", "jobs.json", "--job-id", "parent"][..],
    ] {
        let document = folder.report(args, 0);
        assert_eq!(document["complete"], true, "{document:#}");
        let paid = &table(&document, "shop.mart.dynamic")["columns"][0];
        assert_eq!(sources(paid), ["shop.raw.orders.amount"]);
    }
    // the script and its child can be in the exports of two regions or days
    let jobs: Vec<Value> = serde_json::from_str(&folder.read("jobs.json")).unwrap();
    for (file, job) in ["parent.json", "child.json"].iter().zip(&jobs) {
        folder.write(file, &serde_json::json!([job]).to_string());
    }
    let alone = ["--jobs", "parent.json", "--job-id", "parent"];
    let alone = folder.report(&alone, 0);
    assert_eq!(alone["problem"]["reason"], "missing_child_jobs");
    // a job that two files hold is one job
    for more in [&["child.json"][..], &["child.json", "jobs.json"]] {
        let mut args = vec!["--job-id", "parent", "--jobs", "parent.json"];
        args.extend(more.iter().flat_map(|file| ["--jobs", *file]));
        let document = folder.report(&args, 0);
        assert_eq!(document["complete"], true, "{document:#}");
        let paid = &table(&document, "shop.mart.dynamic")["columns"][0];
        assert_eq!(sources(paid), ["shop.raw.orders.amount"]);
    }
    folder.refused(&["--jobs", "jobs.json", "--job-id", "x"], "--job-id");
    folder.refused(&[], "SCRIPT");
}

/// The job history of a script and its children: the SQL of each and the line that ran it, which
/// `frames` makes the stack trace from.
fn history(script: &str, children: &[(&str, usize)], frames: fn(usize) -> Value) -> String {
    let job = |id: &str, query: &str| {
        json!({"jobReference": {"projectId": "shop", "jobId": id},
               "configuration": {"query": {"query": query}},
               "statistics": {"creationTime": "1767225600000"}})
    };
    let mut jobs = vec![job("parent", script)];
    for (n, (query, line)) in children.iter().enumerate() {
        let mut child = job(&format!("child{n}"), query);
        child["statistics"]["parentJobId"] = json!("parent");
        child["statistics"]["scriptStatistics"] =
            json!({"evaluationKind": "STATEMENT", "stackFrames": frames(*line)});
        jobs.push(child);
    }
    json!(jobs).to_string()
}

#[test]
fn stack_frames_tell_the_dynamic_statements_of_a_script_apart() {
    let folder = Folder::new("frames");
    let script = "DECLARE a STRING;\n\
                  DECLARE b STRING;\n\
                  SET a = (SELECT text FROM shop.ops.commands LIMIT 1);\n\
                  SET b = (SELECT text FROM shop.ops.commands LIMIT 1);\n\
                  EXECUTE IMMEDIATE a;\n\
                  IF b IS NOT NULL THEN\n  \
                  CREATE TABLE shop.mart.fixed AS SELECT id FROM shop.raw.late;\n  \
                  EXECUTE IMMEDIATE b;\n\
                  END IF;\n";
    folder.write("two.sql", script);
    let first = "CREATE TABLE shop.mart.first AS SELECT amount FROM shop.raw.orders";
    let fixed = "CREATE TABLE shop.mart.fixed AS SELECT id FROM shop.raw.late";
    let second = "CREATE TABLE shop.mart.second AS SELECT id FROM shop.raw.orders";
    let args = [
        "two.sql",
        "--schema",
        "schema.json",
        "--jobs",
        "two.json",
        "--job-id",
        "parent",
    ];

    let children = [(first, 5), (fixed, 7), (second, 8)];
    let framed = |line| json!([{"startLine": line, "startColumn": 1}]);
    folder.write("two.json", &history(script, &children, framed));
    let document = folder.report(&args, 0);
    assert_eq!(document["complete"], true, "{document:#}");
    for (name, source) in [
        ("shop.mart.first", "shop.raw.orders.amount"),
        ("shop.mart.fixed", "shop.raw.late.id"),
        ("shop.mart.second", "shop.raw.orders.id"),
    ] {
        // a table made in a branch can also be the one that was there
        let column = &table(&document, name)["columns"][0];
        let mut from = sources(column);
        from.retain(|s| !s.starts_with(name));
        assert_eq!(from, [source], "{name}: {document:#}");
    }

    // without the frames nothing says which statement ran which job; a last frame that is a
    // procedure's is no line of this script
    let foreign = |line| json!([{"startLine": line, "procedureId": "shop.ops.p"}]);
    for frames in [(|_| json!([])) as fn(usize) -> Value, foreign] {
        folder.write("two.json", &history(script, &children, frames));
        let document = folder.report(&args, 0);
        assert_eq!(document["complete"], false, "{document:#}");
        assert_eq!(document["problem"]["reason"], "missing_child_jobs");
    }
}

#[test]
fn a_column_left_out_of_an_insert_gets_its_default() {
    let folder = Folder::new("defaults");
    folder.write(
        "insert.sql",
        "INSERT INTO shop.mart.log (id) SELECT id FROM shop.raw.late;",
    );
    folder.write(
        "columns.csv",
        "table_catalog,table_schema,table_name,column_name,ordinal_position,data_type,column_default\n\
         shop,raw,late,id,1,INT64,NULL\n\
         shop,mart,log,id,1,INT64,NULL\n\
         shop,mart,log,loaded_at,2,TIMESTAMP,CURRENT_TIMESTAMP()\n\
         shop,mart,log,note,3,STRING,NULL\n",
    );
    folder.write(
        "tables.json",
        r#"{"shop.raw.late": {"fields": [{"name": "id", "type": "INTEGER"}]},
            "shop.mart.log": {"fields": [
              {"name": "id", "type": "INTEGER"},
              {"name": "loaded_at", "type": "TIMESTAMP", "defaultValueExpression": "CURRENT_TIMESTAMP()"},
              {"name": "note", "type": "STRING"}]}}"#,
    );
    folder.write(
        "tables.sql",
        "CREATE TABLE shop.raw.late (id INT64);\n\
         CREATE TABLE shop.mart.log (id INT64, loaded_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP(), \
         note STRING DEFAULT NULL);\n",
    );
    for schema in ["columns.csv", "tables.json", "tables.sql"] {
        let document = folder.report(&["insert.sql", "--schema", schema], 0);
        assert_eq!(document["complete"], true, "{document:#}");
        let columns = table(&document, "shop.mart.log")["columns"]
            .as_array()
            .unwrap();
        let new = |name: &str| -> Vec<Value> {
            let column = columns.iter().find(|c| c["column"] == name).unwrap();
            let sources = column["sources"].as_array().unwrap().iter();
            sources
                .map(|s| s["origin"].clone())
                .filter(|origin| origin["table"] != "shop.mart.log")
                .collect()
        };
        assert_eq!(
            new("loaded_at"),
            [json!({"kind": "function", "name": "CURRENT_TIMESTAMP"})],
            "{schema}: {document:#}"
        );
        assert!(
            !new("note").iter().any(|o| o["kind"] == "function"),
            "{schema}: {document:#}"
        );
    }
}

#[test]
fn loaded_files_need_their_columns_and_errors_quote_nothing() {
    let folder = Folder::new("files");
    let missing = folder.report(&["load_files.sql"], 0);
    assert_eq!(missing["problem"]["reason"], "missing_file_schema");
    folder.write(
        "files.json",
        r#"{"gs://bucket/x.csv": ["a", {"name": "b", "type": "INT64"}]}"#,
    );
    let document = folder.report(&["load_files.sql", "--file-columns", "files.json"], 0);
    let columns = table(&document, "shop.raw.files")["columns"]
        .as_array()
        .unwrap();
    assert_eq!(columns.len(), 2, "{document:#}");

    folder.write(
        "broken.sql",
        "SELECT 'private-value' FROM FROM secret_table",
    );
    let out = folder.spawn(&["broken.sql"], "");
    assert_eq!(out.status.code(), Some(2));
    let text = [out.stdout, out.stderr].concat();
    let text = String::from_utf8_lossy(&text);
    assert!(text.contains("broken.sql"), "{text}");
    assert!(
        !text.contains("private-value") && !text.contains("secret_table"),
        "{text}"
    );
}
