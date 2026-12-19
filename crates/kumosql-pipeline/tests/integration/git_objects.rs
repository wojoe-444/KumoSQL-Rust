//! Loading straight from git objects: no working tree, so paths that cannot exist on disk load.
//!
//! The repository is built in a temporary folder with `git hash-object` and `git mktree` (no
//! commit, no checkout). The test is skipped when git is not on PATH.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};

use kumosql_pipeline::git_repo::{
    content_key, pipeline_from_fetched, read_repository, SnapshotStore,
};
use kumosql_pipeline::*;
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str], input: Option<&[u8]>) -> Option<String> {
    use std::io::Write;
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    if let Some(bytes) = input {
        child.stdin.take()?.write_all(bytes).ok()?;
    } else {
        drop(child.stdin.take());
    }
    let out = child.wait_with_output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

enum Node {
    Blob(String, String),
    Tree(BTreeMap<String, Node>),
}

fn insert(tree: &mut BTreeMap<String, Node>, path: &[&str], mode: &str, sha: &str) {
    if path.len() == 1 {
        tree.insert(
            path[0].to_string(),
            Node::Blob(mode.to_string(), sha.to_string()),
        );
        return;
    }
    let entry = tree
        .entry(path[0].to_string())
        .or_insert_with(|| Node::Tree(BTreeMap::new()));
    if let Node::Tree(children) = entry {
        insert(children, &path[1..], mode, sha);
    }
}

fn write_tree(dir: &Path, tree: &BTreeMap<String, Node>) -> Option<String> {
    let mut listing = String::new();
    for (name, node) in tree {
        match node {
            Node::Blob(mode, sha) => listing.push_str(&format!("{mode} blob {sha}\t{name}\n")),
            Node::Tree(children) => {
                let sha = write_tree(dir, children)?;
                listing.push_str(&format!("040000 tree {sha}\t{name}\n"));
            }
        }
    }
    git(dir, &["mktree"], Some(listing.as_bytes()))
}

#[test]
fn loads_a_tree_with_paths_no_disk_can_hold() {
    let dir = TempDir::new().unwrap();
    if git(dir.path(), &["init", "-q"], None).is_none() {
        eprintln!("git is not available; skipped");
        return;
    }
    let mut deep = String::from("definitions");
    while deep.len() < 300 {
        deep.push_str("/a_very_long_directory_name_that_keeps_going");
    }
    let deep_file = format!("{deep}/deep.sqlx");
    let files: Vec<(String, &str, Vec<u8>)> = vec![
        (
            "workflow_settings.yaml".into(),
            "100644",
            b"defaultProject: p\ndefaultDataset: d\n".to_vec(),
        ),
        (
            "definitions/source.sqlx".into(),
            "100644",
            b"config { type: \"declaration\", name: \"events\" }".to_vec(),
        ),
        (
            "definitions/a.sqlx".into(),
            "100644",
            b"\xEF\xBB\xBFconfig { type: \"table\" }\nSELECT id FROM ${ref(\"events\")}\n".to_vec(),
        ),
        (
            deep_file.clone(),
            "100644",
            b"config { type: \"table\" }\nSELECT id FROM ${ref(\"a\")}\n".to_vec(),
        ),
        (
            "definitions/CON.sqlx".into(),
            "100644",
            b"SELECT 1 AS x".to_vec(),
        ),
        (
            "definitions/linked.sqlx".into(),
            "120000",
            b"../../etc/passwd".to_vec(),
        ),
        (
            "node_modules/x/y.sql".into(),
            "100644",
            b"SELECT 1 AS x".to_vec(),
        ),
        ("README.md".into(), "100644", b"# readme".to_vec()),
    ];
    let mut root = BTreeMap::new();
    for (path, mode, bytes) in &files {
        let sha =
            git(dir.path(), &["hash-object", "-w", "--stdin"], Some(bytes)).expect("hash-object");
        let parts: Vec<&str> = path.split('/').collect();
        insert(&mut root, &parts, mode, &sha);
    }
    let tree = write_tree(dir.path(), &root).expect("mktree");
    let fetched = read_repository(dir.path(), &tree).unwrap();
    assert!(fetched.files.contains_key(&deep_file));
    assert!(deep_file.len() > 260);
    assert!(
        !fetched.files.contains_key("definitions/linked.sqlx"),
        "symbolic links are not read"
    );
    assert!(!fetched
        .files
        .keys()
        .any(|k| k.contains("node_modules") || k.ends_with(".md")));
    assert_eq!(fetched.skipped, ["definitions/CON.sqlx"]);

    let p = pipeline_from_fetched(&fetched, &LoadOptions::default());
    assert!(p.models.contains_key("p.d.deep"));
    assert_eq!(
        p.upstream()["p.d.deep"],
        std::collections::BTreeSet::from(["p.d.a".to_string()])
    );
    assert_eq!(
        p.upstream()["p.d.a"],
        std::collections::BTreeSet::from(["p.d.events".to_string()])
    );
    assert!(p.diagnostics.iter().any(|d| d.code == "path_rejected"));

    // parse-cache and graph-cache snapshots round-trip
    let store = SnapshotStore::new(dir.path().join("snapshots"));
    let key = content_key(&fetched.files);
    store.save_pipeline(&key, &p).unwrap();
    let restored = store.load_pipeline(&key).expect("a saved snapshot");
    assert_eq!(
        restored.models.keys().collect::<Vec<_>>(),
        p.models.keys().collect::<Vec<_>>()
    );
    assert_eq!(restored.upstream(), p.upstream());
    let graph = build_query_graph(&p, &[], &GraphOptions::default());
    store.save_graph(&key, &graph).unwrap();
    assert_eq!(store.load_graph(&key), Some(graph));
    assert!(store.load_pipeline("abcdef").is_none());
    assert!(store.save_pipeline("../evil", &p).is_err());
}

#[test]
fn a_repository_without_a_project_is_refused() {
    let dir = TempDir::new().unwrap();
    if git(dir.path(), &["init", "-q"], None).is_none() {
        return;
    }
    let sha = git(dir.path(), &["hash-object", "-w", "--stdin"], Some(b"x")).unwrap();
    let tree = git(
        dir.path(),
        &["mktree"],
        Some(format!("100644 blob {sha}\tnotes.txt\n").as_bytes()),
    )
    .unwrap();
    assert!(read_repository(dir.path(), &tree).is_err());
}
