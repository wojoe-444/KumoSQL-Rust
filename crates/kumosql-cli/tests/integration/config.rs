//! `kumosql.yaml`: discovery, flag precedence, unknown keys, `kumosql config`, and the `config`
//! member of every document.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

struct Run {
    stdout: String,
    stderr: String,
    code: i32,
}

fn kumosql_in(dir: &Path, args: &[&str]) -> Run {
    let out = Command::new(BIN)
        .args(args)
        .current_dir(dir)
        .env_remove("RUST_BACKTRACE")
        .stdin(Stdio::null())
        .output()
        .expect("kumosql binary runs");
    Run {
        stdout: String::from_utf8(out.stdout).unwrap(),
        stderr: String::from_utf8(out.stderr).unwrap(),
        code: out.status.code().unwrap(),
    }
}

struct Repo(PathBuf);

impl Repo {
    /// A folder that looks like a repository root (it has `.git`), with a small Dataform project
    /// in `proj/`, a usage export and a schema snapshot.
    fn new(name: &str) -> Repo {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-config-tests")
            .join(format!("{name}-{}", std::process::id()));
        if dir.exists() {
            fs::remove_dir_all(&dir).unwrap();
        }
        fs::create_dir_all(dir.join(".git")).unwrap();
        let repo = Repo(dir);
        repo.write(
            "proj/workflow_settings.yaml",
            "defaultProject: p\ndefaultDataset: d\n",
        );
        repo.write(
            "proj/definitions/orders.sqlx",
            r#"config { type: "declaration", schema: "raw", name: "orders" }"#,
        );
        repo.write(
            "proj/definitions/sales.sqlx",
            "config { type: \"table\" }\nSELECT customer_id, SUM(amount) AS revenue\nFROM ${ref(\"orders\")}\nGROUP BY customer_id",
        );
        repo.write("exports/a.csv", "table,query_count\nsales,5\n");
        repo.write("exports/b.csv", "table,query_count\norders,2\nsales,1\n");
        repo.write("sub/deeper/keep", "");
        repo
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.0.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }

    fn run(&self, from: &str, args: &[&str]) -> Run {
        kumosql_in(&self.path(from), args)
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn valid(run: &Run, command: &str) -> Value {
    assert_eq!(
        run.code, 0,
        "stdout: {}\nstderr: {}",
        run.stdout, run.stderr
    );
    let doc: Value = serde_json::from_str(&run.stdout).expect("JSON");
    let schema = kumosql_api::Command::from_name(command)
        .expect("a command")
        .json_schema();
    let schema: Value = serde_json::from_str(schema).unwrap();
    let validator = jsonschema::validator_for(&schema).expect("schema compiles");
    let errors: Vec<String> = validator.iter_errors(&doc).map(|e| e.to_string()).collect();
    assert!(errors.is_empty(), "{command}: {errors:?}\n{}", run.stdout);
    doc
}

const BASIC: &str = "project_dir: proj\nusage: [exports/a.csv, exports/b.csv]\n";

#[test]
fn a_command_runs_with_no_arguments_and_records_the_file() {
    let repo = Repo::new("noargs");
    repo.write("kumosql.yaml", BASIC);
    for command in ["actions", "transforms", "facts", "untangle"] {
        let doc = valid(&repo.run(".", &[command]), command);
        assert_eq!(doc["config"]["path"], "kumosql.yaml", "{command}");
        let hash = doc["config"]["sha256"].as_str().unwrap();
        assert_eq!(hash.len(), 64);
        assert!(hash.bytes().all(|b| b.is_ascii_hexdigit()));
    }
    // The member sits right after the version, in compact and indented output.
    let compact = repo.run(".", &["actions"]).stdout;
    assert!(compact.starts_with("{\"schema\":\"kumosql/actions/v1\",\"kumosql_version\":"));
    assert!(compact.contains(",\"config\":{\"path\":\"kumosql.yaml\",\"sha256\":\""));
    let pretty = repo.run(".", &["actions", "--pretty"]).stdout;
    assert!(
        pretty.contains("  \"config\": {\n    \"path\": \"kumosql.yaml\",\n"),
        "{pretty}"
    );
    let _: Value = serde_json::from_str(&pretty).unwrap();
}

#[test]
fn the_file_is_found_from_a_subfolder_up_to_the_git_root() {
    let repo = Repo::new("discover");
    repo.write("kumosql.yaml", BASIC);
    let doc = valid(&repo.run("sub/deeper", &["untangle"]), "untangle");
    assert_eq!(doc["config"]["path"], "kumosql.yaml");
    // Both usage exports were read as one table: 3 rows.
    assert_eq!(doc["usage_rollup"]["total_rows"], 3);
}

#[test]
fn the_search_stops_at_the_git_root() {
    let repo = Repo::new("stops");
    // A config above the repository root is not used.
    repo.write("inner/.git/keep", "");
    repo.write("kumosql.yaml", BASIC);
    let run = repo.run("inner", &["config"]);
    let doc = valid(&run, "config");
    assert!(doc.get("config").is_none());
    assert!(doc["settings"]["project_dir"].is_null());
}

#[test]
fn flags_override_the_file() {
    let repo = Repo::new("override");
    repo.write(
        "kumosql.yaml",
        "project_dir: missing_folder\nusage: [exports/a.csv, exports/b.csv]\nschema: absent.json\n",
    );
    // The folder given on the command line wins; so does --usage; the schema key is still read.
    let run = repo.run(".", &["untangle", "proj", "--usage", "exports/a.csv"]);
    assert_eq!(run.code, 2, "{}", run.stdout);
    assert!(run.stdout.contains("absent.json"), "{}", run.stdout);
    repo.write(
        "kumosql.yaml",
        "project_dir: missing_folder\nusage: [exports/a.csv, exports/b.csv]\n",
    );
    let doc = valid(
        &repo.run(".", &["untangle", "proj", "--usage", "exports/a.csv"]),
        "untangle",
    );
    assert_eq!(doc["usage_rollup"]["total_rows"], 1);
    // Without the argument the file's folder is used, and it is missing.
    let run = repo.run(".", &["untangle"]);
    assert_eq!(run.code, 2);
    assert!(run.stdout.contains("missing_folder"), "{}", run.stdout);
}

#[test]
fn paths_are_relative_to_the_config_file() {
    let repo = Repo::new("relative");
    repo.write("ci/kumosql.yaml", "project_dir: ../proj\n");
    let doc = valid(
        &repo.run("sub", &["--config", "../ci/kumosql.yaml", "actions"]),
        "actions",
    );
    assert_eq!(doc["config"]["path"], "../ci/kumosql.yaml");
    let missing = repo.run("sub", &["--config", "../ci/nope.yaml", "actions"]);
    assert_eq!(missing.code, 2);
}

#[test]
fn unknown_keys_are_an_input_error_naming_the_key() {
    let repo = Repo::new("unknown");
    for (text, key) in [
        ("project_dir: proj\nproject_dri: x\n", "project_dri"),
        ("protected: { tables: [a] }\n", "tables"),
    ] {
        repo.write("kumosql.yaml", text);
        for args in [vec!["actions"], vec!["config"], vec!["actions", "proj"]] {
            let run = repo.run(".", &args);
            assert_eq!(run.code, 2, "{args:?}: {}", run.stdout);
            let doc: Value = serde_json::from_str(&run.stdout).unwrap();
            assert_eq!(doc["schema"], "kumosql/error/v1");
            assert_eq!(doc["error"]["kind"], "bad_input");
            let message = doc["error"]["message"].as_str().unwrap();
            assert!(
                message.contains(&format!("unknown key `{key}`")),
                "{message}"
            );
            assert!(run.stderr.starts_with("kumosql: error:"), "{}", run.stderr);
        }
    }
    // --no-config ignores a broken file.
    let run = repo.run(".", &["--no-config", "actions", "proj"]);
    assert_eq!(run.code, 0, "{}", run.stdout);
}

#[test]
fn config_prints_every_key_with_its_schema() {
    let repo = Repo::new("print");
    repo.write(
        "kumosql.yaml",
        "project_dir: proj\ncompiled: build/compiled.json\nschema: snap.json\nusage: [exports/a.csv]\n\
generated_marker: \"-- Generated from\"\ntag_groups: { reporting: [TAG_A, TAG_B] }\n\
protected: { schemas: [\"reporting_*\"], names: [\"fct_*\"] }\nscore_weights: { complexity: 1, depth: 2.5 }\n\
suppressions: docs/suppress.yaml\nknown_differences: docs/known_differences.yaml\n\
metrics: { abbreviations: { rev: revenue }, candidate_threshold: 0.45 }\n",
    );
    let doc = valid(&repo.run("sub", &["config"]), "config");
    let settings = &doc["settings"];
    assert_eq!(settings["project_dir"], "proj");
    assert_eq!(settings["usage"][0], "exports/a.csv");
    assert_eq!(settings["generated_marker"], "-- Generated from");
    assert_eq!(settings["tag_groups"]["reporting"][1], "TAG_B");
    assert_eq!(settings["protected"]["schemas"][0], "reporting_*");
    assert_eq!(settings["score_weights"]["depth"], 2.5);
    assert_eq!(settings["suppressions"], "docs/suppress.yaml");
    assert_eq!(settings["known_differences"], "docs/known_differences.yaml");
    assert_eq!(settings["metrics"]["abbreviations"]["rev"], "revenue");
    assert_eq!(settings["metrics"]["candidate_threshold"], 0.45);
    assert!(settings["metrics"]["split_threshold"].is_null());
    assert!(doc.get("origins").is_none());
}

#[test]
fn explain_shows_file_flag_and_default() {
    let repo = Repo::new("explain");
    repo.write(
        "kumosql.yaml",
        "project_dir: proj\nschema: snap.json\ntag_groups: { a: [B] }\nmetrics: { split_threshold: 0.7 }\n",
    );
    let run = repo.run(
        ".",
        &[
            "config",
            "--explain",
            "--schema",
            "other.json",
            "--usage",
            "u.csv",
        ],
    );
    let doc = valid(&run, "config");
    let origins = &doc["origins"];
    assert_eq!(origins["project_dir"], "file");
    assert_eq!(origins["schema"], "flag");
    assert_eq!(origins["usage"], "flag");
    assert_eq!(origins["tag_groups"], "file");
    assert_eq!(origins["compiled"], "default");
    assert_eq!(origins["suppressions"], "default");
    assert_eq!(origins["known_differences"], "default");
    assert_eq!(origins["metrics"], "file");
    assert_eq!(doc["settings"]["schema"], "other.json");
    assert_eq!(doc["settings"]["project_dir"], "proj");
    // A positional PROJECT_DIR is a flag too.
    let run = repo.run(".", &["config", "--explain", "elsewhere"]);
    assert_eq!(valid(&run, "config")["origins"]["project_dir"], "flag");
}

#[test]
fn without_a_config_the_output_has_no_config_member_and_is_unchanged() {
    let repo = Repo::new("absent");
    let plain = repo.run(".", &["actions", "proj"]);
    assert!(!plain.stdout.contains("\"config\""), "{}", plain.stdout);
    let doc = valid(&plain, "actions");
    assert!(doc.get("config").is_none());
    // The same bytes when a file exists but is switched off, and the same as before the file.
    repo.write("kumosql.yaml", "usage: [exports/a.csv]\n");
    let off = repo.run(".", &["--no-config", "actions", "proj"]);
    assert_eq!(off.stdout, plain.stdout);
    let off_untangle = repo.run(".", &["untangle", "proj", "--no-config"]);
    fs::remove_file(repo.path("kumosql.yaml")).unwrap();
    assert_eq!(
        off_untangle.stdout,
        repo.run(".", &["untangle", "proj"]).stdout
    );
    // An empty file is used, and recorded.
    repo.write("kumosql.yaml", "");
    let doc = valid(&repo.run(".", &["actions", "proj"]), "actions");
    assert_eq!(doc["config"]["path"], "kumosql.yaml");
}

#[test]
fn the_hash_does_not_depend_on_line_endings() {
    let repo = Repo::new("hash");
    repo.write(
        "kumosql.yaml",
        "project_dir: proj\nusage: [exports/a.csv]\n",
    );
    let lf = valid(&repo.run(".", &["actions"]), "actions");
    repo.write(
        "kumosql.yaml",
        "project_dir: proj\r\nusage: [exports/a.csv]\r\n",
    );
    let crlf = valid(&repo.run(".", &["actions"]), "actions");
    assert_eq!(lf["config"]["sha256"], crlf["config"]["sha256"]);
    repo.write(
        "kumosql.yaml",
        "project_dir: proj\nusage: [exports/b.csv]\n",
    );
    let other = valid(&repo.run(".", &["actions"]), "actions");
    assert_ne!(lf["config"]["sha256"], other["config"]["sha256"]);
}

#[test]
fn lineage_reads_the_compiled_graph_from_the_file() {
    let repo = Repo::new("lineage");
    let graph = include_str!("../fixtures/lineage/graph.json");
    repo.write("build/compiled.json", graph);
    repo.write("kumosql.yaml", "compiled: build/compiled.json\n");
    let from_file = repo.run(".", &["lineage"]);
    let doc = valid(&from_file, "lineage");
    assert_eq!(doc["config"]["path"], "kumosql.yaml");
    let direct = repo.run(
        ".",
        &[
            "--no-config",
            "lineage",
            "--compiled-graph",
            "build/compiled.json",
        ],
    );
    let direct_doc = valid(&direct, "lineage");
    let mut stripped = doc.clone();
    stripped.as_object_mut().unwrap().remove("config");
    assert_eq!(stripped, direct_doc);
    // A query on the command line is still a query.
    let query = repo.run(".", &["lineage", "SELECT a FROM t"]);
    assert_eq!(valid(&query, "lineage")["tables"][0], "t");
}

#[test]
fn a_project_folder_is_still_required_when_nothing_sets_it() {
    let repo = Repo::new("required");
    repo.write("kumosql.yaml", "usage: [exports/a.csv]\n");
    let run = repo.run(".", &["actions"]);
    assert_eq!(run.code, 2);
    assert!(run.stdout.contains("PROJECT_DIR"), "{}", run.stdout);
}

#[test]
fn help_and_schema_work_with_a_broken_file() {
    let repo = Repo::new("help");
    repo.write("kumosql.yaml", "nonsense: 1\n");
    assert_eq!(repo.run(".", &["--help"]).code, 0);
    assert_eq!(repo.run(".", &["actions", "--help"]).code, 0);
    let schema = repo.run(".", &["schema", "actions"]);
    assert_eq!(schema.code, 0);
    assert!(!schema.stdout.contains("kumosql.yaml"));
}

#[test]
fn project_commands_read_the_compiled_graph_from_the_file() {
    let repo = Repo::new("compiled-key");
    repo.write(
        "build/compiled.json",
        r#"{"tables":[{"type":"table","target":{"database":"p","schema":"d","name":"sales"},
"fileName":"definitions/sales.sqlx",
"query":"SELECT customer_id, SUM(amount) AS revenue FROM `p.raw.orders` GROUP BY customer_id",
"dependencyTargets":[{"database":"p","schema":"raw","name":"orders"}]}],
"declarations":[{"target":{"database":"p","schema":"raw","name":"orders"},"fileName":"definitions/orders.sqlx"}]}"#,
    );
    repo.write(
        "kumosql.yaml",
        "project_dir: proj\ncompiled: build/compiled.json\n",
    );
    for command in ["actions", "transforms", "untangle"] {
        let doc = valid(&repo.run(".", &[command]), command);
        assert_eq!(doc["resolution"]["from_compiled_graph"], 2, "{command}");
        assert_eq!(doc["resolution"]["from_sqlx"], 0, "{command}");
    }
    // The flag wins over the file: a graph that lists nothing leaves every action to the files.
    repo.write("empty.json", r#"{"tables":[],"declarations":[]}"#);
    let flagged = valid(
        &repo.run(".", &["actions", "--compiled", "empty.json"]),
        "actions",
    );
    assert_eq!(flagged["resolution"]["from_compiled_graph"], 0);
    assert_eq!(flagged["resolution"]["from_sqlx"], 2);
    // --no-config ignores the key.
    let plain = valid(
        &repo.run(".", &["--no-config", "actions", "proj"]),
        "actions",
    );
    assert_eq!(plain["resolution"]["from_compiled_graph"], 0);
    // config --explain reports where the value came from.
    let explained = valid(&repo.run(".", &["config", "--explain"]), "config");
    assert_eq!(explained["origins"]["compiled"], "file");
}

/// The `schema` key is the default of `--schema` wherever a command has the option.
#[test]
fn every_command_with_the_option_reads_the_schema_from_the_file() {
    let repo = Repo::new("schema-key-all");
    repo.write("kumosql.yaml", "project_dir: proj\nschema: snap.sql\n");
    repo.write(
        "snap.sql",
        "CREATE TABLE p.raw.orders (id INT64, customer_id INT64, amount NUMERIC);",
    );
    let select = "SELECT DISTINCT * FROM p.raw.orders";
    let named = "SELECT DISTINCT id, customer_id, amount FROM p.raw.orders";
    let cases: [(&str, &[&str], &str, &str); 4] = [
        ("prove", &[select, named], "status", "proven"),
        ("query-containment", &[select, named], "status", "contained"),
        ("difference", &[select, named], "status", "equivalent"),
        ("semantic-parity", &[select, named], "status", "equivalent"),
    ];
    for (command, args, member, value) in cases {
        let run = |first: &[&str]| {
            let args = [first, &[command], args].concat();
            valid(&repo.run(".", &args), command)[member].take()
        };
        assert_eq!(run(&[]), value, "{command}");
        assert_ne!(run(&["--no-config"]), value, "{command}");
    }
    // the option is required, and the file has it
    let args = [
        "certificate",
        named,
        "SELECT DISTINCT customer_id, id, amount FROM p.raw.orders",
    ];
    assert!(!repo.run(".", &args).stderr.contains("--schema"));

    // a file that is not there stops every one of them, so none ignores the key
    repo.write("kumosql.yaml", "project_dir: proj\nschema: gone.sql\n");
    let project: [&[&str]; 12] = [
        &["lineage", "--project", "proj"],
        &["prove-models", "sales", "sales", "proj"],
        &["reduce", "--keep", "sales"],
        &["impact", "--table", "sales"],
        &["unused-columns"],
        &["pipeline-graph"],
        &["advisor"],
        &["overlap", "--model", "sales"],
        &["metrics", "consistency"],
        &["mcp", "call", "proj", "list_tables"],
        &["change-report", "proj", "proj"],
        &["warehouse-lineage"],
    ];
    for args in project {
        let run = repo.run(".", args);
        assert_eq!(run.code, 2, "{args:?}: {}", run.stdout);
        assert!(run.stdout.contains("gone.sql"), "{args:?}: {}", run.stdout);
    }
    // a catalog has columns to compare only with a project
    repo.write("catalog.yaml", "schema: kumosql/catalog/v1\ntables: []\n");
    valid(
        &repo.run(".", &["catalog", "check", "catalog.yaml"]),
        "catalog-check",
    );
}

#[test]
fn the_metric_report_reads_the_usage_key() {
    let repo = Repo::new("usage-metrics");
    repo.write("kumosql.yaml", BASIC);
    let doc = valid(
        &repo.run(".", &["metrics", "consistency"]),
        "metric-consistency",
    );
    assert!(doc.get("usage").is_some(), "{doc:#}");
    let doc = valid(
        &repo.run(".", &["--no-config", "metrics", "consistency", "proj"]),
        "metric-consistency",
    );
    assert_eq!(doc.get("usage"), None);
}

/// Every project command that takes a compiled graph reads the file's `compiled` key; a flag
/// beats it and `--no-config` ignores it.
#[test]
fn every_project_command_reads_the_compiled_graph_from_the_file() {
    let repo = Repo::new("compiled-key-all");
    repo.write(
        "build/compiled.json",
        r#"{"tables":[{"type":"table","target":{"database":"p","schema":"d","name":"sales"},
"fileName":"definitions/sales.sqlx",
"query":"SELECT customer_id, SUM(amount) AS revenue FROM `p.raw.orders` GROUP BY customer_id",
"dependencyTargets":[{"database":"p","schema":"raw","name":"orders"}]}],
"declarations":[{"target":{"database":"p","schema":"raw","name":"orders"},"fileName":"definitions/orders.sqlx"}]}"#,
    );
    repo.write("empty.json", r#"{"tables":[],"declarations":[]}"#);
    repo.write(
        "kumosql.yaml",
        "project_dir: proj\ncompiled: build/compiled.json\n",
    );
    // `table-profile`, `view-candidates` and `incremental` take the folder as an alternative to a
    // query, so the file's `project_dir` does not fill it: they get it on the command line.
    let commands: [(&str, bool, &[&str]); 17] = [
        ("unused-columns", false, &[]),
        ("shared-models", false, &[]),
        ("overlap", false, &["--model", "sales"]),
        ("rollups", false, &["--model", "sales"]),
        ("view-candidates", true, &[]),
        ("repeated-work", false, &[]),
        ("advisor", false, &[]),
        ("table-profile", true, &[]),
        ("duplicate-drift", false, &[]),
        ("metric-candidates", false, &[]),
        (
            "metric-diff",
            false,
            &["--left", "sales.revenue", "--right", "sales.customer_id"],
        ),
        ("incremental", true, &[]),
        ("find-expression", false, &["-e", "amount * 2 + 1"]),
        ("definition-conflicts", false, &[]),
        ("policy-tags", false, &[]),
        ("shared-logic", false, &[]),
        ("filter-pushdown", false, &[]),
    ];
    for (command, folder_given, extra) in commands {
        let folder: &[&str] = if folder_given { &["proj"] } else { &[] };
        let mut args = vec![command];
        args.extend_from_slice(folder);
        args.extend_from_slice(extra);
        let doc = valid(&repo.run(".", &args), command);
        assert_eq!(doc["resolution"]["from_compiled_graph"], 2, "{command}");
        assert_eq!(doc["resolution"]["from_sqlx"], 0, "{command}");

        // the flag wins over the file: a graph that lists nothing leaves every action to the files
        let mut flagged = vec![command, "--compiled", "empty.json"];
        flagged.extend_from_slice(folder);
        flagged.extend_from_slice(extra);
        let doc = valid(&repo.run(".", &flagged), command);
        assert_eq!(doc["resolution"]["from_compiled_graph"], 0, "{command}");
        assert_eq!(doc["resolution"]["from_sqlx"], 2, "{command}");

        // --no-config ignores the key
        let mut plain = vec!["--no-config", command, "proj"];
        plain.extend_from_slice(extra);
        let doc = valid(&repo.run(".", &plain), command);
        assert_eq!(doc["resolution"]["from_compiled_graph"], 0, "{command}");
    }
    // a query or workload has no project: the key is ignored and there is no `resolution`
    let query = valid(
        &repo.run(".", &["table-profile", "--sql", "SELECT id FROM t"]),
        "table-profile",
    );
    assert!(query.get("resolution").is_none(), "{query}");
}

#[test]
fn known_differences_key_fills_the_flag_of_semantic_parity_and_reconcile_sql() {
    let repo = Repo::new("known");
    repo.write("kumosql.yaml", "known_differences: docs/known.yaml\n");
    repo.write(
        "docs/known.yaml",
        "- id: status_dropped\n  columns: [status]\n",
    );
    repo.write(
        "other.json",
        r#"[{"id": "other_entry", "columns": ["status"]}]"#,
    );
    repo.write(
        "schema.json",
        r#"{"proj.raw.orders": {"fields": [{"name": "id", "type": "INT64"}, {"name": "amount", "type": "FLOAT64"}, {"name": "status", "type": "STRING"}]}}"#,
    );
    let parity = [
        "semantic-parity",
        "SELECT id, amount AS net_sales, status FROM proj.raw.orders",
        "SELECT id, amount AS net_sales FROM proj.raw.orders",
        "--schema",
        "schema.json",
    ];
    let doc = valid(&repo.run(".", &parity), "semantic-parity");
    assert_eq!(doc["status"], "known_difference", "{doc}");
    assert_eq!(
        doc["known_differences"]["applied"][0]["id"],
        "status_dropped"
    );
    assert_eq!(doc["config"]["path"], "kumosql.yaml");

    // A flag beats the file; --no-config leaves the verdict as it was.
    let mut flagged = parity.to_vec();
    flagged.extend(["--known-differences", "other.json"]);
    let doc = valid(&repo.run(".", &flagged), "semantic-parity");
    assert_eq!(doc["known_differences"]["applied"][0]["id"], "other_entry");
    let mut bare = vec!["--no-config"];
    bare.extend(parity);
    let doc = valid(&repo.run(".", &bare), "semantic-parity");
    assert_eq!(doc["status"], "broken");
    assert!(doc.get("known_differences").is_none());

    let reconcile = [
        "reconcile-sql",
        "--left",
        "proj.raw.orders",
        "--right",
        "SELECT id, amount, status FROM proj.raw.orders",
        "--key",
        "id",
        "--schema",
        "schema.json",
    ];
    let doc = valid(&repo.run(".", &reconcile), "reconcile-sql");
    assert_eq!(
        doc["known_differences"]["applied"][0]["id"],
        "status_dropped"
    );

    // A file that is not valid is an input error, and the message does not repeat it.
    repo.write(
        "docs/known.yaml",
        "- id: leaky\n  predicate: \"l.x = 'PRIVATE_VALUE_3'; SELECT 1\"\n",
    );
    let run = repo.run(".", &reconcile);
    assert_eq!(run.code, 2, "{}", run.stdout);
    let doc: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(doc["error"]["kind"], "bad_input");
    assert!(!run.stdout.contains("PRIVATE_VALUE_3"), "{}", run.stdout);
    assert!(!run.stderr.contains("PRIVATE_VALUE_3"), "{}", run.stderr);
}

#[test]
fn cost_rates_key_fills_the_rate_flags_and_a_flag_wins() {
    let repo = Repo::new("cost");
    repo.write(
        "kumosql.yaml",
        "project_dir: proj\ncost_rates: { slot_ms_per_gb: 1000, usd_per_tb: 6.25 }\n",
    );
    repo.write(
        "stats.json",
        r#"{"tableReference":{"projectId":"p","datasetId":"raw","tableId":"orders"},"numBytes":"1073741824","numRows":"10"}"#,
    );
    let doc = valid(
        &repo.run(".", &["untangle", "--stats", "stats.json"]),
        "untangle",
    );
    let costs = doc["model_costs"].as_array().unwrap();
    let sales = costs
        .iter()
        .find(|c| c["model"].as_str().unwrap().ends_with("sales"))
        .unwrap();
    assert_eq!(sales["bytes"]["value"], 1073741824u64);
    assert_eq!(sales["bytes"]["source"], "stats");
    assert_eq!(sales["slot_ms"]["value"], 1000);
    assert!(sales["money"]["value"].as_f64().unwrap() > 0.0);
    let flagged = valid(
        &repo.run(
            ".",
            &[
                "untangle",
                "--stats",
                "stats.json",
                "--slot-ms-per-gb",
                "2000",
            ],
        ),
        "untangle",
    );
    let sales = flagged["model_costs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["model"].as_str().unwrap().ends_with("sales"))
        .unwrap();
    assert_eq!(sales["slot_ms"]["value"], 2000);
    // without any cost input the output has no cost members
    let bare = valid(
        &repo.run(".", &["--no-config", "untangle", "proj"]),
        "untangle",
    );
    assert!(bare.get("model_costs").is_none());
    // `kumosql config` shows the key and its origin
    let shown = valid(&repo.run(".", &["config", "--explain"]), "config");
    assert_eq!(shown["settings"]["cost_rates"]["usd_per_tb"], 6.25);
    assert_eq!(shown["origins"]["cost_rates"], "file");
    // a rate that is not a finite number is refused
    let run = repo.run(".", &["untangle", "--usd-per-tb", "nan"]);
    assert_eq!(run.code, 2, "{}", run.stdout);
}

#[test]
fn generated_header_lines_key_reaches_untangle_and_is_validated() {
    let repo = Repo::new("header-lines");
    let notes = "-- note\n".repeat(45);
    repo.write(
        "proj/definitions/gen.sqlx",
        &format!(
            "config {{ type: \"table\" }}\n{notes}-- Generated from specs/a.yaml. Do not edit.\nSELECT customer_id, SUM(amount) AS revenue\nFROM ${{ref(\"orders\")}}\nGROUP BY customer_id"
        ),
    );
    let generated = |doc: &Value| -> Option<bool> {
        doc["models"]
            .as_array()?
            .iter()
            .find(|m| m["path"] == "definitions/gen.sqlx")
            .and_then(|m| m["generated"].as_bool())
    };
    repo.write("kumosql.yaml", "project_dir: proj\n");
    let narrow = valid(&repo.run(".", &["untangle"]), "untangle");
    assert_eq!(generated(&narrow), Some(false));
    repo.write(
        "kumosql.yaml",
        "project_dir: proj\ngenerated_header_lines: 100\n",
    );
    let wide = valid(&repo.run(".", &["untangle"]), "untangle");
    assert_eq!(generated(&wide), Some(true));
    let shown = valid(&repo.run(".", &["config", "--explain"]), "config");
    assert_eq!(shown["settings"]["generated_header_lines"], 100);
    assert_eq!(shown["origins"]["generated_header_lines"], "file");
    for bad in ["0", "1001", "many"] {
        repo.write(
            "kumosql.yaml",
            &format!("project_dir: proj\ngenerated_header_lines: {bad}\n"),
        );
        let run = repo.run(".", &["untangle"]);
        assert_eq!(run.code, 2, "{bad}: {}", run.stdout);
    }
}

#[test]
fn existing_cubes_key_selects_the_models_cube_plan_starts_from() {
    let repo = Repo::new("existing_cubes");
    repo.write(
        "proj/definitions/agg_sales.sqlx",
        "config { type: \"table\", schema: \"agg\", tags: [\"shared_cube\"] }\nSELECT customer_id, SUM(amount) AS revenue\nFROM ${ref(\"orders\")}\nGROUP BY customer_id",
    );
    repo.write(
        "request.json",
        r#"{"request":"kumosql/cube-plan-request/v1",
        "tables":[{"name":"orders","rows":1000}],
        "outputs":[
          {"id":"revenue_by_customer","fact":"orders","group_by":["orders.customer_id"],
           "measures":[{"name":"revenue","agg":"sum","column":"orders.amount"}]},
          {"id":"revenue_by_day","fact":"orders","group_by":["orders.day"],
           "measures":[{"name":"revenue","agg":"sum","column":"orders.amount"}]}]}"#,
    );
    repo.write(
        "kumosql.yaml",
        "project_dir: proj\nexisting_cubes: { schemas: [agg] }\n",
    );
    let doc = valid(&repo.run(".", &["cube-plan", "request.json"]), "cube-plan");
    assert_eq!(doc["delta"]["reuse"][0]["output"], "revenue_by_customer");
    assert_eq!(doc["delta"]["reuse"][0]["cube"], "p.agg.agg_sales");
    assert_eq!(doc["delta"]["extend"][0]["cube"], "p.agg.agg_sales");
    assert_eq!(doc["delta"]["new"], serde_json::json!([]));
    let shown = valid(&repo.run(".", &["config", "--explain"]), "config");
    assert_eq!(shown["settings"]["existing_cubes"]["schemas"][0], "agg");
    assert_eq!(shown["origins"]["existing_cubes"], "file");
    // a flag replaces the file's selection
    let none = valid(
        &repo.run(
            ".",
            &["cube-plan", "request.json", "--existing-schema", "nothing"],
        ),
        "cube-plan",
    );
    assert_eq!(none["delta"]["reuse"], serde_json::json!([]));
    assert_eq!(none["delta"]["new"].as_array().unwrap().len(), 2);
    // flags work without the key, with the project named
    let bare = Repo::new("existing_flags");
    bare.write(
        "proj/definitions/agg_sales.sqlx",
        "config { type: \"table\", schema: \"agg\", tags: [\"shared_cube\"] }\nSELECT customer_id, SUM(amount) AS revenue\nFROM ${ref(\"orders\")}\nGROUP BY customer_id",
    );
    bare.write(
        "request.json",
        &std::fs::read_to_string(repo.path("request.json")).unwrap(),
    );
    let by_tag = valid(
        &bare.run(
            ".",
            &[
                "cube-plan",
                "request.json",
                "--project",
                "proj",
                "--existing-tag",
                "shared_cube",
            ],
        ),
        "cube-plan",
    );
    assert_eq!(by_tag["delta"]["reuse"][0]["cube"], "p.agg.agg_sales");
    // a selection without a project is refused
    let run = bare.run(
        ".",
        &["cube-plan", "request.json", "--existing-tag", "shared_cube"],
    );
    assert_eq!(run.code, 2, "{}", run.stdout);
}

#[test]
fn reduce_takes_its_keep_roots_from_the_usage_and_protected_keys() {
    let repo = Repo::new("reduce-roots");
    // the usage key alone is a keep root: no --keep is needed
    repo.write("kumosql.yaml", BASIC);
    let doc = valid(&repo.run(".", &["reduce", "--no-rewrite"]), "reduce");
    assert_eq!(doc["keep_set"]["explicit"], serde_json::json!([]));
    let usage = doc["keep_set"]["auto_roots"]["usage_exports"]
        .as_array()
        .unwrap();
    assert!(
        usage.iter().any(|k| k.as_str().unwrap().ends_with("sales")),
        "{doc}"
    );
    // so is a protected pattern
    repo.write(
        "kumosql.yaml",
        "project_dir: proj\nprotected:\n  names: [sales]\n",
    );
    let doc = valid(&repo.run(".", &["reduce", "--no-rewrite"]), "reduce");
    assert!(!doc["keep_set"]["auto_roots"]["protected"]
        .as_array()
        .unwrap()
        .is_empty());
    // with neither key nor flag, reduce names every input that would do
    repo.write("kumosql.yaml", "project_dir: proj\n");
    let run = repo.run(".", &["reduce", "--no-rewrite"]);
    assert_eq!(run.code, 2, "{}\n{}", run.stdout, run.stderr);
    let doc: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(doc["error"]["kind"], "bad_arguments");
    let message = doc["error"]["message"].as_str().unwrap();
    for named in [
        "--keep",
        "--keep-file",
        "--usage",
        "--protect-schema",
        "`usage` config key",
    ] {
        assert!(message.contains(named), "{named}: {message}");
    }
}
