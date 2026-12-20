//! `untangle` treats a model defined in a file with the generated-file marker as generated, the
//! same as one matched by `generated_paths`, and the marker is found past a long `config` block.
//!
//! Projects are written to throwaway folders with invented models; nothing touches the network.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::{run_with_options, Request, RunOptions, UntangleOptions};
use serde_json::Value;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Dir {
        let dir = std::env::temp_dir().join(format!(
            "kumosql-untangle-generated-{}-{}",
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

const MARKER: &str = "-- Generated from specs/sales.yaml. Do not edit.\n";

/// A `config` block of `lines` lines of description, then `tail`.
fn with_config(lines: usize, tail: &str) -> String {
    let mut text = String::from("config {\n  type: \"table\",\n  description: \"a } here\",\n");
    for n in 0..lines {
        text.push_str(&format!("  // note {n}\n"));
    }
    text.push_str("}\n");
    text.push_str(tail);
    text
}

const BODY: &str =
    "SELECT customer_id, SUM(amount) AS revenue\nFROM ${ref(\"orders\")}\nGROUP BY customer_id\n";

fn project() -> Dir {
    let dir = Dir::new();
    dir.write(
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: d\n",
    );
    dir.write(
        "definitions/orders.sqlx",
        r#"config { type: "declaration", schema: "raw", name: "orders" }"#,
    );
    // the marker follows a block of 35 lines: more lines than the header holds, all of them inside the skipped block
    dir.write(
        "definitions/by_marker.sqlx",
        &with_config(35, &format!("{MARKER}{BODY}")),
    );
    dir.write("definitions/by_hand.sqlx", &with_config(35, BODY));
    dir.write("definitions/by_path/by_path.sqlx", &with_config(2, BODY));
    // the marker is 45 lines below the config block
    dir.write(
        "definitions/late.sqlx",
        &with_config(2, &format!("{}{MARKER}{BODY}", "-- note\n".repeat(45))),
    );
    dir
}

fn flags(
    dir: &Dir,
    options: &RunOptions,
    paths: &[&str],
) -> std::collections::BTreeMap<String, bool> {
    let output = run_with_options(
        &Request::Untangle {
            project_dir: dir.0.clone(),
            compiled: None,
            compare_dir: None,
            compare_compiled: None,
            repo: None,
            usage: Vec::new(),
            generated_tags: Vec::new(),
            generated_paths: paths.iter().map(|p| p.to_string()).collect(),
            options: UntangleOptions::default(),
            schema: None,
        },
        false,
        None,
        options,
    );
    assert_eq!(output.exit_code, 0, "{}", output.stdout);
    let doc: Value = serde_json::from_str(&output.stdout).unwrap();
    doc["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["path"].as_str().unwrap().to_string(),
                m["generated"].as_bool().unwrap(),
            )
        })
        .collect()
}

#[test]
fn a_marker_after_a_long_config_block_makes_the_model_generated() {
    let dir = project();
    let found = flags(&dir, &RunOptions::default(), &[]);
    assert!(found["definitions/by_marker.sqlx"], "{found:?}");
    assert!(!found["definitions/by_hand.sqlx"], "{found:?}");
    assert!(!found["definitions/by_path/by_path.sqlx"], "{found:?}");
}

#[test]
fn a_marker_past_the_header_is_not_found_until_the_header_is_widened() {
    let dir = project();
    let default = flags(&dir, &RunOptions::default(), &[]);
    assert!(!default["definitions/late.sqlx"], "{default:?}");
    let wide = flags(
        &dir,
        &RunOptions {
            generated_header_lines: Some(100),
            ..RunOptions::default()
        },
        &[],
    );
    assert!(wide["definitions/late.sqlx"], "{wide:?}");
    assert!(wide["definitions/by_marker.sqlx"]);
}

#[test]
fn a_marker_and_a_generated_path_flag_a_model_alike() {
    let dir = project();
    let by_path = flags(&dir, &RunOptions::default(), &["definitions/by_path/"]);
    assert!(by_path["definitions/by_path/by_path.sqlx"]);
    assert_eq!(
        by_path["definitions/by_path/by_path.sqlx"],
        by_path["definitions/by_marker.sqlx"]
    );
    assert!(!by_path["definitions/by_hand.sqlx"]);
}

#[test]
fn turning_the_marker_off_leaves_the_model_hand_maintained() {
    let dir = project();
    let off = flags(
        &dir,
        &RunOptions {
            generated_marker: Some(String::new()),
            ..RunOptions::default()
        },
        &[],
    );
    assert!(off.values().all(|generated| !generated), "{off:?}");
}
