//! `asset-index` and `rename-asset` through the real binary, over a small repository of its own:
//! a Dataform project, scheduled SQL, docs, a workbook and job history.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Output};

use kumosql_cli::Command;
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const FILES: [(&str, &str); 8] = [
    (
        "repo/dataform/workflow_settings.yaml",
        "defaultProject: acme-core\ndefaultDataset: sales\n",
    ),
    (
        "repo/dataform/definitions/raw.sqlx",
        "config { type: \"declaration\", database: \"acme-core\", schema: \"raw\", name: \"orders_raw\" }\n",
    ),
    (
        "repo/dataform/definitions/orders.sqlx",
        "config { type: \"table\", labels: { owner: \"sales-data\" } }\nSELECT order_id, amount * 2 AS doubled FROM ${ref(\"orders_raw\")}\n",
    ),
    (
        "repo/dataform/definitions/order_facts.sqlx",
        "config { type: \"table\" }\nSELECT order_id, doubled FROM ${ref(\"orders\")}\n-- legacy: acme-core.sales.orders\n",
    ),
    (
        "repo/dataform/compiled/order_facts.sql",
        "SELECT order_id FROM `acme-core`.`sales`.`orders`\n",
    ),
    (
        "repo/jobs/nightly.sql",
        "CREATE OR REPLACE TABLE `acme-core.marts.order_counts` AS\nSELECT COUNT(*) AS n FROM `acme-core.sales.orders`;\n",
    ),
    (
        "repo/docs/tables.md",
        "# Tables\n\nQuery `acme-core.sales.orders`.\n",
    ),
    (
        "jobs.json",
        r#"[{"project_id": "acme-bi", "job_id": "j1", "user_email": "ana@acme.example",
             "creation_time": "2026-09-01T08:00:00Z", "statement_type": "SELECT",
             "query": "SELECT secret_literal FROM `acme-core.sales.orders`",
             "referenced_tables": [{"project_id": "acme-core", "dataset_id": "sales", "table_id": "orders"}]}]"#,
    ),
];

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Folder {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-asset-index")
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

    fn spawn(&self, args: &[&str]) -> Output {
        Process::new(BIN)
            .current_dir(&self.0)
            .args(args)
            .args(["--offline"])
            .env("KUMOSQL_HOME", self.0.join("home"))
            .output()
            .unwrap()
    }

    fn document(&self, command: Command, args: &[&str], code: i32) -> Value {
        let out = self.spawn(args);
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

    fn ok(&self, command: Command, args: &[&str]) -> Value {
        self.document(command, args, 0)
    }

    fn refused(&self, args: &[&str]) -> String {
        let out = self.spawn(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let document: Value = serde_json::from_slice(&out.stdout).unwrap();
        document["error"]["message"].as_str().unwrap().to_string()
    }

    /// Everything but the job history, in `assets.json`.
    fn build(&self) -> Value {
        self.ok(
            Command::AssetIndexAdd,
            &[
                "asset-index",
                "add",
                "--dataform",
                "repo/dataform",
                "--sql-jobs",
                "repo/jobs",
                "--docs",
                "repo/docs",
                "--project",
                "acme-core",
                "--no-git",
                "--index",
                "assets.json",
            ],
        )
    }

    fn ask(&self, args: &[&str]) -> Value {
        let mut all = vec!["asset-index", "ask"];
        all.extend_from_slice(args);
        all.extend(["--index", "assets.json"]);
        self.ok(Command::AssetIndexAsk, &all)["answer"].clone()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn an_index_answers_who_reads_writes_owns_and_names_a_table() {
    let folder = Folder::new("ask");
    let built = folder.build();
    let kinds: Vec<&str> = built["added"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["dataform", "sql_jobs", "docs"]);
    assert!(built["references"]["references"].as_u64().unwrap() > 0);

    let readers = folder.ask(&["readers", "sales.orders"]);
    let text = readers.to_string();
    assert!(text.contains("order_facts"), "{readers:#}");
    assert!(text.contains("nightly"), "{readers:#}");
    assert!(!readers["unknown"].as_array().unwrap().is_empty());
    let writers = folder.ask(&["writers", "orders"]);
    assert!(writers.to_string().contains("orders.sqlx"), "{writers:#}");
    let owner = folder.ask(&["owner", "sales.orders"]);
    assert!(owner.to_string().contains("sales-data"), "{owner:#}");
    let defined = folder.ask(&["where-defined", "doubled"]);
    assert!(defined.to_string().contains("amount"), "{defined:#}");
    let named = folder.ask(&["references", "sales.orders", "--kind", "framework_ref"]);
    assert!(named.to_string().contains("order_facts.sqlx"), "{named:#}");
    folder.ask(&["freshness", "sales.orders"]);

    let show = folder.ok(
        Command::AssetIndexShow,
        &[
            "asset-index",
            "show",
            "--tables",
            "order_",
            "--index",
            "assets.json",
        ],
    );
    assert_eq!(show["sources"].as_array().unwrap().len(), 3);
    let tables: Vec<&str> = show["matching_tables"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["table"].as_str().unwrap())
        .collect();
    assert_eq!(
        tables,
        [
            "acme-core.marts.order_counts",
            "acme-core.sales.order_facts"
        ]
    );

    let message = folder.refused(&[
        "asset-index",
        "ask",
        "owner",
        "private_name",
        "--index",
        "assets.json",
    ]);
    assert!(message.contains("not in the asset index"), "{message}");
    assert!(!message.contains("private_name"), "{message}");
}

#[test]
fn job_history_adds_readers_and_no_query_text() {
    let folder = Folder::new("history");
    folder.build();
    folder.ok(
        Command::AssetIndexAdd,
        &[
            "asset-index",
            "add",
            "--job-history",
            "jobs.json",
            "--covers",
            "acme-bi",
            "--unavailable",
            "acme-ml=no access",
            "--index",
            "assets.json",
        ],
    );
    let saved = folder.read("assets.json");
    assert!(!saved.contains("secret_literal"));
    let redacted = folder.ask(&["readers", "sales.orders", "--outside-project"]);
    assert!(redacted.to_string().contains("acme-bi"), "{redacted:#}");
    assert!(redacted.to_string().contains("acme-ml"), "{redacted:#}");
    assert!(!redacted.to_string().contains("ana@"), "{redacted:#}");
    let shown = folder.ask(&["readers", "sales.orders", "--principals", "show"]);
    assert!(shown.to_string().contains("ana@acme.example"), "{shown:#}");
}

#[test]
fn a_source_that_fails_leaves_the_index_as_it_was() {
    let folder = Folder::new("atomic");
    folder.write("bad.csv", "not,a,job\n1,2,3\n");
    let args = [
        "asset-index",
        "add",
        "--docs",
        "repo/docs",
        "--reports",
        "bad.csv",
        "--index",
        "new/assets.json",
    ];
    let message = folder.refused(&args);
    assert!(
        message.contains("not a report dependency file"),
        "{message}"
    );
    assert!(!folder.0.join("new").exists());

    folder.build();
    let before = folder.read("assets.json");
    let mut again = args;
    again[7] = "assets.json";
    folder.refused(&again);
    assert_eq!(folder.read("assets.json"), before);

    // a source that is gone keeps what it said
    fs::remove_dir_all(folder.0.join("repo/docs")).unwrap();
    let refreshed = folder.ok(
        Command::AssetIndexRefresh,
        &["asset-index", "refresh", "--index", "assets.json"],
    );
    assert_eq!(refreshed["kept"], 1);
    assert_eq!(refreshed["sources"].as_array().unwrap().len(), 3);

    let message = folder.refused(&["asset-index", "add", "--index", "assets.json"]);
    assert!(message.contains("at least one source"), "{message}");
    let message = folder.refused(&["asset-index", "show"]);
    assert!(message.contains("kumosql asset-index add"), "{message}");
}

#[test]
fn a_rename_is_planned_then_applied_then_checked() {
    let folder = Folder::new("rename");
    folder.build();
    let names = ["rename-asset", "sales.orders", "orders_v2"];
    let index = ["--index", "assets.json"];
    let before = folder.read("repo/dataform/definitions/order_facts.sqlx");

    let planned = folder.ok(
        Command::RenameAsset,
        &[&names[..], &index, &["-o", "plan.json"]].concat(),
    );
    assert_eq!(planned["status"], "planned");
    assert_eq!(planned["saved"], "plan.json");
    assert!(planned["plan"]["summary"]["edits"].as_u64().unwrap() >= 3);
    assert_eq!(
        folder.read("repo/dataform/definitions/order_facts.sqlx"),
        before
    );
    let message = folder.refused(&[&names[..], &index, &["-o", "plan.json"]].concat());
    assert!(message.contains("exists"), "{message}");

    let left = folder.document(
        Command::RenameAsset,
        &[&names[..], &index, &["--check"]].concat(),
        3,
    );
    assert_eq!(left["status"], "checked");
    assert_eq!(left["check"]["passed"], false);

    let applied = folder.ok(
        Command::RenameAsset,
        &[
            "rename-asset",
            "--plan",
            "plan.json",
            "--apply",
            "--ignore-generated",
        ],
    );
    assert_eq!(applied["status"], "applied");
    assert!(applied.get("plan").is_none());
    let after = folder.read("repo/dataform/definitions/order_facts.sqlx");
    assert!(after.contains("${ref(\"orders_v2\")}"), "{after}");
    assert!(after.contains("acme-core.sales.orders_v2"), "{after}");
    assert!(folder
        .0
        .join("repo/dataform/definitions/orders_v2.sqlx")
        .exists());
    assert!(folder.read("repo/docs/tables.md").contains("orders_v2"));
    folder.ok(
        Command::RenameAsset,
        &[
            "rename-asset",
            "--plan",
            "plan.json",
            "--check",
            "--ignore-generated",
        ],
    );

    // the files changed since the plan was made
    let refused = folder.document(
        Command::RenameAsset,
        &["rename-asset", "--plan", "plan.json", "--apply"],
        3,
    );
    assert_eq!(refused["status"], "refused");
    assert_eq!(
        folder.read("repo/dataform/definitions/order_facts.sqlx"),
        after
    );
}

#[test]
fn a_rename_reads_files_changed_since_the_index_was_saved() {
    let folder = Folder::new("rescan");
    folder.build();
    folder.write(
        "repo/dataform/definitions/late.sqlx",
        "config { type: \"view\" }\nSELECT 1 AS one FROM ${ref(\"orders\")}\n",
    );
    let saved = folder.read("assets.json");
    let out = folder.spawn(&[
        "rename-asset",
        "sales.orders",
        "orders_v2",
        "--index",
        "assets.json",
        "--format",
        "text",
    ]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(0), "{text}");
    assert!(text.starts_with("RENAME PLAN"), "{text}");
    assert!(text.contains("late.sqlx"), "{text}");
    assert_eq!(folder.read("assets.json"), saved);

    let message = folder.refused(&["rename-asset", "sales.orders", "--index", "assets.json"]);
    assert!(message.contains("pairs"), "{message}");
    let message = folder.refused(&[
        "rename-asset",
        "sales.private_name",
        "x",
        "--index",
        "assets.json",
    ]);
    assert!(message.contains("kumosql asset-index"), "{message}");
    assert!(!message.contains("private_name"), "{message}");
}
