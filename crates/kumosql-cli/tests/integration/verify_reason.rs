//! `verify` tries a proof several times, expanding further from the checked table each time. The
//! reason it reports is the one closest to the edit, not the last expanded attempt's.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

/// `dim_stores` is unchanged and picks one row per region, which is only a problem for a proof
/// that expands it.
fn project(name: &str, status: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-verify-reason-tests")
        .join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let mart = "config { type: \"table\" }\nSELECT s.id, d.region FROM ${ref(\"stg_orders\")} s \
                JOIN ${ref(\"dim_stores\")} d ON s.store_id = d.store_id\n";
    let stg = format!(
        "config {{ type: \"view\" }}\nSELECT id, store_id, status FROM ${{ref(\"orders\")}} \
         WHERE status = '{status}'\n"
    );
    for (path, text) in [
        (
            "workflow_settings.yaml",
            "defaultProject: shop\ndefaultDataset: reporting\n",
        ),
        (
            "definitions/orders.sqlx",
            "config { type: \"declaration\", database: \"shop\", schema: \"raw\", name: \"orders\" }\n",
        ),
        (
            "definitions/stores.sqlx",
            "config { type: \"declaration\", database: \"shop\", schema: \"raw\", name: \"stores\" }\n",
        ),
        (
            "definitions/dim_stores.sqlx",
            "config { type: \"table\" }\nSELECT store_id, region, ROW_NUMBER() OVER (PARTITION BY \
             region ORDER BY store_id) AS rn FROM ${ref(\"stores\")} QUALIFY rn = 1\n",
        ),
        ("definitions/stg_orders.sqlx", stg.as_str()),
        ("definitions/mart_a.sqlx", mart),
        ("definitions/mart_b.sqlx", mart),
    ] {
        let target = dir.join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, text).unwrap();
    }
    dir
}

fn verify(base: &Path, head: &Path, keep: &[&str]) -> Value {
    let mut command = Process::new(BIN);
    command
        .args(["--no-config", "verify", "--base"])
        .arg(base)
        .arg("--head")
        .arg(head);
    for name in keep {
        command.args(["--keep", name]);
    }
    let out = command.output().unwrap();
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)))
}

#[test]
fn verify_reports_the_reason_closest_to_the_edit() {
    let base = project("base", "paid");
    let head = project("head", "open");
    // one output is checked in sequence, two in parallel
    for keep in [&["mart_a"][..], &["mart_a", "mart_b"][..]] {
        let doc = verify(&base, &head, keep);
        assert_eq!(doc["verified"], false, "{doc:#}");
        for output in doc["outputs"].as_array().unwrap() {
            assert_eq!(output["label"], "unknown", "{doc:#}");
            let reason = output["reason"].as_str().unwrap();
            assert!(
                reason.contains("query structures differ"),
                "{keep:?}: {doc:#}"
            );
            assert!(!reason.contains("nondeterministic"), "{keep:?}: {doc:#}");
        }
    }
}
