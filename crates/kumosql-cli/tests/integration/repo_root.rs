//! A repository root as the project folder: the Dataform project is found below it, the folders
//! skipped are listed, and a read error names its path. Documents are checked against the
//! published schemas.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

struct Repo(PathBuf);

impl Repo {
    fn new(name: &str) -> Repo {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-repo-root-tests")
            .join(format!("{name}-{}", std::process::id()));
        if dir.exists() {
            fs::remove_dir_all(&dir).unwrap();
        }
        fs::create_dir_all(dir.join(".git")).unwrap();
        let repo = Repo(dir);
        repo.write("analytics/workflow_settings.yaml", "defaultDataset: shop\n");
        repo.write(
            "analytics/definitions/orders.sqlx",
            "config { type: \"declaration\", schema: \"raw\", name: \"orders\" }",
        );
        repo.write(
            "analytics/definitions/fct_sales.sqlx",
            "config { type: \"table\" }\nSELECT customer_id, SUM(amount) AS revenue\nFROM ${ref(\"orders\")}\nGROUP BY customer_id",
        );
        repo.write("node_modules/left_pad/definitions/x.sqlx", "select 1");
        repo.write(".github/workflows/ci.yaml", "name: ci");
        repo.write("docs/site/index.html", "<html></html>");
        repo
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.0.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn run(&self, args: &[&str]) -> (i32, String, Value) {
        let out = Command::new(BIN)
            .args(args)
            .current_dir(&self.0)
            .env_remove("RUST_BACKTRACE")
            .stdin(Stdio::null())
            .output()
            .expect("kumosql binary runs");
        let stdout = String::from_utf8(out.stdout).unwrap();
        let doc = serde_json::from_str(&stdout).unwrap_or(Value::Null);
        (out.status.code().unwrap(), stdout, doc)
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn validate(command: &str, doc: &Value) {
    let out = Command::new(BIN)
        .args(["schema", command])
        .output()
        .expect("kumosql binary runs");
    let schema: Value = serde_json::from_slice(&out.stdout).unwrap();
    let validator = jsonschema::validator_for(&schema).expect("schema compiles");
    let errors: Vec<String> = validator
        .iter_errors(doc)
        .map(|e| format!("{e} at {}", e.instance_path()))
        .collect();
    assert!(errors.is_empty(), "{command}: {}\n{doc}", errors.join("\n"));
}

#[test]
fn untangle_from_a_repository_root_reports_where_the_project_is() {
    let repo = Repo::new("untangle");
    let (code, stdout, doc) = repo.run(&["untangle", "."]);
    assert_eq!(code, 0, "{stdout}");
    assert_eq!(doc["project"]["folder"], "analytics");
    assert_eq!(doc["project"]["ignored"]["count"], 3);
    assert!(doc["unread"].as_array().unwrap().is_empty());
    validate("untangle", &doc);
    assert!(!stdout.contains('\\'), "forward slashes only: {stdout}");
}

#[test]
fn the_config_file_adds_ignore_globs_and_lists_the_folders() {
    let repo = Repo::new("ignore");
    repo.write("kumosql.yaml", "ignore: [docs/site]\n");
    let (code, stdout, doc) = repo.run(&["actions", "."]);
    assert_eq!(code, 0, "{stdout}");
    let folders = doc["project"]["ignored"]["folders"].as_array().unwrap();
    assert_eq!(doc["project"]["ignored"]["count"], folders.len());
    assert!(folders
        .iter()
        .any(|f| f["path"] == "docs/site" && f["reason"] == "ignore pattern \"docs/site\""));
    validate("actions", &doc);
    let (code, _, config) = repo.run(&["config", "--explain"]);
    assert_eq!(code, 0);
    assert_eq!(config["settings"]["ignore"][0], "docs/site");
    assert_eq!(config["origins"]["ignore"], "file");
    validate("config", &config);
}

#[test]
fn several_projects_are_refused_with_the_list() {
    let repo = Repo::new("several");
    repo.write("reporting/dataform.json", "{}");
    let (code, _, doc) = repo.run(&["actions", "."]);
    assert_eq!(code, 2);
    assert_eq!(doc["schema"], "kumosql/error/v1");
    assert_eq!(doc["error"]["kind"], "bad_input");
    assert!(doc["error"]["message"]
        .as_str()
        .unwrap()
        .contains("analytics, reporting"));
    validate("error", &doc);
    // Naming the folder is the way out.
    let (code, _, doc) = repo.run(&["actions", "analytics"]);
    assert_eq!(code, 0);
    assert_eq!(doc["project"]["folder"], ".");
}

#[test]
fn an_unreadable_file_gives_an_error_document_that_names_the_path() {
    let repo = Repo::new("unreadable");
    // A folder where the settings file belongs cannot be read on any platform.
    fs::create_dir_all(repo.0.join("analytics/dataform.json")).unwrap();
    let (code, stdout, doc) = repo.run(&["untangle", "."]);
    assert_eq!(code, 2, "{stdout}");
    assert_eq!(doc["schema"], "kumosql/error/v1");
    assert_eq!(doc["error"]["kind"], "not_readable");
    let message = doc["error"]["message"].as_str().unwrap();
    assert!(message.contains("analytics/dataform.json"), "{message}");
    assert!(
        !message.contains(repo.0.to_string_lossy().as_ref()),
        "{message}"
    );
    validate("error", &doc);
}

#[cfg(unix)]
#[test]
fn a_file_without_read_permission_is_named_with_permission_denied() {
    use std::os::unix::fs::PermissionsExt;
    let repo = Repo::new("chmod");
    let file = repo.0.join("analytics/workflow_settings.yaml");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::File::open(&file).is_ok() {
        return;
    }
    let (code, _, doc) = repo.run(&["untangle", "."]);
    assert_eq!(code, 2);
    let message = doc["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("analytics/workflow_settings.yaml"),
        "{message}"
    );
    assert!(message.contains("permission denied"), "{message}");
}
