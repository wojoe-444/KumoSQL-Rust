//! Integration tests for the 17 offline `kumosql-analysis` and `kumosql-refactor` commands.
//!
//! Every command's stdout is validated against its strict draft 2020-12 JSON Schema, checked for
//! dry-run / non-executing invariants (`"applied": false` / `"executed": false`), checked for
//! determinism, and verified to never echo private markers on invalid inputs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use kumosql_cli::{Command, FloatArg, Request};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const NEW_COMMANDS: [Command; 17] = [
    Command::TableProfile,
    Command::Duplicates,
    Command::Overlap,
    Command::Rollups,
    Command::ModelReuse,
    Command::ViewCandidates,
    Command::ReconcileSql,
    Command::FingerprintSql,
    Command::KeyCheckSql,
    Command::JoinOrder,
    Command::Incremental,
    Command::CiCheck,
    Command::Consolidate,
    Command::SharedModels,
    Command::Minimize,
    Command::Reduce,
    Command::Advisor,
];

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn parity_fixtures() -> PathBuf {
    fixtures().join("parity_analysis")
}

fn cli(args: &[&str]) -> (String, String, Option<i32>) {
    let out = Process::new(BIN).args(args).output().unwrap();
    (
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
        out.status.code(),
    )
}

fn validator(schema: &str) -> jsonschema::Validator {
    let schema: Value = serde_json::from_str(schema).unwrap();
    jsonschema::meta::validate(&schema).unwrap();
    jsonschema::validator_for(&schema).unwrap()
}

fn assert_valid(command: Command, stdout: &str) -> Value {
    let doc: Value = serde_json::from_str(stdout).unwrap_or_else(|e| {
        panic!("{} produced invalid JSON: {e}\n{stdout}", command.name());
    });
    assert_eq!(doc["schema"], command.schema_id(), "{}", command.name());
    let v = validator(command.json_schema());
    if let Err(err) = v.validate(&doc) {
        panic!(
            "{} output failed JSON Schema validation: {err}\n{doc:#}",
            command.name()
        );
    }
    doc
}

fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut map = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                map.insert(
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    std::fs::read(&path).unwrap(),
                );
            }
        }
    }
    map
}

#[test]
fn every_new_schema_is_valid_draft_2020_12() {
    for cmd in NEW_COMMANDS {
        let schema: Value = serde_json::from_str(cmd.json_schema()).unwrap();
        assert_eq!(
            schema["$schema"],
            "https://json-schema.org/draft/2020-12/schema"
        );
        assert_eq!(schema["properties"]["schema"]["const"], cmd.schema_id());
        assert_eq!(schema["additionalProperties"], false, "{}", cmd.name());
        jsonschema::meta::validate(&schema).unwrap();
        jsonschema::validator_for(&schema).unwrap();
    }
}

#[test]
fn analysis_commands_validate_and_match_api() {
    let project = parity_fixtures().join("project");
    let dataform = fixtures().join("dataform");
    let schema = parity_fixtures().join("schema.json");
    let dataform_schema = fixtures().join("schema.json");
    let workload = parity_fixtures().join("workload.json");
    let stats = parity_fixtures().join("stats.json");
    let inc_project = fixtures().join("incremental/head");

    let p = project.to_str().unwrap();
    let df = dataform.to_str().unwrap();
    let s = schema.to_str().unwrap();
    let dfs = dataform_schema.to_str().unwrap();
    let wl = workload.to_str().unwrap();
    let st = stats.to_str().unwrap();
    let inc = inc_project.to_str().unwrap();

    // 1. table-profile (project + sql)
    let (out, err, code) = cli(&["table-profile", p, "--schema", s, "--offline"]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(Command::TableProfile, &out);
    assert!(doc["profiles"].as_object().unwrap().len() >= 3);
    assert!(!doc["roles"].as_object().unwrap().is_empty());

    let api = kumosql_cli::run(
        &Request::TableProfile {
            project_dir: Some(project.clone()),
            compiled: None,
            sql: None,
            assume_grain: Vec::new(),
            role_declared: Vec::new(),
            sizes: None,
            schema: Some(schema.clone()),
        },
        false,
    );
    assert_eq!(out, api.stdout);

    let (out_sql, err, code) = cli(&[
        "table-profile",
        "--sql",
        "SELECT id, amount FROM orders WHERE amount > 0",
        "--schema",
        s,
    ]);
    assert_eq!(code, Some(0), "{err}\n{out_sql}");
    assert_valid(Command::TableProfile, &out_sql);

    // 2. duplicates
    let (out, err, code) = cli(&["duplicates", p, "--min-nodes", "1", "--schema", s]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(Command::Duplicates, &out);
    assert!(!doc["exact"].as_array().unwrap().is_empty());

    // 3. overlap
    let (out, err, code) = cli(&["overlap", df, "--model", "summary", "--schema", dfs]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    assert_valid(Command::Overlap, &out);

    // 4. rollups
    let (out, err, code) = cli(&["rollups", df, "--model", "summary", "--schema", dfs]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    assert_valid(Command::Rollups, &out);

    // 5. model-reuse
    let (out, err, code) = cli(&[
        "model-reuse",
        "SELECT id, amount FROM orders WHERE amount > 10",
        "SELECT id, amount FROM orders WHERE amount > 0",
        "--schema",
        s,
    ]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(Command::ModelReuse, &out);
    assert_eq!(doc["status"], "rewritten", "{doc:#}");

    // 6. view-candidates
    let (out, err, code) = cli(&[
        "view-candidates",
        "--workload",
        wl,
        "--min-support",
        "2",
        "--budget",
        "1",
    ]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(Command::ViewCandidates, &out);
    assert!(!doc["candidates"].as_array().unwrap().is_empty());
    assert_eq!(doc["selected"].as_array().unwrap().len(), 1);

    // 7. reconcile-sql
    let (out, err, code) = cli(&[
        "reconcile-sql",
        "--left",
        "proj.raw.orders",
        "--right",
        "SELECT id, customer_id, amount FROM proj.raw.orders",
        "--key",
        "id",
        "--schema",
        s,
    ]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(Command::ReconcileSql, &out);
    assert_eq!(doc["executed"], false);
    kumosql_cli::validate_readonly_query(doc["sql"].as_str().unwrap()).unwrap();

    // 8. fingerprint-sql (pair + project)
    let (out, err, code) = cli(&[
        "fingerprint-sql",
        "--before",
        "proj.raw.orders",
        "--after",
        "proj.raw.customers",
        "--key",
        "id",
        "--limit",
        "10",
        "--schema",
        s,
    ]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(Command::FingerprintSql, &out);
    assert_eq!(doc["executed"], false);
    let table = &doc["tables"][0];
    kumosql_cli::validate_readonly_query(table["compare_sql"].as_str().unwrap()).unwrap();
    kumosql_cli::validate_readonly_query(table["diff_sql"].as_str().unwrap()).unwrap();

    let (out, err, code) = cli(&[
        "fingerprint-sql",
        "--project",
        df,
        "--before-dataset",
        "before_ds",
        "--after-dataset",
        "after_ds",
        "--schema",
        dfs,
    ]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(Command::FingerprintSql, &out);
    assert_eq!(doc["executed"], false);

    // 9. key-check-sql (with join + split)
    let (out, err, code) = cli(&[
        "key-check-sql",
        "proj.raw.orders",
        "--key",
        "customer_id",
        "--join",
        "proj.raw.customers",
        "--on",
        "customer_id=id",
        "--split",
        "left:status",
        "--schema",
        s,
    ]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(Command::KeyCheckSql, &out);
    assert_eq!(doc["executed"], false);
    kumosql_cli::validate_readonly_query(doc["sql"].as_str().unwrap()).unwrap();
    kumosql_cli::validate_readonly_query(doc["join_sql"].as_str().unwrap()).unwrap();

    // 10. join-order
    let (out, err, code) = cli(&[
        "join-order",
        "SELECT o.amount, c.region FROM orders AS o JOIN customers AS c ON o.customer_id = c.id",
        "--stats",
        st,
        "--model",
        "cout",
    ]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(Command::JoinOrder, &out);
    assert_eq!(doc["algorithm"], "dpccp");
    assert_eq!(doc["model"], "cout");

    let api = kumosql_cli::run(
        &Request::JoinOrder {
            sql: "SELECT o.amount, c.region FROM orders AS o JOIN customers AS c ON o.customer_id = c.id".into(),
            stats: Some(stats),
            stats_json: None,
            model: "cout".into(),
            greedy: false,
            data: Default::default(),
        },
        false,
    );
    assert_eq!(out, api.stdout);

    // 11. incremental (project + single sqlx)
    let (out, err, code) = cli(&["incremental", inc, "--seeds", "5", "--batches", "2"]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(Command::Incremental, &out);
    assert!(!doc["models"].as_array().unwrap().is_empty());

    let sqlx = std::fs::read_to_string(inc_project.join("definitions/ids.sqlx")).unwrap();
    let (out, err, code) = cli(&[
        "incremental",
        "--sqlx",
        &sqlx,
        "--seeds",
        "5",
        "--batches",
        "2",
    ]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    assert_valid(Command::Incremental, &out);

    let _ = FloatArg::from_f64(0.7).unwrap();
}

#[test]
fn refactor_commands_validate_are_dry_run_and_write_nothing() {
    let project = parity_fixtures().join("project");
    let schema = parity_fixtures().join("schema.json");
    let tables = parity_fixtures().join("tables.json");
    let sizes = parity_fixtures().join("sizes.json");
    let jobs = parity_fixtures().join("jobs.json");
    let base = fixtures().join("local/base");
    let head = fixtures().join("local/head");

    let before_tree = snapshot_tree(&project);

    let p = project.to_str().unwrap();
    let s = schema.to_str().unwrap();
    let t = tables.to_str().unwrap();
    let sz = sizes.to_str().unwrap();
    let jb = jobs.to_str().unwrap();
    let b = base.to_str().unwrap();
    let h = head.to_str().unwrap();

    // 12. ci-check
    let (out, err, code) = cli(&["ci-check", b, h, "--fail-on-unproven"]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(Command::CiCheck, &out);
    assert_eq!(doc["conclusion"], "failure");
    assert!(!out.contains("unused_private_text"), "{out}");

    // 13. consolidate
    let (out, err, code) = cli(&[
        "consolidate",
        p,
        "--table",
        "stg_orders",
        "--target",
        "sales_daily",
        "--schema",
        s,
    ]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(Command::Consolidate, &out);
    assert_eq!(doc["applied"], false);

    // 14. shared-models
    let (out, err, code) = cli(&["shared-models", p, "--min-nodes", "1", "--schema", s]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(Command::SharedModels, &out);
    assert_eq!(doc["applied"], false);

    // 15. minimize
    let (out, err, code) = cli(&[
        "minimize",
        t,
        "--protect",
        "sales_daily",
        "--max-steps",
        "10",
        "--schema",
        s,
    ]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(Command::Minimize, &out);
    assert_eq!(doc["applied"], false);

    // 16. reduce
    let (out, err, code) = cli(&[
        "reduce",
        p,
        "--keep",
        "sales_daily",
        "--max-seconds",
        "15",
        "--schema",
        s,
    ]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(Command::Reduce, &out);
    assert_eq!(doc["applied"], false);

    // 17. advisor
    let (out, err, code) = cli(&["advisor", p, "--jobs", jb, "--sizes", sz, "--schema", s]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(Command::Advisor, &out);
    assert_eq!(doc["jobs_loaded"], 1);

    let after_tree = snapshot_tree(&project);
    assert_eq!(
        before_tree, after_tree,
        "project files must remain untouched"
    );
}

#[test]
fn errors_never_echo_private_sql_or_values() {
    let schema = parity_fixtures().join("schema.json");
    let s = schema.to_str().unwrap();
    let stats = parity_fixtures().join("stats.json");
    let st = stats.to_str().unwrap();
    let marker = "private_marker_9f8e";

    let cases: &[&[&str]] = &[
        &["table-profile", "--sql", "SELECT 'private_marker_9f8e"],
        &[
            "model-reuse",
            "SELECT 'private_marker_9f8e",
            "SELECT id FROM orders",
        ],
        &[
            "reconcile-sql",
            "--left",
            "DROP TABLE private_marker_9f8e",
            "--right",
            "proj.raw.orders",
            "--key",
            "id",
            "--schema",
            s,
        ],
        &[
            "reconcile-sql",
            "--left",
            "SELECT 'private_marker_9f8e",
            "--right",
            "proj.raw.orders",
            "--key",
            "id",
            "--schema",
            s,
        ],
        &[
            "key-check-sql",
            "SELECT 'private_marker_9f8e",
            "--key",
            "id",
            "--schema",
            s,
        ],
        &["join-order", "SELECT 'private_marker_9f8e", "--stats", st],
        &["incremental", "--sqlx", "SELECT 'private_marker_9f8e"],
        &[
            "model-reuse",
            "SELECT 1",
            "SELECT 1",
            "--unique-keys",
            "private_marker_9f8e",
        ],
    ];
    for args in cases {
        let (out, err, code) = cli(args);
        assert_eq!(code, Some(2), "{args:?}: {out}\n{err}");
        assert!(!out.contains(marker), "{args:?} leaked in stdout: {out}");
        assert!(!err.contains(marker), "{args:?} leaked in stderr: {err}");
    }
}

#[test]
fn reduce_under_a_work_budget_is_reproducible_and_reuses_a_proof_cache() {
    let project = parity_fixtures().join("project");
    let p = project.to_str().unwrap();
    let schema = parity_fixtures().join("schema.json");
    let s = schema.to_str().unwrap();
    let cache =
        std::env::temp_dir().join(format!("kumosql_cli_proof_cache_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cache);
    let c = cache.to_str().unwrap();
    let before = snapshot_tree(&project);

    let run = |extra: &[&str]| {
        let mut args = vec![
            "reduce",
            p,
            "--keep",
            "sales_daily",
            "--schema",
            s,
            "--work-budget",
            "100000",
        ];
        args.extend_from_slice(extra);
        let (out, err, code) = cli(&args);
        assert_eq!(code, Some(0), "{err}\n{out}");
        let mut doc = assert_valid(Command::Reduce, &out);
        doc.as_object_mut().unwrap().remove("seconds");
        doc
    };

    // equal inputs and budget: the same document (the wall-clock `seconds` aside)
    let first = run(&[]);
    assert_eq!(first, run(&[]));
    assert_eq!(first["work_budget"], 100000);
    assert!(first["work_units"].as_u64().unwrap() > 0);
    assert!(first.get("proof_cache").is_none());
    assert!(!cache.exists(), "no cache folder without --proof-cache");

    // a cold cache stores the proofs; a warm one answers from them and reports the hit rate
    let cold = run(&["--proof-cache", c]);
    assert_eq!(cold["proof_cache"]["hits"], 0);
    assert!(cold["proof_cache"]["stored"].as_u64().unwrap() > 0);
    let warm = run(&["--proof-cache", c]);
    assert!(warm["proof_cache"]["hits"].as_u64().unwrap() > 0, "{warm}");
    assert_eq!(warm["proof_cache"]["hit_rate"], 1.0);
    let strip = |mut doc: Value| {
        doc.as_object_mut().unwrap().remove("proof_cache");
        doc
    };
    assert_eq!(strip(cold), strip(warm.clone()));
    assert_eq!(strip(warm), first);

    // a budget of nothing stops the search and still verifies the project as written
    let none = run(&[]);
    assert_eq!(none["verified"], true);
    let (out, err, code) = cli(&[
        "reduce",
        p,
        "--keep",
        "sales_daily",
        "--schema",
        s,
        "--work-budget",
        "0",
    ]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(Command::Reduce, &out);
    assert_eq!(doc["verified"], true);
    assert_eq!(doc["work_units"], 0);

    assert_eq!(
        before,
        snapshot_tree(&project),
        "the project is never written"
    );
    let _ = std::fs::remove_dir_all(&cache);
}

#[test]
fn minimize_under_a_work_budget_is_reproducible_and_reuses_a_proof_cache() {
    let dir = std::env::temp_dir().join(format!("kumosql_cli_minimize_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let tables = dir.join("tables.json");
    std::fs::write(
        &tables,
        r#"{"paid": "SELECT order_id, amount FROM raw_orders WHERE status = 'paid'",
            "big": "SELECT order_id, amount FROM paid WHERE amount > 10 AND TRUE",
            "unused": "SELECT order_id FROM raw_orders"}"#,
    )
    .unwrap();
    let t = tables.to_str().unwrap();
    let cache = dir.join("proofs");
    let c = cache.to_str().unwrap();
    let run = |extra: &[&str]| {
        let mut args = vec![
            "minimize",
            t,
            "--protect",
            "big",
            "--work-budget",
            "1000000",
        ];
        args.extend_from_slice(extra);
        let (out, err, code) = cli(&args);
        assert_eq!(code, Some(0), "{err}\n{out}");
        let mut doc = assert_valid(Command::Minimize, &out);
        doc.as_object_mut().unwrap().remove("seconds");
        doc
    };
    let first = run(&[]);
    assert_eq!(first, run(&[]));
    assert!(first["work_units"].as_u64().unwrap() > 0);
    assert!(first.get("proof_cache").is_none());
    assert!(!cache.exists(), "no cache folder without --proof-cache");
    let cold = run(&["--proof-cache", c]);
    assert!(cold["proof_cache"]["stored"].as_u64().unwrap() > 0);
    let warm = run(&["--proof-cache", c]);
    assert!(warm["proof_cache"]["hits"].as_u64().unwrap() > 0, "{warm}");
    assert_eq!(warm["tables"], first["tables"]);
    assert_eq!(warm["work_units"], first["work_units"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reduce_resumes_from_a_state_file_and_records_how_each_output_was_proved() {
    let project = parity_fixtures().join("project");
    let p = project.to_str().unwrap();
    let schema = parity_fixtures().join("schema.json");
    let s = schema.to_str().unwrap();
    let dir = std::env::temp_dir().join(format!("kumosql_cli_resume_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let state = dir.join("state.json");
    let st = state.to_str().unwrap();
    let before = snapshot_tree(&project);
    let run = |extra: &[&str]| {
        let mut args = vec!["reduce", p, "--keep", "sales_daily", "--schema", s];
        args.extend_from_slice(extra);
        let (out, err, code) = cli(&args);
        assert_eq!(code, Some(0), "{err}\n{out}");
        let mut doc = assert_valid(Command::Reduce, &out);
        let map = doc.as_object_mut().unwrap();
        for key in ["seconds", "resume", "attempt_budget"] {
            map.remove(key);
        }
        doc
    };
    let whole = run(&["--max-attempts", "1000"]);
    assert!(!state.exists(), "no state file without --resume");
    // stop after one check, then continue with the total of 1000
    let cut = run(&["--max-attempts", "1", "--resume", st]);
    assert!(state.exists());
    let resumed = run(&["--max-attempts", "1000", "--resume", st]);
    assert_eq!(resumed, whole);
    assert!(cut["verified"].as_bool().unwrap(), "{cut}");
    for check in whole["checks"].as_array().unwrap() {
        if check["label"] != "unchanged" {
            assert!(["direct", "composed"].contains(&check["proof"].as_str().unwrap()));
        }
    }
    assert_eq!(before, snapshot_tree(&project));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reduce_keeps_usage_export_tables_previews_and_reuses_the_keep_set() {
    let dir = std::env::temp_dir().join(format!("kumosql_cli_keep_set_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let defs = dir.join("definitions");
    std::fs::create_dir_all(&defs).unwrap();
    let write = |path: &str, text: &str| std::fs::write(dir.join(path), text).unwrap();
    write(
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: d\n",
    );
    write(
        "definitions/orders.sqlx",
        "config { type: \"declaration\", database: \"p\", schema: \"raw\", name: \"orders\" }\n",
    );
    write(
        "definitions/fct_sales.sqlx",
        "config { type: \"table\" }\nSELECT id, amount FROM ${ref(\"orders\")} WHERE amount > 10\n",
    );
    write(
        "definitions/dash_feed.sqlx",
        "config { type: \"table\", schema: \"reporting\" }\nSELECT id FROM ${ref(\"orders\")}\n",
    );
    write(
        "usage.csv",
        "table_name,query_count\nreporting.dash_feed,4\n",
    );
    let p = dir.to_str().unwrap();
    let usage = dir.join("usage.csv");
    let u = usage.to_str().unwrap();
    let json_args = |extra: &[&str]| {
        let mut args = vec!["reduce", p, "--no-rewrite"];
        args.extend_from_slice(extra);
        let (out, err, code) = cli(&args);
        assert_eq!(code, Some(0), "{err}\n{out}");
        assert_valid(Command::Reduce, &out)
    };
    let removed = |doc: &Value| -> Vec<String> {
        doc["removed"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["model"].as_str().unwrap().to_string())
            .collect()
    };

    let plain = json_args(&["--keep", "fct_sales"]);
    assert!(removed(&plain).iter().any(|m| m.ends_with("dash_feed")));

    let protected = json_args(&["--keep", "fct_sales", "--usage", u]);
    assert!(removed(&protected).is_empty(), "{protected}");
    assert_eq!(
        protected["keep_refusals"]["refused"][0]["model"],
        "p.reporting.dash_feed"
    );

    let allowed = json_args(&[
        "--keep",
        "fct_sales",
        "--usage",
        u,
        "--allow-delete",
        "dash_feed",
    ]);
    assert_eq!(removed(&allowed).len(), 1);
    assert_eq!(
        allowed["keep_refusals"]["allowed"][0]["model"],
        "p.reporting.dash_feed"
    );

    let preview = json_args(&["--keep", "auto", "--usage", u, "--preview"]);
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["diff"], "");

    // the keep-set round-trips through --keep-file
    let saved = dir.join("keep.json");
    let first = json_args(&["--keep", "auto", "--usage", u]);
    std::fs::write(&saved, first["keep_set"].to_string()).unwrap();
    let second = json_args(&["--keep-file", saved.to_str().unwrap()]);
    assert_eq!(second["keep_set"], first["keep_set"]);
    assert_eq!(second["removed"], first["removed"]);

    // a usage export alone is a keep root: no --keep is needed
    let usage_only = json_args(&["--usage", u]);
    assert_eq!(usage_only["keep_set"]["explicit"], serde_json::json!([]));
    assert_eq!(
        usage_only["keep_set"]["auto_roots"]["usage_exports"],
        serde_json::json!(["p.reporting.dash_feed"])
    );
    assert!(removed(&usage_only)
        .iter()
        .any(|m| m.ends_with("fct_sales")));
    assert!(!removed(&usage_only)
        .iter()
        .any(|m| m.ends_with("dash_feed")));
    // so is a protected pattern
    let protected_only = json_args(&["--protect-schema", "reporting"]);
    assert_eq!(
        protected_only["keep_set"]["auto_roots"]["protected"],
        serde_json::json!(["p.reporting.dash_feed"])
    );

    let error = |args: &[&str]| -> String {
        let (out, err, code) = cli(args);
        assert_eq!(code, Some(2), "{args:?}: {out}\n{err}");
        let doc: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(doc["error"]["kind"], "bad_arguments", "{args:?}: {doc}");
        doc["error"]["message"].as_str().unwrap().to_string()
    };
    // no keep root at all: the error names every input that would do
    let none = error(&["reduce", p, "--no-config"]);
    for named in [
        "--keep",
        "--keep-file",
        "--usage",
        "--protect-schema",
        "--protect-name",
    ] {
        assert!(none.contains(named), "{named}: {none}");
    }
    // a usage export whose tables match no action leaves an empty keep-set
    let elsewhere = dir.join("elsewhere.csv");
    std::fs::write(&elsewhere, "table_name,query_count\nother.thing,1\n").unwrap();
    let empty = error(&[
        "reduce",
        p,
        "--no-config",
        "--usage",
        elsewhere.to_str().unwrap(),
    ]);
    assert!(empty.contains("keep-set is empty"), "{empty}");

    // a keep file of the wrong shape names the accepted fields
    let wrong = dir.join("wrong_keep.json");
    std::fs::write(&wrong, r#"{"keep":["fct_sales"]}"#).unwrap();
    let (out, err, code) = cli(&[
        "reduce",
        p,
        "--no-config",
        "--keep-file",
        wrong.to_str().unwrap(),
    ]);
    assert_ne!(code, Some(0), "{out}\n{err}");
    let doc: Value = serde_json::from_str(&out).unwrap();
    let message = doc["error"]["message"].as_str().unwrap();
    assert!(message.contains("wrong_keep.json"), "{message}");
    assert!(
        message.contains("`explicit`")
            && message.contains("`auto_roots.{no_readers,usage_exports,protected}`"),
        "{message}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reduce_keeps_an_assertion_that_guards_a_kept_source_and_strict_keeps_every_assertion() {
    let dir = std::env::temp_dir().join(format!("kumosql_cli_assertions_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("definitions")).unwrap();
    let write = |path: &str, text: &str| std::fs::write(dir.join(path), text).unwrap();
    write(
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: d\n",
    );
    for name in ["orders", "regions", "audit_log"] {
        write(
            &format!("definitions/{name}.sqlx"),
            &format!("config {{ type: \"declaration\", database: \"p\", schema: \"raw\", name: \"{name}\" }}\n"),
        );
    }
    write(
        "definitions/fct_sales.sqlx",
        "config { type: \"table\" }\nSELECT o.id, r.name FROM ${ref(\"orders\")} o LEFT JOIN ${ref(\"regions\")} r ON o.region_id = r.id\n",
    );
    write(
        "definitions/regions_unique.sqlx",
        "config { type: \"assertion\" }\nSELECT id FROM ${ref(\"regions\")} GROUP BY id HAVING COUNT(*) > 1\n",
    );
    write(
        "definitions/audit_unique.sqlx",
        "config { type: \"assertion\" }\nSELECT id FROM ${ref(\"audit_log\")} GROUP BY id HAVING COUNT(*) > 1\n",
    );
    let p = dir.to_str().unwrap();
    let run = |extra: &[&str]| {
        let mut args = vec!["reduce", p, "--keep", "fct_sales", "--no-rewrite"];
        args.extend_from_slice(extra);
        let (out, err, code) = cli(&args);
        assert_eq!(code, Some(0), "{err}\n{out}");
        assert_valid(Command::Reduce, &out)
    };
    let models = |doc: &Value, member: &str| -> Vec<String> {
        doc[member]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["model"].as_str().unwrap().to_string())
            .collect()
    };

    let plain = run(&[]);
    assert_eq!(plain["assertion_mode"], "guarding");
    assert_eq!(
        models(&plain, "retained_assertions"),
        ["p.d.regions_unique"]
    );
    assert_eq!(
        plain["retained_assertions"][0]["kept_by"][0]["kind"],
        "checks_kept_input"
    );
    assert_eq!(models(&plain, "dropped_assertions"), ["p.d.audit_unique"]);
    assert_eq!(
        plain["dropped_assertions"][0]["code"],
        "checks_unneeded_tables"
    );

    // the bare flag is the default
    let bare = run(&["--keep-assertions"]);
    assert_eq!(bare["retained_assertions"], plain["retained_assertions"]);

    let strict = run(&["--keep-assertions", "strict"]);
    assert_eq!(strict["assertion_mode"], "strict");
    assert!(models(&strict, "dropped_assertions").is_empty(), "{strict}");
    assert_eq!(
        models(&strict, "retained_assertions"),
        ["p.d.audit_unique", "p.d.regions_unique"]
    );

    let (_, _, code) = cli(&[
        "reduce",
        p,
        "--keep",
        "fct_sales",
        "--keep-assertions",
        "loose",
    ]);
    assert_ne!(code, Some(0), "an unknown mode is refused");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reduce_migrates_the_inline_assertions_of_a_folded_intermediate_only_when_asked() {
    let dir = std::env::temp_dir().join(format!(
        "kumosql_cli_migrate_assertions_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("definitions")).unwrap();
    let write = |path: &str, text: &str| std::fs::write(dir.join(path), text).unwrap();
    write(
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: shop_marts\n",
    );
    write(
        "definitions/events.sqlx",
        "config { type: \"declaration\", database: \"p\", schema: \"shop\", name: \"events\" }\n",
    );
    write(
        "definitions/stg_events.sqlx",
        "config {\n  type: \"view\",\n  assertions: { uniqueKey: [\"event_id\"], nonNull: [\"user_id\"], rowConditions: [\"event_ts IS NOT NULL\"] }\n}\nSELECT event_id, user_id, event_ts FROM ${ref(\"events\")} WHERE kind = 'click'\n",
    );
    write(
        "definitions/daily_clicks.sqlx",
        "config { type: \"table\" }\nSELECT user_id, COUNT(*) AS clicks FROM ${ref(\"stg_events\")} GROUP BY user_id\n",
    );
    let p = dir.to_str().unwrap();
    let run = |extra: &[&str]| {
        let mut args = vec!["reduce", p, "--keep", "daily_clicks"];
        args.extend_from_slice(extra);
        let (out, err, code) = cli(&args);
        assert_eq!(code, Some(0), "{err}\n{out}");
        assert_valid(Command::Reduce, &out)
    };
    let removed = |doc: &Value| -> bool {
        doc["removed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["model"] == "p.shop_marts.stg_events")
    };

    // without the flag the intermediate keeps its checks by staying
    let plain = run(&[]);
    assert_eq!(plain["migrate_assertions"], false);
    assert!(!removed(&plain), "{plain}");
    assert_eq!(plain["migrated_assertions"], serde_json::json!([]));
    assert!(plain["retained_assertions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["model"] == "p.shop_marts.stg_events" && r["kind"] == "config_assertions"));

    let migrated = run(&["--migrate-assertions"]);
    assert_eq!(migrated["verified"], true, "{migrated}");
    assert_eq!(migrated["migrate_assertions"], true);
    assert!(removed(&migrated), "{migrated}");
    let entries = migrated["migrated_assertions"].as_array().unwrap();
    assert_eq!(entries.len(), 3, "{migrated}");
    assert!(entries.iter().all(|e| e["status"] == "migrated"
        && e["target"]["kind"] == "standalone"
        && e["reproved"] == true));
    let added: Vec<&str> = migrated["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["action"] == "add")
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        added,
        [
            "definitions/stg_events_assertions_rowConditions.sqlx",
            "definitions/stg_events_assertions_uniqueKey_0.sqlx"
        ]
    );
    // a dry run: nothing was written
    assert!(!dir
        .join("definitions/stg_events_assertions_uniqueKey_0.sqlx")
        .exists());

    // strict mode keeps every table with inline assertions
    let strict = run(&["--migrate-assertions", "--keep-assertions", "strict"]);
    assert_eq!(strict["migrate_assertions"], false);
    assert!(!removed(&strict));
    assert_eq!(strict["migrated_assertions"], serde_json::json!([]));
    let _ = std::fs::remove_dir_all(&dir);
}

/// `model-reuse` reads non-recursive CTEs, `LEFT JOIN` spines and `QUALIFY`, and says in a typed
/// `reason_code` what it still refuses. The schema file's types and `--unique-keys` reach the
/// prover; the document matches the shipped JSON Schema and the library's own output.
#[test]
fn model_reuse_reads_ctes_left_joins_and_qualify() {
    let schema = parity_fixtures().join("model_reuse_schema.json");
    let s = schema.to_str().unwrap();
    let reuse = |query: &str, model: &str, extra: &[&str]| -> Value {
        let mut args = vec!["model-reuse", query, model, "--schema", s];
        args.extend_from_slice(extra);
        let (out, err, code) = cli(&args);
        assert_eq!(code, Some(0), "{err}\n{out}");
        assert_valid(Command::ModelReuse, &out)
    };
    let filtered = "SELECT id, amount, region FROM orders WHERE amount > 0";

    // a CTE query is read as the block it defines
    let doc = reuse(
        "WITH big AS (SELECT id, amount, region FROM orders WHERE amount > 0) \
         SELECT id FROM big WHERE region = 3",
        filtered,
        &[],
    );
    assert_eq!(doc["status"], "rewritten", "{doc:#}");
    assert_eq!(doc["sql"], "SELECT mv0.id FROM mv0 WHERE mv0.region = 3");
    assert!(doc.get("reason_code").is_none(), "{doc:#}");

    // a lookup the model lacks is joined over it
    let doc = reuse(
        "SELECT o.id, c.country FROM orders o LEFT JOIN customers c ON o.customer = c.customer",
        "SELECT o.id, o.customer FROM orders o",
        &[],
    );
    assert_eq!(doc["status"], "rewritten", "{doc:#}");
    assert!(doc["sql"].as_str().unwrap().contains("LEFT JOIN customers"));

    // a model lookup the query lacks: refused without a declared unique key, proven with one
    let spine = "SELECT o.id, o.amount, c.country FROM orders o \
                 LEFT JOIN customers c ON o.customer = c.customer";
    let query = "SELECT o.id, o.amount FROM orders o";
    let doc = reuse(query, spine, &[]);
    assert_eq!(doc["status"], "no_rewrite", "{doc:#}");
    assert_eq!(doc["reason_code"], "left_join_not_unique", "{doc:#}");
    let doc = reuse(
        query,
        spine,
        &["--unique-keys", r#"{"customers": [["customer"]]}"#],
    );
    assert_eq!(doc["status"], "proven_not_admitted", "{doc:#}");
    assert!(doc["sql"].is_null());

    // QUALIFY: a different window, or none in the query, is refused with its code
    let dedup = "ROW_NUMBER() OVER (PARTITION BY customer ORDER BY amount DESC, id) = 1";
    let model = format!("SELECT id, amount, customer FROM orders QUALIFY {dedup}");
    let doc = reuse("SELECT id, amount FROM orders", &model, &[]);
    assert_eq!(doc["reason_code"], "qualify_missing_in_query", "{doc:#}");
    let doc = reuse(
        "SELECT id, amount FROM orders \
         QUALIFY ROW_NUMBER() OVER (PARTITION BY region ORDER BY amount DESC, id) = 1",
        &model,
        &[],
    );
    assert_eq!(doc["reason_code"], "qualify_differs", "{doc:#}");

    // a recursive CTE stays unsupported, with its code
    let doc = reuse(
        "WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 3) \
         SELECT n FROM r",
        filtered,
        &[],
    );
    assert_eq!(doc["status"], "unsupported", "{doc:#}");
    assert_eq!(doc["reason_code"], "recursive_cte", "{doc:#}");

    // the binary prints what the library returns
    let api = kumosql_cli::run(
        &Request::ModelReuse {
            query: "SELECT o.id, o.amount FROM orders o".into(),
            model: spine.into(),
            model_name: "mv0".into(),
            identity: false,
            unique_keys: BTreeMap::new(),
            not_null: BTreeMap::new(),
            admission: Default::default(),
            schema: Some(schema.clone()),
        },
        false,
    );
    let (out, _, _) = cli(&[
        "model-reuse",
        "SELECT o.id, o.amount FROM orders o",
        spine,
        "--schema",
        s,
    ]);
    assert_eq!(out, api.stdout);
}

fn write_config(label: &str, text: &str) -> (PathBuf, String) {
    let dir = std::env::temp_dir().join(format!("kumosql_cli_cap_{label}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("kumosql.yaml");
    std::fs::write(&file, text).unwrap();
    let path = file.to_str().unwrap().to_string();
    (dir, path)
}

#[test]
fn minimize_and_reduce_take_a_size_cap_and_report_every_rejection_by_reason() {
    let tables = parity_fixtures().join("tables.json");
    let t = tables.to_str().unwrap();
    let project = parity_fixtures().join("project");
    let p = project.to_str().unwrap();
    let schema = parity_fixtures().join("schema.json");
    let s = schema.to_str().unwrap();

    // the default is reported and nothing is rejected on this fixture
    let (out, err, code) = cli(&["minimize", t, "--protect", "sales_daily", "--schema", s]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let default = assert_valid(Command::Minimize, &out);
    assert_eq!(default["max_sql_bytes"], 200000);
    assert_eq!(default["rejections"]["total"], default["rejected"]);

    // a tight cap rejects every move for its size, and the histogram counts them all
    let (out, err, code) = cli(&[
        "minimize",
        t,
        "--protect",
        "sales_daily",
        "--max-sql-bytes",
        "10",
        "--schema",
        s,
    ]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let tight = assert_valid(Command::Minimize, &out);
    let rejected = tight["rejected"].as_u64().unwrap();
    assert!(rejected > 0, "{tight}");
    assert_eq!(tight["max_sql_bytes"], 10);
    assert_eq!(tight["moves"].as_array().unwrap().len(), 0);
    assert_eq!(
        tight["rejections"],
        serde_json::json!({"total": rejected, "by_reason": [{"code": "sql_too_large", "count": rejected}]})
    );

    let (out, err, code) = cli(&[
        "reduce",
        p,
        "--keep",
        "sales_daily",
        "--max-sql-bytes",
        "20",
        "--schema",
        s,
    ]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let reduced_tight = assert_valid(Command::Reduce, &out);
    assert_eq!(reduced_tight["max_sql_bytes"], 20);
    assert_eq!(
        reduced_tight["rejections"]["total"],
        reduced_tight["rejected"]
    );
    let (out, _, _) = cli(&["reduce", p, "--keep", "sales_daily", "--schema", s]);
    assert_eq!(assert_valid(Command::Reduce, &out)["max_sql_bytes"], 200000);

    // the schemas pin the new members: a free-text code, a zero count, a missing member or a cap
    // out of range is not a valid document
    let minimize_schema = validator(Command::Minimize.json_schema());
    let mut doc = tight.clone();
    doc["rejections"]["by_reason"][0]["code"] = "select 1 from private".into();
    assert!(!minimize_schema.is_valid(&doc));
    let mut doc = tight.clone();
    doc["rejections"]["by_reason"][0]["count"] = 0.into();
    assert!(!minimize_schema.is_valid(&doc));
    let mut doc = tight.clone();
    doc.as_object_mut().unwrap().remove("rejections");
    assert!(!minimize_schema.is_valid(&doc));
    let mut doc = tight.clone();
    doc["max_sql_bytes"] = 0.into();
    assert!(!minimize_schema.is_valid(&doc));
    let reduce_schema = validator(Command::Reduce.json_schema());
    let mut doc = reduced_tight.clone();
    doc["max_sql_bytes"] = 67108865.into();
    assert!(!reduce_schema.is_valid(&doc));
    let mut doc = reduced_tight.clone();
    doc["rejections"]["total"] = "many".into();
    assert!(!reduce_schema.is_valid(&doc));

    // values outside the range, and values that are not whole numbers, are refused
    for bad in ["0", "67108865"] {
        for args in [
            vec![
                "minimize",
                t,
                "--protect",
                "sales_daily",
                "--max-sql-bytes",
                bad,
            ],
            vec!["reduce", p, "--keep", "sales_daily", "--max-sql-bytes", bad],
        ] {
            let (out, err, code) = cli(&args);
            assert_eq!(code, Some(2), "{args:?}: {out}\n{err}");
            let doc: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(doc["error"]["kind"], "bad_arguments", "{args:?}");
            assert!(
                doc["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("--max-sql-bytes"),
                "{doc}"
            );
        }
    }
    for bad in ["-5", "1.5", "lots"] {
        let (_, _, code) = cli(&["reduce", p, "--keep", "sales_daily", "--max-sql-bytes", bad]);
        assert_eq!(code, Some(2), "{bad}");
    }
}

#[test]
fn the_max_sql_bytes_config_key_sets_the_cap_and_a_flag_overrides_it() {
    let tables = parity_fixtures().join("tables.json");
    let t = tables.to_str().unwrap();
    let project = parity_fixtures().join("project");
    let p = project.to_str().unwrap();
    let schema = parity_fixtures().join("schema.json");
    let s = schema.to_str().unwrap();
    let (dir, config) = write_config("key", "max_sql_bytes: 10\n");

    for (command, doc_command, base) in [
        (
            "minimize",
            Command::Minimize,
            vec!["minimize", t, "--protect", "sales_daily"],
        ),
        (
            "reduce",
            Command::Reduce,
            vec!["reduce", p, "--keep", "sales_daily"],
        ),
    ] {
        let run = |extra: &[&str]| -> Value {
            let mut args = vec!["--config", config.as_str()];
            args.extend_from_slice(&base);
            args.extend_from_slice(&["--schema", s]);
            args.extend_from_slice(extra);
            let (out, err, code) = cli(&args);
            assert_eq!(code, Some(0), "{command}: {err}\n{out}");
            assert_valid(doc_command, &out)
        };
        let from_file = run(&[]);
        assert_eq!(from_file["max_sql_bytes"], 10, "{command}");
        assert!(from_file["config"]["path"].as_str().is_some());
        assert_eq!(
            from_file["rejections"]["by_reason"][0]["code"],
            "sql_too_large"
        );
        // a flag beats the file
        let from_flag = run(&["--max-sql-bytes", "300000"]);
        assert_eq!(from_flag["max_sql_bytes"], 300000, "{command}");
        // with the file ignored, the default stands
        let mut args = vec!["--no-config"];
        args.extend_from_slice(&base);
        args.extend_from_slice(&["--schema", s]);
        let (out, _, _) = cli(&args);
        assert_eq!(assert_valid(doc_command, &out)["max_sql_bytes"], 200000);
    }

    // the key is printed by `kumosql config` and checked on load
    let (out, err, code) = cli(&["--config", &config, "config", "--explain"]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(doc["settings"]["max_sql_bytes"], 10);
    assert_eq!(doc["origins"]["max_sql_bytes"], "file");
    let _ = std::fs::remove_dir_all(&dir);
    for bad in ["0", "67108865", "'big'"] {
        let (dir, config) = write_config("bad", &format!("max_sql_bytes: {bad}\n"));
        let (out, err, code) = cli(&["--config", &config, "config"]);
        assert_eq!(code, Some(2), "{bad}: {out}");
        let doc: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(doc["error"]["kind"], "bad_input", "{bad}");
        if bad != "'big'" {
            assert!(
                doc["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("max_sql_bytes"),
                "{bad}: {out}\n{err}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
pub(crate) fn minimize_takes_a_compiled_graph_and_counts_where_the_columns_came_from() {
    let dir = std::env::temp_dir().join(format!(
        "kumosql_cli_minimize_compiled_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let target = |schema: &str, name: &str| serde_json::json!({"database": "acme", "schema": schema, "name": name});
    let graph = serde_json::json!({
        "tables": [{
            "type": "view",
            "target": target("core", "stage"),
            "fileName": "definitions/stage.sqlx",
            "query": "SELECT id, amount FROM `acme.raw.orders`",
            "dependencyTargets": [target("raw", "orders")]
        }],
        "declarations": [{"target": target("raw", "orders"), "fileName": "definitions/orders.sqlx"}]
    });
    let graph_path = dir.join("graph.json");
    std::fs::write(&graph_path, graph.to_string()).unwrap();
    let tables_path = dir.join("tables.json");
    std::fs::write(
        &tables_path,
        serde_json::json!({
            "mid": "SELECT * FROM acme.core.stage WHERE amount > 0",
            "report": "SELECT * FROM mid",
        })
        .to_string(),
    )
    .unwrap();
    let (t, g) = (tables_path.to_str().unwrap(), graph_path.to_str().unwrap());
    let (out, err, code) = cli(&["minimize", t, "--protect", "report"]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let without = assert_valid(Command::Minimize, &out);
    assert_eq!(without["moves"], serde_json::json!([]));
    assert_eq!(without["column_sources"]["unknown"], 1);
    let (out, err, code) = cli(&["minimize", t, "--protect", "report", "--compiled", g]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let with = assert_valid(Command::Minimize, &out);
    assert_eq!(with["moves"], serde_json::json!(["fold mid into report"]));
    assert_eq!(
        with["column_sources"],
        serde_json::json!({"declared": 0, "compiled": 1, "inferred": 0, "unknown": 0})
    );
    // the same flag under its other name
    let (out, _, code) = cli(&["minimize", t, "--protect", "report", "--compiled-graph", g]);
    assert_eq!(code, Some(0));
    assert_eq!(
        assert_valid(Command::Minimize, &out)["column_sources"]["compiled"],
        1
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wide_tables_reconcile_and_fingerprint_and_samples_are_tie_free() {
    let dir = std::env::temp_dir().join(format!("kumosql_cli_wide_tables_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("definitions")).unwrap();

    // Build schemas for 60-column and 100-column wide tables (including FLOAT64 columns).
    let make_fields = |width: usize, prefix: &str| {
        let mut fields = vec![serde_json::json!({"name": "id", "type": "INT64"})];
        for i in 0..width {
            fields.push(serde_json::json!({
                "name": format!("{prefix}_{i}"),
                "type": if i % 2 == 0 { "FLOAT64" } else { "STRING" }
            }));
        }
        fields
    };
    let schema = serde_json::json!({
        "proj.before_ds.wide_60": {"fields": make_fields(60, "col")},
        "proj.after_ds.wide_60": {"fields": make_fields(60, "col")},
        "proj.before_ds.wide_100": {"fields": make_fields(100, "col")},
        "proj.after_ds.wide_100": {"fields": make_fields(100, "col")},
        "proj.raw.orders": {"fields": [
            {"name": "id", "type": "INT64"},
            {"name": "customer_id", "type": "INT64"},
            {"name": "status", "type": "STRING"},
            {"name": "amount", "type": "FLOAT64"}
        ]},
        "proj.raw.customers": {"fields": [
            {"name": "id", "type": "INT64"},
            {"name": "name", "type": "STRING"}
        ]}
    });
    std::fs::write(
        dir.join("workflow_settings.yaml"),
        "defaultProject: proj\ndefaultDataset: mart\n",
    )
    .unwrap();
    let schema_path = dir.join("schema.json");
    std::fs::write(&schema_path, schema.to_string()).unwrap();
    let s = schema_path.to_str().unwrap();

    // 1. Wide 60- and 100-column tables in reconcile-sql (with float tolerance, --as-of, samples).
    for (left, right) in [
        ("proj.before_ds.wide_60", "proj.after_ds.wide_60"),
        ("proj.before_ds.wide_100", "proj.after_ds.wide_100"),
    ] {
        let (out, err, code) = cli(&[
            "reconcile-sql",
            "--left",
            left,
            "--right",
            right,
            "--key",
            "id",
            "--float-tolerance",
            "1e-9",
            "--as-of",
            "@as_of",
            "--include-samples",
            "--schema",
            s,
        ]);
        assert_eq!(code, Some(0), "{err}\n{out}");
        let doc = assert_valid(Command::ReconcileSql, &out);
        let sql = doc["sql"].as_str().unwrap();
        kumosql_cli::validate_generated_readonly_query(sql).unwrap();

        // Single-pair fingerprint-sql for the same wide tables.
        let (fp_out, fp_err, fp_code) = cli(&[
            "fingerprint-sql",
            "--before",
            left,
            "--after",
            right,
            "--schema",
            s,
        ]);
        assert_eq!(fp_code, Some(0), "{fp_err}\n{fp_out}");
        let fp_doc = assert_valid(Command::FingerprintSql, &fp_out);
        let tbl = &fp_doc["tables"][0];
        kumosql_cli::validate_generated_readonly_query(tbl["before_sql"].as_str().unwrap())
            .unwrap();
        kumosql_cli::validate_generated_readonly_query(tbl["after_sql"].as_str().unwrap()).unwrap();
        kumosql_cli::validate_generated_readonly_query(tbl["compare_sql"].as_str().unwrap())
            .unwrap();
    }

    // 2. Project-mode fingerprint-sql with a 100-column table AND an oversized table (>500k chars)
    // skips only the oversized table with a schema-valid diagnostic instead of aborting the project.
    let mut wide_cols_100 = vec!["id".to_string()];
    wide_cols_100.extend((0..100).map(|i| format!("col_{i}")));
    std::fs::write(
        dir.join("definitions/wide_100.sqlx"),
        format!(
            "config {{ type: \"table\", database: \"proj\", schema: \"mart\", name: \"wide_100\" }}\nSELECT {}",
            wide_cols_100
                .iter()
                .map(|c| format!("1 AS {c}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    )
    .unwrap();
    let huge_cols: Vec<String> = (0..1_200)
        .map(|i| {
            format!("1 AS a_very_long_descriptive_column_name_for_wide_table_limit_test_{i:04}")
        })
        .collect();
    std::fs::write(
        dir.join("definitions/huge_table.sqlx"),
        format!(
            "config {{ type: \"table\", database: \"proj\", schema: \"mart\", name: \"huge_table\" }}\nSELECT {}",
            huge_cols.join(", ")
        ),
    )
    .unwrap();
    let (p_out, p_err, p_code) = cli(&[
        "fingerprint-sql",
        "--project",
        dir.to_str().unwrap(),
        "--before-dataset",
        "before_ds",
        "--after-dataset",
        "after_ds",
    ]);
    assert_eq!(p_code, Some(0), "{p_err}\n{p_out}");
    let p_doc = assert_valid(Command::FingerprintSql, &p_out);
    assert_eq!(p_doc["tables"].as_array().unwrap().len(), 1);
    assert_eq!(p_doc["tables"][0]["model"], "proj.mart.wide_100");
    assert!(p_doc["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["model"] == "proj.mart.huge_table" && d["code"] == "query_too_long"));

    // 3. Descriptive sanitized errors from reconcile-sql (including identical left/right).
    let (same_out, same_err, same_code) = cli(&[
        "reconcile-sql",
        "--left",
        "proj.raw.orders",
        "--right",
        "proj.raw.orders",
        "--key",
        "id",
        "--schema",
        s,
    ]);
    assert_eq!(same_code, Some(2), "{same_err}\n{same_out}");
    assert!(
        same_out.contains("different tables") || same_err.contains("different tables"),
        "expected distinct identical-tables error: {same_out}\n{same_err}"
    );
    let (miss_out, miss_err, miss_code) = cli(&[
        "reconcile-sql",
        "--left",
        "proj.raw.orders",
        "--right",
        "proj.raw.customers",
        "--key",
        "private_missing_key_marker_xyz",
        "--schema",
        s,
    ]);
    assert_eq!(miss_code, Some(2), "{miss_err}\n{miss_out}");
    assert!(
        miss_out.contains("does not contain the requested key column")
            || miss_err.contains("does not contain the requested key column"),
        "expected sanitized key error: {miss_out}\n{miss_err}"
    );
    assert!(!miss_out.contains("private_missing_key_marker_xyz"));
    assert!(!miss_err.contains("private_missing_key_marker_xyz"));

    // 4. Pipe reconcile-sql --include-samples and key-check-sql --split --include-samples into
    // `kumosql check` and verify 0 tie findings.
    let (rec_out, rec_err, rec_code) = cli(&[
        "reconcile-sql",
        "--left",
        "proj.raw.orders",
        "--right",
        "SELECT id, customer_id, status, amount FROM proj.raw.orders",
        "--key",
        "id",
        "--include-samples",
        "--schema",
        s,
    ]);
    assert_eq!(rec_code, Some(0), "{rec_err}\n{rec_out}");
    let rec_doc = assert_valid(Command::ReconcileSql, &rec_out);
    let rec_sql = rec_doc["sql"].as_str().unwrap();
    let (chk_out, chk_err, chk_code) = cli(&["check", rec_sql]);
    assert_eq!(chk_code, Some(0), "{chk_err}\n{chk_out}");
    let chk_doc = assert_valid(Command::Check, &chk_out);
    assert_eq!(
        chk_doc["ties"]["findings"].as_array().unwrap().len(),
        0,
        "reconcile-sql --include-samples produced tie findings: {chk_doc}"
    );

    let (kc_out, kc_err, kc_code) = cli(&[
        "key-check-sql",
        "proj.raw.orders",
        "--key",
        "customer_id",
        "--join",
        "proj.raw.customers",
        "--on",
        "customer_id=id",
        "--split",
        "left:status",
        "--include-samples",
        "--schema",
        s,
    ]);
    assert_eq!(kc_code, Some(0), "{kc_err}\n{kc_out}");
    let kc_doc = assert_valid(Command::KeyCheckSql, &kc_out);
    for field in ["sql", "join_sql"] {
        let (cout, cerr, ccode) = cli(&["check", kc_doc[field].as_str().unwrap()]);
        assert_eq!(ccode, Some(0), "{cerr}\n{cout}");
        let cdoc = assert_valid(Command::Check, &cout);
        assert_eq!(
            cdoc["ties"]["findings"].as_array().unwrap().len(),
            0,
            "key-check-sql {field} produced tie findings: {cdoc}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn model_reuse_accepts_query_and_model_file_flags() {
    let dir = std::env::temp_dir().join(format!(
        "kumosql_cli_model_reuse_files_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let schema = dir.join("schema.json");
    std::fs::write(
        &schema,
        serde_json::json!({
            "orders": [
                {"name": "id", "type": "INT64"},
                {"name": "amount", "type": "INT64"}
            ]
        })
        .to_string(),
    )
    .unwrap();
    let query_file = dir.join("query.sql");
    let model_file = dir.join("model.sql");
    let query_sql = "SELECT id, amount FROM orders WHERE amount > 10";
    let model_sql = "SELECT id, amount FROM orders WHERE amount > 0";
    std::fs::write(&query_file, query_sql).unwrap();
    std::fs::write(&model_file, model_sql).unwrap();
    let (q, m, s) = (
        query_file.to_str().unwrap(),
        model_file.to_str().unwrap(),
        schema.to_str().unwrap(),
    );

    // Both files
    let (out, err, code) = cli(&[
        "model-reuse",
        "--query-file",
        q,
        "--model-file",
        m,
        "--schema",
        s,
    ]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    assert_eq!(
        assert_valid(Command::ModelReuse, &out)["status"],
        "rewritten"
    );

    // --query-file with positional model
    let (out, err, code) = cli(&["model-reuse", "--query-file", q, model_sql, "--schema", s]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    assert_eq!(
        assert_valid(Command::ModelReuse, &out)["status"],
        "rewritten"
    );

    // positional query with --model-file
    let (out, err, code) = cli(&["model-reuse", query_sql, "--model-file", m, "--schema", s]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    assert_eq!(
        assert_valid(Command::ModelReuse, &out)["status"],
        "rewritten"
    );

    // Conflicts are rejected cleanly without echoing SQL
    let (out, err, code) = cli(&[
        "model-reuse",
        "SELECT secret_col FROM secret_tbl",
        "--query-file",
        q,
        "--model-file",
        m,
    ]);
    assert_ne!(code, Some(0), "{err}\n{out}");
    assert!(!err.contains("secret_col") && !out.contains("secret_col"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn consolidate_surfaces_sanitized_error_codes() {
    let dir = std::env::temp_dir().join(format!(
        "kumosql_cli_consolidate_err_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("definitions")).unwrap();
    std::fs::write(
        dir.join("workflow_settings.yaml"),
        "defaultProject: proj\ndefaultDataset: ds\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("definitions/items.sqlx"),
        "config { type: \"table\", schema: \"ds\", name: \"items\" }\nSELECT id, amount FROM `proj.raw.orders` WHERE note = 'private_literal'\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("definitions/orders.sqlx"),
        "config { type: \"table\", schema: \"ds\", name: \"orders\" }\nSELECT id FROM ${ref(\"items\")}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("definitions/orphan.sqlx"),
        "config { type: \"table\", schema: \"ds\", name: \"orphan\" }\nSELECT id FROM `proj.raw.orders`\n",
    )
    .unwrap();
    let p = dir.to_str().unwrap();

    let (out, err, code) = cli(&[
        "consolidate",
        p,
        "--table",
        "items",
        "--target",
        "does_not_exist",
    ]);
    assert_ne!(code, Some(0), "{err}\n{out}");
    let combined = format!("{out}\n{err}");
    assert!(combined.contains("unresolved_target"), "{combined}");
    assert!(!combined.contains("private_literal"), "{combined}");

    let (out, err, code) = cli(&["consolidate", p, "--table", "orphan", "--target", "orders"]);
    assert_ne!(code, Some(0), "{err}\n{out}");
    let combined = format!("{out}\n{err}");
    assert!(combined.contains("unreferenced_table"), "{combined}");
    assert!(!combined.contains("private_literal"), "{combined}");

    // a model outside the fold still reads a folded table: the refusal names it, in the JSON
    // error document and in the message on stderr, still without any SQL
    for (name, column) in [("report_a", "id"), ("report_b", "amount")] {
        std::fs::write(
            dir.join(format!("definitions/{name}.sqlx")),
            format!("config {{ type: \"table\", schema: \"ds\", name: \"{name}\" }}\nSELECT {column} FROM ${{ref(\"items\")}}\n"),
        )
        .unwrap();
    }
    let (out, err, code) = cli(&["consolidate", p, "--table", "items", "--target", "orders"]);
    assert_eq!(code, Some(2), "{err}\n{out}");
    let doc: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(doc["schema"], "kumosql/error/v1");
    let message = doc["error"]["message"].as_str().unwrap();
    assert_eq!(
        message,
        "could not build a consolidation proposal (still_read_outside): a table to fold is still read by a model outside the fold: proj.ds.items is still read by proj.ds.report_a, proj.ds.report_b, which are not part of the fold"
    );
    assert!(err.contains(message), "{err}");
    assert!(!out.contains("private_literal") && !err.contains("private_literal"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reconcile_sql_checks_identical_tables_before_requiring_schema() {
    let (out, err, code) = cli(&[
        "reconcile-sql",
        "--left",
        "proj.ds.orders",
        "--right",
        "proj.ds.orders",
        "--key",
        "id",
    ]);
    assert_ne!(code, Some(0), "{err}\n{out}");
    let combined = format!("{out}\n{err}");
    assert!(
        combined.contains("--left and --right must name different tables"),
        "{combined}"
    );
}

#[test]
fn period_calendar_violation_sql_has_zero_tie_findings() {
    let dir =
        std::env::temp_dir().join(format!("kumosql_cli_calendar_ties_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let sources = [
        ("iso_week", serde_json::json!({"type": "iso_week"})),
        (
            "fiscal_year_starts",
            serde_json::json!({
                "type": "fiscal_year_starts",
                "year_starts": ["2024-01-01", "2024-12-30", "2025-12-29"]
            }),
        ),
        (
            "table",
            serde_json::json!({
                "type": "table",
                "table": "proj.ds.calendar",
                "key": "period_key",
                "start": "period_start",
                "end": "period_end",
                "period_value": "date"
            }),
        ),
    ];

    for (label, calendar) in sources {
        let spec = serde_json::json!({
            "request": "kumosql/business-checks-request/v1",
            "checks": [
                {
                    "id": "cov",
                    "check": "period_calendar",
                    "rule": "coverage",
                    "table": "proj.ds.orders",
                    "period": "order_date",
                    "calendar": calendar,
                    "from": "2024-01-01",
                    "to": "2024-03-31"
                },
                {
                    "id": "dup",
                    "check": "period_calendar",
                    "rule": "duplicates",
                    "table": "proj.ds.orders",
                    "period": "order_date",
                    "entity": ["customer_id"],
                    "calendar": calendar
                },
                {
                    "id": "cont",
                    "check": "period_calendar",
                    "rule": "continuity",
                    "table": "proj.ds.orders",
                    "period": "order_date",
                    "entity": ["customer_id"],
                    "calendar": calendar
                },
                {
                    "id": "fresh",
                    "check": "period_calendar",
                    "rule": "freshness",
                    "table": "proj.ds.orders",
                    "period": "order_date",
                    "calendar": calendar,
                    "max_lag": 2
                }
            ]
        });
        let spec_path = dir.join(format!("{label}.json"));
        std::fs::write(&spec_path, spec.to_string()).unwrap();
        let (out, err, code) = cli(&["business-checks", spec_path.to_str().unwrap()]);
        assert_eq!(code, Some(0), "{label}: {err}\n{out}");
        let doc: Value = serde_json::from_str(&out).unwrap();
        for check in doc["checks"].as_array().unwrap() {
            let sql = check["sql"].as_str().unwrap();
            let (chk_out, chk_err, chk_code) = cli(&["check", sql]);
            assert_eq!(chk_code, Some(0), "{label}: {chk_err}\n{chk_out}\n{sql}");
            let chk_doc: Value = serde_json::from_str(&chk_out).unwrap();
            let findings = chk_doc["ties"]["findings"].as_array().unwrap();
            assert!(
                findings.is_empty(),
                "{label} ({}) produced tie findings: {findings:?}\n{sql}",
                check["description"]
            );
            assert!(
                chk_doc["ties"]["unsupported"].is_null(),
                "{label} ({}) was unsupported by tie check: {chk_doc}\n{sql}",
                check["description"]
            );
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn model_reuse_unsupported_reason_does_not_echo_input_identifiers() {
    let cases = [
        (
            vec![
                "model-reuse",
                "WITH secret_cte_alpha AS (SELECT id FROM `proj.ds.orders` GROUP BY id) SELECT id FROM secret_cte_alpha",
                "WITH secret_cte_beta AS (SELECT id FROM `proj.ds.customers` GROUP BY id) SELECT id FROM secret_cte_beta",
            ],
            "unsupported",
            vec![
                "secret_cte_alpha",
                "secret_cte_beta",
                "proj.ds.orders",
                "proj.ds.customers",
            ],
        ),
        (
            vec![
                "model-reuse",
                "WITH secret_cte_rand AS (SELECT id, RAND() AS r FROM `proj.ds.orders`) SELECT a.id FROM secret_cte_rand a JOIN secret_cte_rand b ON a.id = b.id",
                "SELECT id FROM `proj.ds.orders`",
            ],
            "no_rewrite",
            vec!["secret_cte_rand", "proj.ds.orders"],
        ),
        (
            vec![
                "model-reuse",
                "--model-name",
                "secret_tbl_name",
                "SELECT id FROM `proj.ds.secret_tbl_name`",
                "SELECT id FROM `proj.ds.secret_tbl_name`",
            ],
            "unsupported",
            vec!["secret_tbl_name"],
        ),
    ];
    for (args, expected_status, forbidden) in cases {
        let (out, err, code) = cli(&args);
        assert_eq!(code, Some(0), "{args:?}: {err}\n{out}");
        let doc: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(doc["status"], expected_status, "{args:?}: {doc}");
        let reason = doc["reason"].as_str().unwrap();
        for tok in forbidden {
            assert!(!reason.contains(tok), "reason leaked {tok:?}: {reason}");
        }
    }
}

#[test]
pub(crate) fn admit_execution_lets_minimize_rely_on_stable_calls_and_bad_categories_are_refused() {
    let stable = kumosql_prover::volatile::STABLE_QUERY_ASSUMPTION;
    let tables = serde_json::json!({
        "recent": "SELECT order_id, amount, CURRENT_DATE() AS as_of FROM shop.orders WHERE amount > 0",
        "report": "SELECT order_id, as_of FROM recent",
    });
    let (dir, _) = write_config("admit", "");
    let path = dir.join("tables.json");
    std::fs::write(&path, tables.to_string()).unwrap();
    let t = path.to_str().unwrap();

    let (out, err, code) = cli(&["minimize", t, "--protect", "report", "--admit", "universal"]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let strict = assert_valid(Command::Minimize, &out);
    assert_eq!(strict["moves"].as_array().unwrap().len(), 0, "{strict}");

    let (out, err, code) = cli(&[
        "minimize",
        t,
        "--protect",
        "report",
        "--admit",
        "universal,execution",
    ]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let admitted = assert_valid(Command::Minimize, &out);
    assert!(
        !admitted["moves"].as_array().unwrap().is_empty(),
        "{admitted}"
    );
    let assumptions = admitted["proofs"]["report"]["assumptions"]
        .as_array()
        .unwrap();
    assert!(assumptions.iter().any(|a| a == stable), "{admitted}");

    let project = parity_fixtures().join("project");
    let p = project.to_str().unwrap();
    for bad in ["user", "nonsense"] {
        for args in [
            vec!["minimize", t, "--protect", "report", "--admit", bad],
            vec!["reduce", p, "--keep", "sales_daily", "--admit", bad],
            vec![
                "verify",
                "--base",
                p,
                "--head",
                p,
                "--keep",
                "sales_daily",
                "--admit",
                bad,
            ],
            vec!["apply-plan", p, "--plan", t, "--admit", bad],
        ] {
            let (out, err, code) = cli(&args);
            assert_eq!(code, Some(2), "{args:?}: {out}\n{err}");
            let doc: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(doc["error"]["kind"], "bad_arguments", "{args:?}: {doc}");
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_asserted_unique_key_is_not_read_as_the_incremental_merge_key() {
    // every run reads the whole source again, so appending and merging differ
    let body = "SELECT order_id, amount FROM ${ref(\"orders\")}\n";
    let run = |config: &str| {
        let sqlx = format!("config {{ type: \"incremental\"{config} }}\n{body}");
        let (out, err, code) = cli(&[
            "incremental",
            "--sqlx",
            &sqlx,
            "--seeds",
            "3",
            "--batches",
            "2",
        ]);
        assert_eq!(code, Some(0), "{err}\n{out}");
        assert_valid(Command::Incremental, &out)["models"].clone()
    };
    // Dataform appends without a top-level `uniqueKey`; an assertion only checks afterwards
    let appended = run("");
    assert_eq!(run(", assertions: { uniqueKey: [\"order_id\"] }"), appended);
    assert_ne!(run(", uniqueKey: [\"order_id\"]"), appended);
}

#[test]
fn table_profile_does_not_compare_rows_filtered_by_a_volatile_call() {
    for call in ["CURRENT_USER()", "GENERATE_UUID()"] {
        let sql = format!("SELECT id FROM orders WHERE owner = {call}");
        let (out, err, code) = cli(&["table-profile", "--sql", &sql]);
        assert_eq!(code, Some(0), "{err}\n{out}");
        assert!(out.contains("non_deterministic_filter"), "{call}: {out}");
    }
}

#[test]
fn advisor_reports_that_storing_a_tie_dependent_view_changes_results() {
    let dir = std::env::temp_dir().join(format!("kumosql_cli_advisor_ties_{}", std::process::id()));
    let definitions = dir.join("definitions");
    std::fs::create_dir_all(&definitions).unwrap();
    std::fs::write(
        dir.join("workflow_settings.yaml"),
        "defaultProject: proj\ndefaultDataset: core\ndefaultLocation: US\n",
    )
    .unwrap();
    std::fs::write(
        definitions.join("latest.sqlx"),
        "config { type: \"view\" }\nSELECT customer_id, ANY_VALUE(status) AS status FROM `proj.raw.orders` GROUP BY customer_id\n",
    )
    .unwrap();
    let jobs = dir.join("jobs.json");
    std::fs::write(
        &jobs,
        r#"[{"job_id": "j", "referenced_tables": ["proj.core.latest"], "total_bytes_billed": 25000000}]"#,
    )
    .unwrap();
    let (out, err, code) = cli(&[
        "advisor",
        dir.to_str().unwrap(),
        "--jobs",
        jobs.to_str().unwrap(),
    ]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(Command::Advisor, &out);
    let labels = serde_json::to_string(&doc).unwrap();
    assert!(labels.contains("changes_results"), "{out}");
    assert!(labels.contains("ANY_VALUE"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every command reads files through one bounded reader and keeps its own error kind.
#[test]
fn a_file_that_is_not_utf8_keeps_each_commands_error_kind() {
    let path = std::env::temp_dir().join(format!("kumosql-not-utf8-{}.json", std::process::id()));
    std::fs::write(&path, [0xff, 0xfe]).unwrap();
    let file = path.to_str().unwrap();
    for (args, kind) in [
        (&["view-candidates", "--workload", file], "bad_input"),
        (&["replay", file, "--offline"], "not_readable"),
    ] {
        let (out, err, code) = cli(args);
        assert_eq!(code, Some(2), "{args:?}: {out}\n{err}");
        let doc: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(doc["error"]["kind"], kind, "{doc:#}");
        let message = doc["error"]["message"].as_str().unwrap();
        assert!(message.ends_with("is not UTF-8 text"), "{message}");
    }
    let _ = std::fs::remove_file(path);
}

#[test]
fn a_table_dataform_does_not_run_is_neither_folded_nor_pasted_into_a_reader() {
    for disabled in ["true", "dataform.projectConfig.vars.off === \"yes\""] {
        let dir = std::env::temp_dir().join(format!(
            "kumosql_cli_disabled_{}_{}",
            disabled.len(),
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("definitions")).unwrap();
        let write = |path: &str, text: &str| std::fs::write(dir.join(path), text).unwrap();
        write(
            "workflow_settings.yaml",
            "defaultProject: p\ndefaultDataset: d\n",
        );
        write(
            "definitions/orders.sqlx",
            "config { type: \"declaration\", database: \"p\", schema: \"raw\", name: \"orders\" }\n",
        );
        write(
            "definitions/stg_orders.sqlx",
            &format!("config {{ type: \"table\", disabled: {disabled} }}\nSELECT id, amount FROM ${{ref(\"orders\")}} WHERE amount > 0\n"),
        );
        write(
            "definitions/fct_orders.sqlx",
            "config { type: \"table\" }\nSELECT id, amount FROM ${ref(\"stg_orders\")}\n",
        );
        let p = dir.to_str().unwrap();
        let (out, err, code) = cli(&["reduce", p, "--keep", "fct_orders", "--no-config"]);
        assert_eq!(code, Some(0), "{err}\n{out}");
        let doc = assert_valid(Command::Reduce, &out);
        assert_eq!(doc["removed"], serde_json::json!([]), "{doc}");

        let (out, err, code) = cli(&[
            "consolidate",
            p,
            "--table",
            "stg_orders",
            "--target",
            "fct_orders",
        ]);
        assert_eq!(code, Some(2), "{err}\n{out}");
        assert!(err.contains("unsupported_model_kind"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn incremental_sees_the_statement_after_a_comment_that_holds_a_quote() {
    let sqlx = "config { type: \"incremental\" }\nSELECT 1 AS v\npost_operations {\n GRANT SELECT ON TABLE t TO 'a' /* it's */; DELETE FROM t WHERE TRUE;\n}\n";
    let (out, err, code) = cli(&["incremental", "--sqlx", sqlx, "--seeds", "2"]);
    assert_eq!(code, Some(0), "{err}\n{out}");
    let doc = assert_valid(Command::Incremental, &out);
    assert!(out.contains("post_operations that change data"), "{doc:#}");
}

#[test]
fn join_order_offers_no_rewritten_sql_when_the_result_can_vary() {
    let stats = parity_fixtures().join("stats.json");
    let st = stats.to_str().unwrap();
    for (select, rewritten) in [("o.amount", true), ("ANY_VALUE(o.amount)", false)] {
        let sql =
            format!("SELECT {select} FROM orders AS o JOIN customers AS c ON o.customer_id = c.id");
        let (out, err, code) = cli(&["join-order", &sql, "--stats", st]);
        assert_eq!(code, Some(0), "{err}\n{out}");
        let doc = assert_valid(Command::JoinOrder, &out);
        assert_eq!(doc["optimized_sql"].is_string(), rewritten, "{doc:#}");
    }
}
