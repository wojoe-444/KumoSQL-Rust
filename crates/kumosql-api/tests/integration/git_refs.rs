//! `change-report` and `untangle --compare` read git revisions straight from the object store.
//!
//! Each test builds a throwaway repository with invented files and skips when `git` is not on
//! PATH. Nothing here touches the network or the user's git configuration.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::{run, Request};
use serde_json::Value;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

struct Repo(PathBuf);

impl Repo {
    fn new() -> Repo {
        let dir = std::env::temp_dir().join(format!(
            "kumosql-git-refs-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = Repo(dir);
        repo.git(&["init", "-q"]);
        repo
    }

    fn git(&self, args: &[&str]) -> String {
        let output = Command::new("git")
            .args([
                "-c",
                "user.name=Test Author",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.autocrlf=false",
            ])
            .args(args)
            .current_dir(&self.0)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?} failed");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.0.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn commit(&self, message: &str, tag: &str) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", message]);
        self.git(&["tag", tag]);
        self.git(&["rev-parse", "HEAD"])
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const SETTINGS: &str = "defaultDataset: shop\n";

fn sales(amount: u32) -> String {
    format!("config {{ type: \"table\" }}\nselect 1 as id, {amount} as amount\n")
}

/// `<prefix>workflow_settings.yaml` and `fct_sales.sqlx`, committed as `v1` then `v2`.
fn two_versions(prefix: &str) -> (Repo, String, String) {
    let repo = Repo::new();
    repo.write(&format!("{prefix}workflow_settings.yaml"), SETTINGS);
    repo.write(&format!("{prefix}definitions/fct_sales.sqlx"), &sales(10));
    let v1 = repo.commit("first", "v1");
    repo.write(&format!("{prefix}definitions/fct_sales.sqlx"), &sales(20));
    let v2 = repo.commit("second", "v2");
    (repo, v1, v2)
}

fn change_report(base: &Path, head: &Path, repo: Option<&Path>) -> (i32, Value) {
    let output = run(
        &Request::ChangeReport {
            costs: None,
            base: base.to_path_buf(),
            head: head.to_path_buf(),
            repo: repo.map(Path::to_path_buf),
            base_compiled: None,
            head_compiled: None,
            schema: None,
            usage: Vec::new(),
            cost: Default::default(),
            gates: Default::default(),
            overlaps: false,
        },
        false,
    );
    (
        output.exit_code,
        serde_json::from_str(&output.stdout).unwrap(),
    )
}

fn untangle(project: &Path, compare: &Path, repo: Option<&Path>) -> (i32, Value) {
    let output = run(
        &Request::Untangle {
            project_dir: project.to_path_buf(),
            compiled: None,
            compare_dir: Some(compare.to_path_buf()),
            compare_compiled: None,
            repo: repo.map(Path::to_path_buf),
            usage: Vec::new(),
            generated_tags: Vec::new(),
            generated_paths: Vec::new(),
            options: Default::default(),
            schema: None,
        },
        false,
    );
    (
        output.exit_code,
        serde_json::from_str(&output.stdout).unwrap(),
    )
}

/// Every file under `.git` with its size and modification time.
fn git_dir_state(repo: &Repo) -> Vec<(String, u64, std::time::SystemTime)> {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<(String, u64, std::time::SystemTime)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let meta = entry.metadata().unwrap();
            if meta.is_dir() {
                walk(&entry.path(), root, out);
            } else {
                out.push((
                    entry
                        .path()
                        .strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                    meta.len(),
                    meta.modified().unwrap(),
                ));
            }
        }
    }
    let root = repo.path(".git");
    let mut out = Vec::new();
    walk(&root, &root, &mut out);
    out.sort();
    out
}

#[test]
fn two_commits_compare_by_ref_and_record_their_commit_ids() {
    if !git_available() {
        return;
    }
    let (repo, v1, v2) = two_versions("");
    let (code, doc) = change_report(Path::new("v1"), Path::new("v2"), Some(&repo.0));
    assert_eq!(code, 0, "{doc}");
    let changes = doc["changes"].as_array().unwrap();
    assert_eq!(changes.len(), 1, "{doc}");
    assert!(changes[0]["model"].as_str().unwrap().contains("fct_sales"));
    assert_eq!(changes[0]["kind"], "modified");
    let snapshots = &doc["snapshots"];
    assert_eq!(snapshots["base"]["kind"], "git");
    assert_eq!(snapshots["base"]["ref"], "v1");
    assert_eq!(snapshots["base"]["commit"], v1);
    assert_eq!(snapshots["base"]["working_tree_ignored"], true);
    assert_eq!(snapshots["head"]["commit"], v2);
    assert_eq!(doc["project"]["folder"], ".");
}

#[test]
fn the_working_tree_is_ignored() {
    if !git_available() {
        return;
    }
    let (repo, _, v2) = two_versions("");
    // An edit of a tracked file, an untracked model and an ignored one: none of it is read.
    repo.write("definitions/fct_sales.sqlx", &sales(999));
    repo.write("definitions/untracked.sqlx", &sales(1));
    repo.write(".gitignore", "ignored.sqlx\n");
    repo.write("definitions/ignored.sqlx", &sales(2));
    let (code, doc) = change_report(Path::new("v2"), Path::new("HEAD"), Some(&repo.0));
    assert_eq!(code, 0, "{doc}");
    assert_eq!(doc["changes"].as_array().unwrap().len(), 0, "{doc}");
    assert_eq!(doc["snapshots"]["head"]["commit"], v2);
    assert_eq!(doc["snapshots"]["head"]["working_tree_ignored"], true);

    // The same tree as a folder does see them, and says so.
    let (code, doc) = change_report(&repo.0, Path::new("HEAD"), None);
    assert_eq!(code, 0, "{doc}");
    assert_eq!(doc["snapshots"]["base"]["kind"], "folder");
    assert_eq!(doc["snapshots"]["base"]["working_tree_ignored"], false);
    assert!(doc["snapshots"]["base"].get("commit").is_none());
    assert!(!doc["changes"].as_array().unwrap().is_empty(), "{doc}");
}

#[test]
fn the_repository_is_not_written() {
    if !git_available() {
        return;
    }
    let (repo, _, _) = two_versions("");
    // Settle the index first (a status refreshes it, which is what this run must not do), then
    // make the working tree differ so a refresh would have something to write.
    repo.git(&["status", "--porcelain"]);
    repo.write("definitions/fct_sales.sqlx", &sales(5));
    std::thread::sleep(std::time::Duration::from_millis(50));
    let index = std::fs::read(repo.path(".git/index")).unwrap();
    let before = git_dir_state(&repo);
    let (code, _) = change_report(Path::new("v1"), Path::new("v2"), Some(&repo.0));
    assert_eq!(code, 0);
    let (code, _) = untangle(Path::new("v1"), Path::new("HEAD"), Some(&repo.0));
    assert_eq!(code, 0);
    assert_eq!(std::fs::read(repo.path(".git/index")).unwrap(), index);
    assert_eq!(git_dir_state(&repo), before);
    assert!(!repo.path(".git/index.lock").exists());
}

#[test]
fn a_project_subfolder_of_the_repository_is_the_project() {
    if !git_available() {
        return;
    }
    // Two projects in one repository: the repository root alone would be ambiguous.
    let (repo, _, _) = two_versions("analytics/");
    repo.write("other/workflow_settings.yaml", SETTINGS);
    repo.write("other/definitions/dim_shop.sqlx", &sales(1));
    repo.commit("third", "v3");
    let analytics = repo.path("analytics");
    let (code, doc) = change_report(Path::new("v1"), Path::new("v3"), Some(&analytics));
    assert_eq!(code, 0, "{doc}");
    assert_eq!(doc["changes"].as_array().unwrap().len(), 1, "{doc}");
    assert_eq!(doc["project"]["folder"], ".");
    // From the root the two projects are listed, as for a folder.
    let (code, doc) = change_report(Path::new("v1"), Path::new("v3"), Some(&repo.0));
    assert_ne!(code, 0);
    assert!(doc["error"]["message"]
        .as_str()
        .unwrap()
        .contains("analytics, other"));
    // A subfolder that did not exist at a commit is named.
    repo.write("later/workflow_settings.yaml", SETTINGS);
    repo.write("later/definitions/x.sqlx", &sales(1));
    repo.commit("fourth", "v4");
    let (code, doc) = change_report(Path::new("v3"), Path::new("v4"), Some(&repo.path("later")));
    assert_ne!(code, 0);
    assert!(doc["error"]["message"].as_str().unwrap().contains("later"));
}

#[test]
fn a_nested_project_is_found_in_a_revision_like_in_a_folder() {
    if !git_available() {
        return;
    }
    let (repo, _, _) = two_versions("warehouse/etl/");
    repo.write("docs/site/index.md", "# site");
    repo.write("node_modules/pkg/definitions/x.sqlx", "select 1");
    repo.commit("third", "v3");
    let (code, doc) = untangle(Path::new("v1"), Path::new("v3"), Some(&repo.0));
    assert_eq!(code, 0, "{doc}");
    assert_eq!(doc["snapshot"]["kind"], "git");
    assert_eq!(doc["compare_snapshot"]["ref"], "v3");
    let projects = doc["project"].as_object().map_or_else(
        || doc["projects"].as_array().unwrap().clone(),
        |_| vec![doc["project"].clone()],
    );
    assert_eq!(projects[0]["folder"], "warehouse/etl");
}

#[test]
fn a_folder_and_a_revision_mix() {
    if !git_available() {
        return;
    }
    let (repo, v1, v2) = two_versions("analytics/");
    let folder = repo.path("analytics");
    // The folder is the working tree at v2; the repository is found from it.
    let (code, doc) = change_report(Path::new("v1"), &folder, None);
    assert_eq!(code, 0, "{doc}");
    assert_eq!(doc["snapshots"]["base"]["commit"], v1);
    assert_eq!(doc["snapshots"]["head"]["kind"], "folder");
    assert_eq!(doc["changes"].as_array().unwrap().len(), 1, "{doc}");
    let (code, doc) = change_report(&folder, Path::new("v2"), None);
    assert_eq!(code, 0, "{doc}");
    assert_eq!(doc["snapshots"]["head"]["commit"], v2);
    assert_eq!(doc["changes"].as_array().unwrap().len(), 0, "{doc}");
    let (code, doc) = untangle(&folder, Path::new("v1"), None);
    assert_eq!(code, 0, "{doc}");
    assert_eq!(doc["snapshot"]["kind"], "folder");
    assert_eq!(doc["compare_snapshot"]["commit"], v1);
}

#[test]
fn a_folder_wins_over_a_revision_of_the_same_name_and_git_forces_the_revision() {
    if !git_available() {
        return;
    }
    let (repo, v1, _) = two_versions("");
    // A folder named like the tag: the folder is read, `git:v1` is the tag.
    repo.write("v1/workflow_settings.yaml", SETTINGS);
    repo.write("v1/definitions/fct_sales.sqlx", &sales(77));
    let (code, doc) = change_report(&repo.path("v1"), Path::new("git:v1"), Some(&repo.0));
    assert_eq!(code, 0, "{doc}");
    assert_eq!(doc["snapshots"]["base"]["kind"], "folder");
    assert_eq!(doc["snapshots"]["head"]["ref"], "v1");
    assert_eq!(doc["snapshots"]["head"]["commit"], v1);
}

#[test]
fn an_unknown_revision_is_an_input_error_that_names_it_and_nothing_else() {
    if !git_available() {
        return;
    }
    let (repo, _, _) = two_versions("");
    let (code, doc) = change_report(Path::new("no-such-ref"), Path::new("v2"), Some(&repo.0));
    assert_ne!(code, 0);
    assert_eq!(doc["schema"], "kumosql/error/v1");
    assert_eq!(doc["error"]["kind"], "not_found");
    let message = doc["error"]["message"].as_str().unwrap();
    assert!(message.contains("no-such-ref"), "{message}");
    assert!(message.contains("neither an existing folder nor a git revision"));
    assert!(!message.contains(repo.0.to_string_lossy().as_ref()));
    // Option-looking and empty values are never passed to git as options.
    for value in ["--output=x", "-x", "git:"] {
        let (code, doc) = change_report(Path::new(value), Path::new("v2"), Some(&repo.0));
        assert_ne!(code, 0, "{value}");
        assert_eq!(doc["schema"], "kumosql/error/v1");
    }
    assert!(!repo.path("x").exists());
    // A revision outside a repository falls back to the folder error.
    let elsewhere = std::env::temp_dir().join(format!("kumosql-no-repo-{}", std::process::id()));
    std::fs::create_dir_all(&elsewhere).unwrap();
    let (code, doc) = change_report(
        &elsewhere.join("missing"),
        Path::new("v2"),
        Some(&elsewhere),
    );
    let _ = std::fs::remove_dir_all(&elsewhere);
    assert_ne!(code, 0);
    assert_eq!(doc["error"]["kind"], "not_found");
}

#[test]
fn links_and_submodules_are_gaps_not_reads() {
    if !git_available() {
        return;
    }
    let repo = Repo::new();
    repo.write("workflow_settings.yaml", SETTINGS);
    repo.write("definitions/fct_sales.sqlx", &sales(10));
    repo.commit("first", "v1");
    // A symbolic link to a file outside the project, and a submodule entry: added as raw index
    // entries, which works on every system.
    let blob = {
        let path = repo.path("target.txt");
        std::fs::write(&path, "../../outside.sqlx").unwrap();
        let id = repo.git(&["hash-object", "-w", "target.txt"]);
        std::fs::remove_file(path).unwrap();
        id
    };
    repo.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("120000,{blob},definitions/linked.sqlx"),
    ]);
    repo.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        "160000,1111111111111111111111111111111111111111,definitions/vendor",
    ]);
    repo.git(&["commit", "-q", "-m", "links"]);
    repo.git(&["tag", "v2"]);
    let (code, doc) = change_report(Path::new("v1"), Path::new("v2"), Some(&repo.0));
    assert_eq!(code, 0, "{doc}");
    assert!(doc["changes"].as_array().unwrap().is_empty(), "{doc}");
    let codes: Vec<(&str, &str, &str)> = doc["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| {
            (
                d["snapshot"].as_str().unwrap(),
                d["asset"].as_str().unwrap(),
                d["code"].as_str().unwrap(),
            )
        })
        .collect();
    assert!(codes.contains(&("head", "definitions/linked.sqlx", "linked_path")));
    assert!(codes.contains(&("head", "definitions/vendor", "submodule_path")));
    assert!(!codes.iter().any(|c| c.0 == "base"));
}

#[test]
fn a_hidden_or_ignored_folder_in_a_revision_is_listed_like_in_a_folder() {
    if !git_available() {
        return;
    }
    let repo = Repo::new();
    repo.write("workflow_settings.yaml", SETTINGS);
    repo.write("definitions/fct_sales.sqlx", &sales(10));
    repo.write("definitions/.hidden/x.sqlx", &sales(1));
    repo.write("node_modules/p/definitions/y.sqlx", &sales(1));
    repo.commit("first", "v1");
    let (code, doc) = untangle(Path::new("v1"), Path::new("v1"), Some(&repo.0));
    assert_eq!(code, 0, "{doc}");
    let ignored = &doc["project"]["ignored"];
    let paths: Vec<&str> = ignored["folders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    assert!(paths.contains(&"definitions/.hidden"), "{paths:?}");
    assert!(paths.contains(&"node_modules"), "{paths:?}");
}
