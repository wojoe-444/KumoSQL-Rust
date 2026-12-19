//! `metric_consistency`: the cluster of a column, the diffs against the canonical member, a
//! not-found answer for an unknown column and the size bound.

use std::sync::Arc;

use super::common::{self, ask, call, size, text};
use kumosql_mcp::{Inputs, Project};
use serde_json::json;
use tempfile::TempDir;

/// A model with `refund_rate`, scaled by `factor`, in `schema`.
fn refund_model(name: &str, schema: &str, factor: u32) -> (String, String) {
    (
        format!("definitions/{name}.sqlx"),
        format!(
            "config {{ type: \"table\", schema: \"{schema}\", columns: {{ refund_rate: \"Share of orders that were refunded\" }} }}\n\
SELECT status, {factor} * SAFE_DIVIDE(COUNTIF(status = 'refunded'), COUNT(*)) AS refund_rate\n\
FROM ${{ref(\"orders\")}}\nGROUP BY status\n"
        ),
    )
}

fn project_with(factors: &[u32]) -> (common::Fixture, TempDir, Project) {
    let f = common::fixture();
    for (i, factor) in factors.iter().enumerate() {
        let (file, text) = refund_model(&format!("refund_rate_v{i}"), &format!("s{i}"), *factor);
        common::write(f.root(), &file, &text);
    }
    let home = TempDir::new().unwrap();
    let inputs = Inputs {
        data_dir: Some(home.path().to_path_buf()),
        ..Inputs::default()
    };
    let pipeline = kumosql_mcp::index::load_with(&common::options(&f), &[], &inputs, None).unwrap();
    let p =
        Project::new(pipeline, Arc::new(common::settings(&f, true))).with_inputs(Arc::new(inputs));
    (f, home, p)
}

#[test]
fn a_member_column_gets_its_cluster_and_the_diffs_against_the_canonical_member() {
    let (_f, _home, p) = project_with(&[1, 100]);
    let body = ask(
        &p,
        "metric_consistency",
        json!({"table": "refund_rate_v1", "column": "refund_rate"}),
    );
    assert!(
        body["cluster"].as_str().unwrap().starts_with("mc-"),
        "{body}"
    );
    assert_eq!(body["status"], "divergent");
    assert_eq!(body["counts"]["members"], 2);
    assert!(body["canonical"]["id"]
        .as_str()
        .unwrap()
        .ends_with("refund_rate_v0.refund_rate"));
    assert!(body["ranking"]["reach"]["value"].as_u64().unwrap() >= 1);
    let pairs = body["pairs"].as_array().unwrap();
    assert_eq!(pairs.len(), 1);
    let kinds: Vec<&str> = pairs[0]["differences"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["kind"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"scale"), "{kinds:?}");
}

#[test]
fn an_unknown_column_is_not_found_and_a_lone_column_has_no_cluster() {
    let (_f, _home, p) = project_with(&[1, 100]);
    let (answer, failed) = call(
        &p,
        "metric_consistency",
        json!({"table": "refund_rate_v1", "column": "no_such_column"}),
    );
    assert!(failed, "{answer}");
    let (answer, failed) = call(
        &p,
        "metric_consistency",
        json!({"table": "no_such_table", "column": "refund_rate"}),
    );
    assert!(failed, "{answer}");
    let body = ask(
        &p,
        "metric_consistency",
        json!({"table": "stg_orders", "column": "status"}),
    );
    assert!(body.get("cluster").is_none(), "{body}");
    assert!(text(&body).contains("not in a cluster"), "{body}");
}

#[test]
fn the_answer_respects_max_bytes_and_says_what_it_left_out() {
    let (_f, _home, p) = project_with(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
    let args = json!({"table": "refund_rate_v3", "column": "refund_rate"});
    let mut all = args.clone();
    all["max_bytes"] = json!(200_000);
    let full = ask(&p, "metric_consistency", all);
    assert_eq!(full["counts"]["members"], 10);
    assert!(full.get("pairs_shown").is_none(), "{full}");
    let mut small = args.clone();
    small["max_bytes"] = json!(2500);
    let cut = ask(&p, "metric_consistency", small);
    assert!(size(&cut) <= 2500, "{} bytes: {cut}", size(&cut));
    assert!(cut["pairs_shown"].is_string(), "{cut}");
    assert!(cut["more"].as_str().unwrap().contains("max_bytes"), "{cut}");
    assert!(size(&cut) < size(&full));
}
