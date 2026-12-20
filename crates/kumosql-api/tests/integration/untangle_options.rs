//! `untangle` grouping, axis weights and noise control through the library entry point.
//!
//! Projects are written to throwaway folders with invented models; nothing touches the network.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::{run, GroupBy, Request, UntangleOptions};
use serde_json::Value;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Dir {
        let dir = std::env::temp_dir().join(format!(
            "kumosql-untangle-options-{}-{}",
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

fn base(dir: &Dir) {
    dir.write(
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: d\n",
    );
    dir.write(
        "definitions/orders.sqlx",
        r#"config { type: "declaration", schema: "raw", name: "orders" }"#,
    );
}

/// `pairs` pairs of models whose SELECTs are identical inside a pair and differ between pairs.
fn duplicate_pairs(dir: &Dir, pairs: usize) {
    base(dir);
    for i in 0..pairs {
        for side in ["a", "b"] {
            dir.write(
                &format!("definitions/area_{}/m{i}_{side}.sqlx", i % 3),
                &format!(
                    "config {{ type: \"table\", tags: [\"t{}\", \"all\"] }}\nSELECT customer_id, SUM(amount) AS revenue_{i}\nFROM ${{ref(\"orders\")}}\nWHERE status = 'paid_{i}'\nGROUP BY customer_id",
                    i % 2
                ),
            );
        }
    }
}

fn untangle(project: &Path, compare: Option<&Path>, options: UntangleOptions) -> (i32, Value) {
    let output = run(
        &Request::Untangle {
            project_dir: project.to_path_buf(),
            compiled: None,
            compare_dir: compare.map(Path::to_path_buf),
            compare_compiled: None,
            repo: None,
            usage: Vec::new(),
            generated_tags: Vec::new(),
            generated_paths: Vec::new(),
            options,
            schema: None,
        },
        false,
    );
    (
        output.exit_code,
        serde_json::from_str(&output.stdout).unwrap(),
    )
}

fn count(doc: &Value, key: &str) -> u64 {
    doc["findings_summary"][key].as_u64().unwrap()
}

#[test]
fn default_output_is_the_top_fifty_with_a_summary_by_kind() {
    let dir = Dir::new();
    duplicate_pairs(&dir, 60);
    let (code, doc) = untangle(&dir.0, None, UntangleOptions::default());
    assert_eq!(code, 0, "{doc}");
    assert_eq!(doc["findings"].as_array().unwrap().len(), 50);
    // 60 exact duplicates, plus a near-duplicate cluster and a repeated expression.
    let total = count(&doc, "total");
    assert_eq!(total, 62);
    assert_eq!(count(&doc, "shown"), 50);
    assert_eq!(count(&doc, "hidden_by_top"), total - 50);
    assert_eq!(count(&doc, "suppressed"), 0);
    assert_eq!(doc["findings_summary"]["top"], 50);
    let by_kind = doc["findings_summary"]["by_kind"].as_array().unwrap();
    let exact = by_kind
        .iter()
        .find(|k| k["kind"] == "exact_duplicate")
        .unwrap();
    assert_eq!(exact["total"], 60);
    let listed: u64 = by_kind.iter().map(|k| k["shown"].as_u64().unwrap()).sum();
    assert_eq!(listed, 50);
    let hidden: u64 = by_kind
        .iter()
        .map(|k| k["hidden_by_top"].as_u64().unwrap())
        .sum();
    assert_eq!(hidden, total - 50);
    // The score covers all findings, listed or not.
    let (_, all) = untangle(
        &dir.0,
        None,
        UntangleOptions {
            top: Some(0),
            ..Default::default()
        },
    );
    assert_eq!(all["findings"].as_array().unwrap().len(), 62);
    assert_eq!(all["findings_summary"]["top"], Value::Null);
    assert_eq!(all["findings_summary"]["hidden_by_top"], 0);
    assert_eq!(all["total_score"], doc["total_score"]);
    // The listed ones are the first of the full ranking.
    assert_eq!(
        doc["findings"].as_array().unwrap()[..],
        all["findings"].as_array().unwrap()[..50]
    );
    // --top N.
    let (_, three) = untangle(
        &dir.0,
        None,
        UntangleOptions {
            top: Some(3),
            ..Default::default()
        },
    );
    assert_eq!(three["findings"].as_array().unwrap().len(), 3);
    assert_eq!(count(&three, "hidden_by_top"), 59);
}

#[test]
fn kinds_and_min_nodes_filters_are_counted() {
    let dir = Dir::new();
    duplicate_pairs(&dir, 4);
    let (_, doc) = untangle(
        &dir.0,
        None,
        UntangleOptions {
            kinds: vec!["wrapper_model".to_string()],
            ..Default::default()
        },
    );
    assert!(doc["findings"].as_array().unwrap().is_empty());
    assert_eq!(count(&doc, "hidden_by_filters"), count(&doc, "total"));
    let (_, doc) = untangle(
        &dir.0,
        None,
        UntangleOptions {
            min_nodes: Some(10_000),
            ..Default::default()
        },
    );
    assert!(doc["findings"].as_array().unwrap().is_empty());
    // The 4 exact duplicates and the near-duplicate cluster have a size; the repeated
    // expression has one too.
    assert_eq!(count(&doc, "hidden_by_filters"), count(&doc, "total"));
    let (code, doc) = untangle(
        &dir.0,
        None,
        UntangleOptions {
            kinds: vec!["no_such_kind".to_string()],
            ..Default::default()
        },
    );
    assert_ne!(code, 0);
    assert_eq!(doc["schema"], "kumosql/error/v1");
}

#[test]
fn suppressions_hide_findings_and_expired_ones_are_reported() {
    let dir = Dir::new();
    duplicate_pairs(&dir, 3);
    let (_, all) = untangle(
        &dir.0,
        None,
        UntangleOptions {
            top: Some(0),
            ..Default::default()
        },
    );
    let fingerprint = all["findings"][0]["fingerprint"].as_str().unwrap();
    let other = all["findings"][1]["fingerprint"].as_str().unwrap();
    dir.write(
        "suppress.yaml",
        &format!(
            "suppressions:\n  - fingerprint: {fingerprint}\n    reason: kept identical on purpose\n  - fingerprint: {other}\n    reason: until the migration\n    expires: 2026-06-30\n  - glob: \"p.d.nothing*\"\n    reason: stale\n"
        ),
    );
    let options = |today: &str| UntangleOptions {
        suppressions: Some(dir.0.join("suppress.yaml")),
        today: Some(today.to_string()),
        top: Some(0),
        ..Default::default()
    };
    let (code, doc) = untangle(&dir.0, None, options("2026-07-01"));
    assert_eq!(code, 0, "{doc}");
    assert_eq!(count(&doc, "suppressed"), 1);
    // 3 exact duplicates, a near-duplicate cluster and a repeated expression.
    assert_eq!(doc["findings"].as_array().unwrap().len(), 4);
    assert_eq!(count(&doc, "total"), 5);
    let sup = &doc["suppressions"];
    assert_eq!(sup["today"], "2026-07-01");
    assert_eq!(sup["applied"], 1);
    assert_eq!(sup["expired"], 1);
    assert_eq!(sup["unmatched"], 1);
    assert_eq!(sup["entries"][1]["status"], "expired");
    assert_eq!(sup["entries"][1]["expires"], "2026-06-30");
    assert!(doc["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["fingerprint"] == other));
    // Before the expiry both apply.
    let (_, early) = untangle(&dir.0, None, options("2026-06-30"));
    assert_eq!(count(&early, "suppressed"), 2);
    assert_eq!(early["suppressions"]["expired"], 0);
    // The same suppression still matches after the models are reformatted.
    let dir2 = Dir::new();
    duplicate_pairs(&dir2, 3);
    for i in 0..3 {
        for side in ["a", "b"] {
            dir2.write(
                &format!("definitions/area_{}/m{i}_{side}.sqlx", i % 3),
                &format!(
                    "config {{ type: \"table\", tags: [\"t{}\", \"all\"] }}\n-- reformatted\nselect customer_id,   sum(amount) as revenue_{i}\n  from ${{ref(\"orders\")}}\n where status   = 'paid_{i}' group by customer_id",
                    i % 2
                ),
            );
        }
    }
    dir2.write(
        "suppress.yaml",
        &std::fs::read_to_string(dir.0.join("suppress.yaml")).unwrap(),
    );
    let (_, again) = untangle(
        &dir2.0,
        None,
        UntangleOptions {
            suppressions: Some(dir2.0.join("suppress.yaml")),
            today: Some("2026-06-30".to_string()),
            top: Some(0),
            ..Default::default()
        },
    );
    assert_eq!(count(&again, "suppressed"), 2);
}

#[test]
fn a_bad_suppressions_file_is_a_typed_error_without_contents() {
    let dir = Dir::new();
    duplicate_pairs(&dir, 1);
    dir.write(
        "bad.yaml",
        "suppressions:\n  - glob: secret_table_name\n    reason: ''\n",
    );
    let (code, doc) = untangle(
        &dir.0,
        None,
        UntangleOptions {
            suppressions: Some(dir.0.join("bad.yaml")),
            ..Default::default()
        },
    );
    assert_ne!(code, 0);
    assert_eq!(doc["schema"], "kumosql/error/v1");
    let text = doc.to_string();
    assert!(text.contains("suppression 1"), "{text}");
    assert!(!text.contains("secret_table_name"), "{text}");
    let (code, doc) = untangle(
        &dir.0,
        None,
        UntangleOptions {
            suppressions: Some(dir.0.join("missing.yaml")),
            ..Default::default()
        },
    );
    assert_ne!(code, 0);
    assert_eq!(doc["schema"], "kumosql/error/v1");
    let (code, _) = untangle(
        &dir.0,
        None,
        UntangleOptions {
            today: Some("12/31/2026".to_string()),
            ..Default::default()
        },
    );
    assert_ne!(code, 0);
}

#[test]
fn groups_and_per_group_deltas_with_compare() {
    let before = Dir::new();
    duplicate_pairs(&before, 3);
    let after = Dir::new();
    duplicate_pairs(&after, 1);
    after.write(
        "definitions/area_9/extra.sqlx",
        r#"config { type: "table", tags: ["fresh"] }
SELECT a.customer_id, CASE WHEN a.amount > 500 THEN 'large' WHEN a.amount > 100 THEN 'medium' ELSE 'small' END AS tier
FROM ${ref("orders")} AS a JOIN ${ref("orders")} AS b ON a.order_id = b.order_id
WHERE a.status = 'paid' AND b.region IN ('US', 'EU')"#,
    );
    let (code, doc) = untangle(
        &before.0,
        Some(&after.0),
        UntangleOptions {
            group_by: vec![GroupBy::Tag, GroupBy::Folder, GroupBy::Schema],
            top: Some(0),
            ..Default::default()
        },
    );
    assert_eq!(code, 0, "{doc}");
    let groups = doc["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 3);
    let tags = &groups[0];
    assert_eq!(tags["by"], "tag");
    // Every model carries two tags: it counts in each, and once in the total.
    assert_eq!(tags["total_models"], 6);
    let all_tag = tags["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["group"] == "all")
        .unwrap();
    assert_eq!(all_tag["models"], 6);
    for f in doc["findings"].as_array().unwrap() {
        assert!(f["groups"]["tag"].as_array().unwrap().len() >= 2);
        assert_eq!(f["groups"]["schema"][0], "d");
    }
    let deltas = doc["diff"]["group_deltas"].as_array().unwrap();
    assert!(!deltas.is_empty());
    let sizes: Vec<f64> = deltas
        .iter()
        .map(|d| d["delta"].as_f64().unwrap().abs())
        .collect();
    let mut sorted = sizes.clone();
    sorted.sort_by(|a, b| b.total_cmp(a));
    assert_eq!(sizes, sorted);
    assert!(deltas
        .iter()
        .any(|d| d["by"] == "tag" && d["group"] == "fresh" && d["before_models"] == 0));
    assert!(doc["compare_report"]["groups"].as_array().unwrap().len() == 3);
    // Without --group-by nothing is added.
    let (_, plain) = untangle(&before.0, Some(&after.0), UntangleOptions::default());
    assert!(plain.get("groups").is_none());
    assert!(plain["diff"].get("group_deltas").is_none());
}

#[test]
fn score_weights_scale_axes_and_unknown_axes_are_rejected() {
    let dir = Dir::new();
    duplicate_pairs(&dir, 2);
    let (_, plain) = untangle(&dir.0, None, UntangleOptions::default());
    let (code, weighted) = untangle(
        &dir.0,
        None,
        UntangleOptions {
            score_weights: [("duplication".to_string(), 0.0)].into(),
            ..Default::default()
        },
    );
    assert_eq!(code, 0);
    let axis = |doc: &Value, name: &str| {
        doc["axes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["axis"] == name)
            .unwrap()
            .clone()
    };
    assert_eq!(axis(&weighted, "duplication")["weight"], 0.0);
    assert_eq!(axis(&weighted, "duplication")["weighted_total"], 0.0);
    assert_eq!(
        axis(&weighted, "duplication")["total"],
        axis(&plain, "duplication")["total"]
    );
    let expected = plain["total_score"].as_f64().unwrap()
        - axis(&plain, "duplication")["total"].as_f64().unwrap();
    assert!((weighted["total_score"].as_f64().unwrap() - expected).abs() < 0.001);
    assert_eq!(weighted["components"], plain["components"]);
    let (code, doc) = untangle(
        &dir.0,
        None,
        UntangleOptions {
            score_weights: [("style".to_string(), 1.0)].into(),
            ..Default::default()
        },
    );
    assert_ne!(code, 0);
    assert!(doc["error"]["message"].as_str().unwrap().contains("style"));
}
