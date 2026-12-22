//! Inputs that `mcp serve` took and `mcp call` did not, and settings of the provers and reports
//! that no command could change: the search bounds, `query-containment` admission,
//! `change-report --overlaps` and `coverage --jobs`/`--verdicts`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use kumosql_cli::Command;
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Folder {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-call-options")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let folder = Folder(dir);
        folder.project("project");
        folder
    }

    fn project(&self, name: &str) {
        for (file, text) in [
            (
                "workflow_settings.yaml",
                "defaultProject: shop\ndefaultDataset: mart\n",
            ),
            (
                "definitions/orders.sqlx",
                "config { type: \"declaration\", schema: \"raw\", name: \"orders\" }\n",
            ),
            (
                "definitions/sales.sqlx",
                "config { type: \"table\" }\nSELECT customer_id, SUM(amount) AS total FROM ${ref(\"raw\", \"orders\")} GROUP BY 1\n",
            ),
        ] {
            self.write(&format!("{name}/{file}"), text);
        }
    }

    fn write(&self, file: &str, text: &str) {
        let path = self.0.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn call(&self, args: &[&str]) -> (i32, Value) {
        let out = Process::new(BIN)
            .current_dir(&self.0)
            // a call reads no data folder unless it is told to
            .env("KUMOSQL_HOME", self.0.join("home"))
            .args(args)
            .output()
            .unwrap();
        let document = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)));
        (out.status.code().unwrap(), document)
    }

    /// The document of a call that succeeds, checked against the command's schema.
    fn ok(&self, command: Command, args: &[&str]) -> Value {
        let (status, document) = self.call(args);
        assert_eq!(status, 0, "{args:?} {document:#}");
        let schema: Value = serde_json::from_str(command.json_schema()).unwrap();
        let errors: Vec<String> = jsonschema::validator_for(&schema)
            .unwrap()
            .iter_errors(&document)
            .map(|e| format!("{}: {e}", e.instance_path()))
            .collect();
        assert!(errors.is_empty(), "{errors:#?}\n{document:#}");
        document
    }

    /// The message of a call that is refused as an input error.
    fn refused(&self, args: &[&str]) -> String {
        let (status, document) = self.call(args);
        assert_eq!(status, 2, "{args:?} {document:#}");
        document["error"]["message"].as_str().unwrap().to_string()
    }

    /// The answer of one tool about `project`.
    fn ask(&self, tool: &str, arguments: Value, more: &[&str]) -> Value {
        self.write("arguments.json", &arguments.to_string());
        let args = ["mcp", "call", "project", tool, "--arguments"];
        let args = [&args[..], &["arguments.json"], more].concat();
        self.ok(Command::McpCall, &args)["result"].take()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_call_reads_the_files_a_server_would() {
    let folder = Folder::new("inputs");
    let sales = || json!({"table": "sales"});
    folder.write(
        "jobs/jobs.yaml",
        "jobs:\n  - job_id: nightly\n    script: nightly.sql\n",
    );
    folder.write(
        "jobs/nightly.sql",
        "CREATE OR REPLACE TABLE `shop.mart.nightly` AS SELECT total FROM `shop.mart.sales`;\n",
    );
    let plain = folder.ask("readers", sales(), &[]);
    assert_eq!(plain["counts"]["code_readers"], 0, "{plain:#}");
    let jobs = folder.ask("readers", sales(), &["--job-sql", "jobs"]);
    assert_eq!(jobs["code_readers"][0]["actor"], "shop.mart.nightly");

    folder.write(
        "attributes.json",
        r#"{"mart.sales.total": {"description": "Paid total.", "unit": "USD"}}"#,
    );
    let traced = folder.ask(
        "trace_column",
        json!({"table": "sales", "column": "total"}),
        &["--column-attributes", "attributes.json"],
    );
    assert_eq!(
        traced["meaning"],
        json!({"description": "Paid total.", "unit": "USD"})
    );

    folder.write(
        "docs/sales.md",
        "# mart.sales\n\n| column | description |\n| --- | --- |\n| customer_id | The buyer. |\n",
    );
    let described = folder.ask(
        "describe_table",
        sales(),
        &["--docs", "docs", "--assume-grain", "mart.sales=customer_id"],
    );
    assert_eq!(
        described["column_notes"],
        json!(["customer_id: The buyer."])
    );
    assert_eq!(described["grain_origin"], "--assume-grain");

    folder.write(
        "columns.csv",
        "table_catalog,table_schema,table_name,column_name,ordinal_position,data_type\nshop,mart,sales,customer_id,1,STRING\n",
    );
    let status = folder.ask(
        "deployed_status",
        sales(),
        &["--schema-snapshot", "columns.csv"],
    );
    assert_eq!(status["counts"]["only_in_repository"], 1, "{status:#}");

    folder.write("sheet.sql", "SELECT total FROM shop.mart.sales\n");
    folder.write(
        "boundary.yaml",
        "consumers:\n  - {name: finance, kind: dashboard, sql: sheet.sql}\n",
    );
    let impact = folder.ask("impact", sales(), &["--boundary", "boundary.yaml"]);
    assert_eq!(impact["readers_outside_project"][0]["name"], "finance");
}

#[test]
fn a_call_reads_saved_answers_only_when_it_is_told_where_they_are() {
    let folder = Folder::new("saved");
    folder.write(
        "rules.yaml",
        "rules:\n  - name: late_rows\n    predicate: l.total IS NULL\n    verified_at: 2026-01-01\n",
    );
    folder.ok(
        Command::EquivalenceAdd,
        &[
            "equivalence",
            "add",
            "shop.old.sales",
            "shop.mart.sales",
            "total=total",
            "--status",
            "differs",
            "--explanation",
            "late_rows",
            "--data-dir",
            "home",
        ],
    );
    // `home` is the default data folder here, and still not read
    let rules = folder.ask("rules_list", json!({}), &["--rules", "rules.yaml"]);
    assert_eq!(rules["rules"][0]["name"], "late_rows");
    assert_eq!(rules["rules"][0].get("crosswalk_entries"), None);
    let linked = ["--rules", "rules.yaml", "--data-dir", "home"];
    let linked = folder.ask("rules_list", json!({}), &linked);
    assert_eq!(linked["rules"][0]["crosswalk_entries"], 1);
    let entries = folder.ask("crosswalk_lookup", json!({}), &["--data-dir", "home"]);
    assert_eq!(entries["entries"][0]["left"], "shop.old.sales");

    folder.ok(
        Command::AssetIndexAdd,
        &[
            "asset-index",
            "add",
            "--dataform",
            "project",
            "--no-git",
            "--index",
            "assets.json",
        ],
    );
    let named = folder.ask(
        "references",
        json!({"name": "mart.sales"}),
        &["--asset-index", "assets.json"],
    );
    assert_eq!(named["references"][0]["path"], "definitions/sales.sqlx");

    for (tool, arguments, needs) in [
        ("references", r#"{"name": "mart.sales"}"#, "--asset-index"),
        ("crosswalk_lookup", "{}", "--data-dir"),
    ] {
        folder.write("arguments.json", arguments);
        let call = ["mcp", "call", "project", tool];
        let message = folder.refused(&[&call[..], &["--arguments", "arguments.json"]].concat());
        assert!(message.contains(needs), "{message}");
    }
}

#[test]
fn a_call_names_the_input_it_could_not_read_and_quotes_none_of_it() {
    let folder = Folder::new("refused");
    folder.write("secret.json", r#"{"secret_table": {"secret": 1}}"#);
    for flag in ["--job-sql", "--column-attributes", "--compiled"] {
        let message =
            folder.refused(&["mcp", "call", "project", "list_tables", flag, "secret.json"]);
        assert!(!message.contains("secret_table"), "{flag}: {message}");
    }
    for flag in ["--rules", "--docs", "--malloy", "--boundary", "--job-sql"] {
        let message = folder.refused(&["mcp", "call", "project", "list_tables", flag, "absent"]);
        assert!(message.contains("absent"), "{flag}: {message}");
    }
}

#[test]
fn a_call_takes_the_compiled_graph_and_schema_of_the_config() {
    let folder = Folder::new("config");
    folder.write(
        "graph.json",
        &json!({
            "tables": [{
                "type": "table",
                "target": {"database": "shop", "schema": "mart", "name": "generated"},
                "query": "SELECT 1 AS id",
                "fileName": "definitions/generated.js",
            }],
            "projectConfig": {"defaultDatabase": "shop", "defaultSchema": "mart"},
        })
        .to_string(),
    );
    folder.write(
        "schema.sql",
        "CREATE TABLE shop.raw.orders (paid_at DATE);\n",
    );
    folder.write("kumosql.yaml", "compiled: graph.json\nschema: schema.sql\n");
    let args = ["--config", "kumosql.yaml"];
    let listed = folder.ask("list_tables", json!({}), &args);
    assert!(listed.to_string().contains("generated"), "{listed:#}");
    let source = folder.ask("describe_table", json!({"table": "raw.orders"}), &args);
    assert!(source.to_string().contains("paid_at"), "{source:#}");
}

#[test]
fn a_larger_search_finds_a_difference_the_default_bound_misses() {
    let folder = Folder::new("search");
    let pair = ["SELECT COUNT(*) > 5 AS big FROM t", "SELECT FALSE AS big"];
    let prove = |more: &[&str]| {
        let args = [&["prove"], &pair[..], more].concat();
        folder.ok(Command::Prove, &args)["status"].take()
    };
    assert_eq!(prove(&[]), "unknown");
    assert_eq!(prove(&["--search-rows", "9"]), "not_equivalent");
    // one database tried is the empty one
    let few = ["--search-rows", "9", "--search-trials", "1"];
    assert_eq!(prove(&few), "unknown");
    let seeded = ["--search-rows", "9", "--search-seed", "7"];
    assert_eq!(prove(&seeded), "not_equivalent");

    let backend = [&["prove-backend"], &pair[..], &["--search-rows", "9"]].concat();
    let backend = folder.ok(Command::ProveBackend, &backend);
    assert_eq!(backend["status"], "not_equivalent");
    let contained = [
        "query-containment",
        "SELECT FALSE AS big",
        "SELECT COUNT(*) > 5 AS big FROM t",
    ];
    let within = |more: &[&str]| {
        let args = [&contained[..], more].concat();
        folder.ok(Command::QueryContainment, &args)["status"].take()
    };
    assert_eq!(within(&[]), "unknown");
    assert_eq!(within(&["--search-rows", "9"]), "not_contained");

    for bad in [
        &["--search-rows", "0"][..],
        &["--search-rows", "51"],
        &["--search-trials", "100001"],
        &["--search-rows", "9", "--record", "record.json"],
    ] {
        folder.refused(&[&["prove"], &pair[..], bad].concat());
    }
    assert!(!folder.0.join("record.json").exists());
    let external = [&["prove-backend"], &pair[..], &["--backend", "z3"]].concat();
    folder.refused(&[&external[..], &["--search-rows", "9"]].concat());
}

#[test]
pub(crate) fn a_containment_is_admitted_only_on_the_terms_the_caller_states() {
    let folder = Folder::new("containment");
    folder.write("schema.sql", "CREATE TABLE t (id INT64, a INT64);\n");
    let admission = |narrow: &str, broad: &str, more: &[&str]| {
        let args = ["query-containment", narrow, broad, "--schema", "schema.sql"];
        let args = [&args[..], more].concat();
        folder.ok(Command::QueryContainment, &args)["admission"]["permitted"].take()
    };
    let narrow = "SELECT a FROM t WHERE a > 10";
    let broad = "SELECT a FROM t WHERE a > 5";
    assert_eq!(admission(narrow, broad, &[]), false);
    assert_eq!(admission(narrow, broad, &["--columns-by-position"]), true);
    // an overflow of the sum is a runtime error: universal accepts that scope
    let (narrow, broad) = (
        "SELECT a + 1 AS b FROM t WHERE a > 10",
        "SELECT a + 1 AS b FROM t",
    );
    let by_position = ["--columns-by-position"];
    assert_eq!(admission(narrow, broad, &by_position), false);
    let accepted = ["--columns-by-position", "--admit", "universal"];
    assert_eq!(admission(narrow, broad, &accepted), true);
    folder.refused(&["query-containment", narrow, broad, "--admit", "user"]);
}

#[test]
fn a_change_report_says_which_table_already_computes_a_new_model() {
    let folder = Folder::new("overlaps");
    folder.project("head");
    folder.write(
        "head/definitions/sales_again.sqlx",
        "config { type: \"table\" }\nSELECT customer_id, SUM(amount) AS total FROM ${ref(\"raw\", \"orders\")} GROUP BY customer_id\n",
    );
    let args = ["change-report", "project", "head"];
    let plain = folder.ok(Command::ChangeReport, &args);
    assert_eq!(plain["changes"][0].get("overlaps"), None);
    let args = ["change-report", "project", "head", "--overlaps"];
    let report = folder.ok(Command::ChangeReport, &args);
    let found = &report["changes"][0]["overlaps"];
    assert_eq!(found["status"], "ok", "{found:#}");
    assert_eq!(found["matches"][0]["table"], "shop.mart.sales");
    assert_eq!(found["matches"][0]["in_this_change"], false);
}

#[test]
fn a_proof_stops_at_the_time_limit_of_its_command() {
    let folder = Folder::new("limit");
    let pair = [
        "SELECT a, SUM(b) AS s FROM t GROUP BY a",
        "SELECT a, SUM(c) AS s FROM t GROUP BY a",
    ];
    let args = [&["prove"], &pair[..], &["--timeout-seconds", "0.000001"]].concat();
    let cut = folder.ok(Command::Prove, &args);
    assert_eq!(cut["status"], "unknown", "{cut:#}");
    assert_eq!(cut["timed_out"], true, "{cut:#}");
    // `--timeout` is the name that `prove-backend` had for the same limit
    for name in ["--timeout-seconds", "--timeout"] {
        let args = [&["query-containment"], &pair[..], &[name, "0.000001"]].concat();
        let cut = folder.ok(Command::QueryContainment, &args);
        assert_eq!(cut["status"], "unknown", "{cut:#}");
        let args = [&["prove"], &pair[..], &[name, "60"]].concat();
        let enough = folder.ok(Command::Prove, &args);
        assert_eq!(enough["status"], "not_equivalent", "{enough:#}");
        let args = [&["prove-backend"], &pair[..], &[name, "60"]].concat();
        folder.ok(Command::ProveBackend, &args);
    }
    for bad in ["0", "-1", "3601", "NaN"] {
        for command in [
            "prove",
            "query-containment",
            "difference",
            "semantic-parity",
        ] {
            folder.refused(
                &[
                    &[command],
                    &pair[..],
                    &[&format!("--timeout-seconds={bad}")],
                ]
                .concat(),
            );
        }
        let project = ["change-report", "project", "project"];
        folder.refused(&[&project[..], &[&format!("--timeout-seconds={bad}")]].concat());
    }
}

#[test]
fn the_search_bounds_of_the_metric_proofs_need_the_proofs() {
    let folder = Folder::new("metric-search");
    let command = ["metrics", "consistency", "project"];
    let bounds = ["--search-rows", "2", "--search-trials", "5"];
    let message = folder.refused(&[&command[..], &bounds].concat());
    assert!(message.contains("--prove"), "{message}");
    let proven = [&command[..], &bounds, &["--prove"]].concat();
    folder.ok(Command::MetricConsistency, &proven);
    let limited = [&command[..], &["--prove", "--timeout-seconds", "5"]].concat();
    folder.ok(Command::MetricConsistency, &limited);
}

#[test]
fn a_change_report_names_the_rows_that_differ() {
    let folder = Folder::new("except-when");
    for (project, join) in [("project", "JOIN"), ("head", "LEFT JOIN")] {
        folder.project(project);
        folder.write(
            &format!("{project}/definitions/named.sqlx"),
            &format!(
                "config {{ type: \"table\" }}\nSELECT o.id, c.name FROM shop.raw.orders AS o {join} shop.raw.customers AS c ON o.customer_id = c.id\n"
            ),
        );
    }
    let report = folder.ok(Command::ChangeReport, &["change-report", "project", "head"]);
    let found = &report["changes"][0]["except_when"];
    assert_eq!(found["tables"], json!(["shop.raw.orders"]), "{report:#}");
    assert_eq!(found["exact"], false);
    let sql = found["sql"].as_str().unwrap();
    assert!(sql.starts_with("NOT EXISTS") && sql.contains("shop.raw.customers"));
    // the check of a pull request keeps text of the queries out of its log
    let check = folder.call(&["ci-check", "project", "head"]).1;
    assert!(!check.to_string().contains("except_when"), "{check:#}");
}

#[test]
fn coverage_counts_job_history_and_scores_a_reviewed_sample() {
    let folder = Folder::new("coverage");
    folder.write(
        "history.json",
        &json!([{
            "job_id": "j1",
            "creation_time": "2026-12-01T00:00:00Z",
            "referenced_tables": [{"project_id": "shop", "dataset_id": "mart", "table_id": "sales"}],
            "destination_table": {"project_id": "shop", "dataset_id": "tmp", "table_id": "copy"},
        }])
        .to_string(),
    );
    folder.write(
        "verdicts.json",
        r#"{"sample-1": {"correct": 8, "false_positive": 1, "missed": 1}}"#,
    );
    let args = ["coverage", "project", "--jobs", "history.json"];
    let args = [&args[..], &["--verdicts", "verdicts.json"]].concat();
    let report = folder.ok(Command::Coverage, &args);
    assert_eq!(report["edges_by_source"]["observed"], 1, "{report:#}");
    assert_eq!(report["sampled_impact_accuracy"], 0.8);
    assert_eq!(report["accuracy"]["sample_size"], 1);
    for text in [r#"{"secret": 1}"#, r#"{"a": {"right": 1}}"#, "[]"] {
        folder.write("bad.json", text);
        let message = folder.refused(&["coverage", "project", "--verdicts", "bad.json"]);
        assert!(!message.contains("secret"), "{message}");
    }
}
