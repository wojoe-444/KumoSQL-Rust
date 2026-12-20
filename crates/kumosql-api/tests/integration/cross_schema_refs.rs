//! A model that reads a same-named declaration in another schema never reads itself: `untangle`
//! reports no self-cycle and `reduce` keeps the qualifiers of the references it writes. Projects
//! are invented folders; nothing touches the network.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::{run, Request, UntangleOptions};
use serde_json::Value;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Dir {
        let dir = std::env::temp_dir().join(format!(
            "kumosql-cross-schema-refs-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.0.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const SETTINGS: &str = "defaultProject: shop\ndefaultDataset: core\n";
const READER: &str = "config { type: \"table\", name: \"READER\" }\n";

/// `RAW.FOO` (declaration), `SRC.FOO` (a view over it, reading it as `view_ref`) and a table
/// `READER` that reads `SRC.FOO` as `reader_ref`.
fn project(view_ref: &str, reader_ref: &str) -> Dir {
    let dir = Dir::new();
    dir.write("workflow_settings.yaml", SETTINGS);
    dir.write(
        "definitions/raw_foo.sqlx",
        "config { type: \"declaration\", schema: \"RAW\", name: \"FOO\" }\n",
    );
    dir.write(
        "definitions/src_foo.sqlx",
        &format!(
            "config {{ type: \"view\", schema: \"SRC\", name: \"FOO\" }}\nSELECT id FROM ${{{view_ref}}}\n"
        ),
    );
    dir.write(
        "definitions/reader.sqlx",
        &format!("{READER}SELECT id FROM ${{{reader_ref}}}\n"),
    );
    dir
}

fn untangle(dir: &Dir) -> Value {
    let output = run(
        &Request::Untangle {
            project_dir: dir.0.clone(),
            compiled: None,
            compare_dir: None,
            compare_compiled: None,
            repo: None,
            usage: Vec::new(),
            generated_tags: Vec::new(),
            generated_paths: Vec::new(),
            options: UntangleOptions::default(),
            schema: None,
        },
        false,
    );
    assert_eq!(output.exit_code, 0, "{}", output.stdout);
    serde_json::from_str(&output.stdout).unwrap()
}

fn reduce(dir: &Dir, keep: &str) -> Value {
    let output = run(
        &Request::Reduce {
            project_dir: dir.0.clone(),
            compiled: None,
            keep: vec![keep.into()],
            keep_assertions: false,
            strict: false,
            no_rewrite: false,
            no_factor: false,
            new_table_type: "view".into(),
            max_seconds: None,
            timeout_seconds: None,
            work_budget: None,
            max_attempts: None,
            max_sql_bytes: None,
            resume: None,
            proof_cache: None,
            include_generated: false,
            keep_args: Default::default(),
            admission: Default::default(),
            schema: None,
        },
        false,
    );
    assert_eq!(output.exit_code, 0, "{}", output.stdout);
    serde_json::from_str(&output.stdout).unwrap()
}

fn edges(doc: &Value) -> Vec<String> {
    doc["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["model"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn untangle_reports_no_self_cycle_for_a_view_over_a_same_named_declaration() {
    let view_refs = [
        r#"ref("RAW", "FOO")"#,
        r#"ref("shop", "RAW", "FOO")"#,
        r#"ref({schema: "RAW", name: "FOO"})"#,
        r#"ref({database: "shop", schema: "RAW", name: "FOO"})"#,
    ];
    for view_ref in view_refs {
        for reader_ref in [
            r#"ref("SRC", "FOO")"#,
            r#"ref("FOO")"#,
            r#"ref({schema: "SRC", name: "FOO"})"#,
        ] {
            let doc = untangle(&project(view_ref, reader_ref));
            assert!(
                doc.get("cycles").is_none(),
                "{view_ref} / {reader_ref}: {}",
                doc["cycles"]
            );
            assert_eq!(
                edges(&doc),
                ["shop.SRC.FOO", "shop.core.READER"],
                "{view_ref} / {reader_ref}"
            );
        }
    }
}

#[test]
fn untangle_still_reports_a_view_that_reads_itself() {
    let doc = untangle(&project(r#"ref("SRC", "FOO")"#, r#"ref("SRC", "FOO")"#));
    let cycle = &doc["cycles"]["true_cycles"][0];
    assert_eq!(cycle["models"], serde_json::json!(["shop.SRC.FOO"]));
    assert_eq!(cycle["edges"][0]["origins"][0]["kind"], "ref");
    assert_eq!(cycle["edges"][0]["origins"][0]["line"], 2);
}

#[test]
fn reduce_folds_the_view_and_keeps_the_declarations_qualifiers() {
    let view_refs = [
        r#"ref("RAW", "FOO")"#,
        r#"ref("shop", "RAW", "FOO")"#,
        r#"ref({schema: "RAW", name: "FOO"})"#,
        r#"ref({name: "FOO", schema: "RAW"})"#,
        r#"ref({database: "shop", schema: "RAW", name: "FOO"})"#,
    ];
    for view_ref in view_refs {
        let dir = project(view_ref, r#"ref("SRC", "FOO")"#);
        let doc = reduce(&dir, "READER");
        let diff = doc["diff"].as_str().unwrap();
        let reader = diff
            .lines()
            .find(|l| l.starts_with("+FROM"))
            .unwrap_or_else(|| panic!("{view_ref}: {diff}"));
        assert!(
            reader.contains("RAW") && reader.contains("FOO") && !reader.contains("SRC"),
            "{view_ref}: {reader}"
        );
        // never `ref("FOO")`: that would name the view, not the declaration
        assert!(!reader.contains(r#"ref("FOO")"#), "{view_ref}: {reader}");
    }
}

/// `other.SRC.FOO` (declaration in another project), `shop.SRC.FOO` (a view over it) and a
/// reader of the view.
fn cross_project(view_ref: &str) -> Dir {
    let dir = Dir::new();
    dir.write("workflow_settings.yaml", SETTINGS);
    dir.write(
        "definitions/other_foo.sqlx",
        "config { type: \"declaration\", database: \"other\", schema: \"SRC\", name: \"FOO\" }\n",
    );
    dir.write(
        "definitions/src_foo.sqlx",
        &format!(
            "config {{ type: \"view\", schema: \"SRC\", name: \"FOO\" }}\nSELECT id FROM ${{{view_ref}}}\n"
        ),
    );
    dir.write(
        "definitions/reader.sqlx",
        &format!("{READER}SELECT id FROM ${{ref(\"shop\", \"SRC\", \"FOO\")}}\n"),
    );
    dir
}

#[test]
fn a_declaration_in_another_project_never_aliases_the_view() {
    let view_refs = [
        r#"ref("other", "SRC", "FOO")"#,
        r#"ref({database: "other", schema: "SRC", name: "FOO"})"#,
        r#"ref({name: "FOO", schema: "SRC", database: "other"})"#,
    ];
    for view_ref in view_refs {
        let doc = untangle(&cross_project(view_ref));
        assert!(doc.get("cycles").is_none(), "{view_ref}: {}", doc["cycles"]);
        let doc = reduce(&cross_project(view_ref), "READER");
        let diff = doc["diff"].as_str().unwrap();
        let reader = diff
            .lines()
            .find(|l| l.starts_with("+FROM"))
            .unwrap_or_else(|| panic!("{view_ref}: {diff}"));
        assert!(reader.contains("other"), "{view_ref}: {reader}");
        assert!(!reader.contains("shop"), "{view_ref}: {reader}");
    }
}
