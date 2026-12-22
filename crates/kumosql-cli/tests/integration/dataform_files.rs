//! `sqlx-config show|edit` and `schedules` through the real binary, over a small Dataform project
//! of its own.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Output};

use kumosql_cli::Command;
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const FILES: [(&str, &str); 7] = [
    (
        "repo/shop/workflow_settings.yaml",
        "defaultProject: shop\ndefaultDataset: mart\n",
    ),
    (
        "repo/shop/definitions/orders.sqlx",
        "config {\r\n  type: \"table\",\r\n  tags: [\"daily\"]\r\n}\r\nSELECT 1 AS id\r\n",
    ),
    (
        "repo/shop/definitions/report.sqlx",
        "config { type: \"view\" }\nSELECT id FROM ${ref(\"orders\")}\n",
    ),
    (
        "repo/shop/definitions/computed.sqlx",
        "config { type: \"table\", bigquery: constants.PRIVATE_NAME }\nSELECT 2 AS id\n",
    ),
    (
        "repo/shop/definitions/check.sqlx",
        "config { type: \"assertion\" }\nSELECT id FROM ${ref(\"orders\")} WHERE id IS NULL\n",
    ),
    (
        "repo/shop/definitions/old/unused.sqlx",
        "config { type: \"table\" }\nSELECT 3 AS id\n",
    ),
    (
        "workflows.json",
        r#"{"workflowConfigs": [
            {"name": "projects/p/locations/l/repositories/shop/workflowConfigs/daily",
             "releaseConfig": "projects/p/locations/l/repositories/shop/releaseConfigs/production",
             "cronSchedule": "0 2 * * *", "timeZone": "UTC",
             "invocationConfig": {"includedTags": ["daily"], "transitiveDependentsIncluded": true}},
            {"name": "projects/p/locations/l/repositories/shop/workflowConfigs/named",
             "releaseConfig": "projects/p/locations/l/repositories/shop/releaseConfigs/production",
             "cronSchedule": "0 3 * * *",
             "invocationConfig": {"includedTargets": [
                {"database": "shop", "schema": "mart_prod", "name": "computed"}]}}]}"#,
    ),
];

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Folder {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-dataform-files")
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
            .arg("--offline")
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

fn paths(list: &Value) -> Vec<&str> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect()
}

#[test]
fn config_values_are_shown_for_the_files_a_condition_selects() {
    let folder = Folder::new("show");
    let shown = folder.document(
        Command::SqlxConfigShow,
        &[
            "sqlx-config",
            "show",
            "repo",
            "tags, labels.team where type in (table, view)",
        ],
        0,
    );
    // the project is found under the repository root
    assert_eq!(shown["project"]["folder"], "shop");
    assert_eq!(shown["files_read"], 5);
    assert_eq!(shown["matched"], 4);
    let file = |name: &str| {
        let files = shown["files"].as_array().unwrap();
        let found = files
            .iter()
            .find(|f| f["path"].as_str().unwrap().ends_with(name));
        found.unwrap()["values"].clone()
    };
    assert_eq!(
        file("orders.sqlx"),
        json!([{"path": "tags", "value": "[\"daily\"]"}, {"path": "labels.team"}])
    );
    assert!(file("computed.sqlx")[1]["unknown"].is_string());

    let some = folder.document(
        Command::SqlxConfigShow,
        &[
            "sqlx-config",
            "show",
            "repo",
            "--files",
            "definitions/old/**",
        ],
        0,
    );
    assert_eq!(paths(&some["files"]), ["definitions/old/unused.sqlx"]);

    // the project's own ignore globs hold here too
    folder.write("kumosql.yaml", "ignore: [old]\n");
    let ignoring = folder.document(Command::SqlxConfigShow, &["sqlx-config", "show", "repo"], 0);
    assert_eq!(ignoring["files_read"], 4);

    let message = folder.refused(&["sqlx-config", "show", "repo", "tags where private_name"]);
    assert!(message.contains("character"), "{message}");
    assert!(!message.contains("private_name"), "{message}");
}

#[test]
fn an_edit_is_planned_then_applied_and_keeps_every_other_byte() {
    let folder = Folder::new("edit");
    let orders = "repo/shop/definitions/orders.sqlx";
    let before = folder.read(orders);
    let edit = ["sqlx-config", "edit", "repo", "labels.team = 'finance'"];
    // the computed block is refused, so the exit status is 3 while the plan is still saved
    let planned = folder.document(
        Command::SqlxConfigEdit,
        &[&edit[..], &["-o", "plan.json"]].concat(),
        3,
    );
    assert_eq!(planned["status"], "planned");
    assert_eq!(planned["saved"], "plan.json");
    assert_eq!(
        paths(&planned["files"]),
        [
            "definitions/old/unused.sqlx",
            "definitions/orders.sqlx",
            "definitions/report.sqlx"
        ]
    );
    assert_eq!(paths(&planned["refused"]), ["definitions/computed.sqlx"]);
    assert_eq!(paths(&planned["skipped"]), ["definitions/check.sqlx"]);
    assert!(planned["files"][1]["diff"]
        .as_str()
        .unwrap()
        .contains("finance"));
    assert_eq!(folder.read(orders), before);
    let message = folder.refused(&[&edit[..], &["-o", "plan.json"]].concat());
    assert!(message.contains("exists"), "{message}");

    // one planned file changes: it is refused, the others are written
    folder.write(
        "repo/shop/definitions/report.sqlx",
        "config { type: \"view\", tags: [\"new\"] }\nSELECT id FROM ${ref(\"orders\")}\n",
    );
    let applied = folder.document(
        Command::SqlxConfigEdit,
        &[
            "sqlx-config",
            "edit",
            "repo",
            "--plan",
            "plan.json",
            "--apply",
        ],
        3,
    );
    assert_eq!(applied["status"], "partly_applied");
    let failed: Vec<&Value> = applied["written"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|w| w["written"] == false)
        .collect();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["path"], "definitions/report.sqlx");
    let after = folder.read(orders);
    assert!(after.contains("finance"), "{after}");
    assert!(after.contains("tags: [\"daily\"]"), "{after}");
    assert!(after.ends_with("SELECT 1 AS id\r\n"), "{after}");
    assert_eq!(after.matches('\n').count(), after.matches("\r\n").count());

    let direct = folder.document(
        Command::SqlxConfigEdit,
        &[
            "sqlx-config",
            "edit",
            "repo",
            "tags += \"weekly\" where name = orders",
            "--apply",
        ],
        0,
    );
    assert_eq!(direct["status"], "applied");
    assert_eq!(
        direct["written"],
        json!([{"path": "definitions/orders.sqlx", "written": true}])
    );
    assert!(folder.read(orders).contains("weekly"));

    let message = folder.refused(&["sqlx-config", "edit", "repo", "private_name"]);
    assert!(!message.contains("private_name"), "{message}");
    folder.write("other.json", "{\"private_name\": 1}");
    let message = folder.refused(&[
        "sqlx-config",
        "edit",
        "repo",
        "--plan",
        "other.json",
        "--apply",
    ]);
    assert!(message.contains("not a sqlx-config plan"), "{message}");
}

#[test]
fn schedules_say_what_runs_when_and_what_never_runs() {
    let folder = Folder::new("schedules");
    let base = ["schedules", "repo", "--workflows", "workflows.json"];
    let plain = folder.document(Command::Schedules, &base, 0);
    assert_eq!(plain["releases_assumed"], true);
    assert_eq!(plain["workflows"][0]["config"], "daily");
    assert_eq!(plain["workflows"][0]["cron"], "0 2 * * *");
    assert_eq!(
        plain["workflows"][0]["models"],
        json!(["shop.mart.check", "shop.mart.orders", "shop.mart.report"])
    );
    // without the release's suffix the named table is not known
    assert_eq!(
        plain["workflows"][1]["unmatched_targets"],
        json!(["shop.mart_prod.computed"])
    );
    assert_eq!(
        plain["unscheduled"],
        json!(["shop.mart.computed", "shop.mart.unused"])
    );

    folder.write(
        "releases.yaml",
        "releaseConfigs:\n  - name: production\n    gitCommitish: main\n    codeCompilationConfig: {schemaSuffix: prod}\n",
    );
    let with_release = [&base[..], &["--releases", "releases.yaml"]].concat();
    let resolved = folder.document(Command::Schedules, &with_release, 0);
    assert_eq!(
        resolved["workflows"][1]["models"],
        json!(["shop.mart.computed"])
    );
    assert_eq!(resolved["unscheduled"], json!(["shop.mart.unused"]));

    let gated = folder.document(
        Command::Schedules,
        &[
            &with_release[..],
            &["--fail-on", "unresolved", "--fail-on", "unscheduled"],
        ]
        .concat(),
        3,
    );
    assert_eq!(gated["gates"][0]["passed"], true);
    assert_eq!(gated["gates"][1]["passed"], false);

    folder.write("bad.json", "{\"private_name\": ");
    let message = folder.refused(&["schedules", "repo", "--workflows", "bad.json"]);
    assert!(message.contains("bad.json is not valid JSON"), "{message}");
}
