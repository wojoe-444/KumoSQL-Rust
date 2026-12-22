//! `kumosql shared-core` through the binary: UNION ALL summaries never become a base of their
//! own made-up table, and a cluster with nothing to act on never ranks first. Offline.

use std::fs;
use std::path::Path;
use std::process::{Command as Process, Stdio};

use kumosql_cli::Command;
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn summary() -> String {
    let branch = |status: &str| {
        format!("SELECT '{status}' AS status, m.team_name, COUNT(*) AS n FROM p.raw.tickets t JOIN p.raw.agents a ON t.agent_id = a.agent_id JOIN p.raw.teams m ON a.team_id = m.team_id WHERE t.status = '{status}' GROUP BY 1, 2")
    };
    format!("{} UNION ALL {}", branch("open"), branch("late"))
}

/// An existing base, a base that can be written or a rewrite.
fn actionable(cluster: &Value) -> bool {
    cluster["base"]["kind"] == "existing"
        || cluster["base"]["sql"].is_string()
        || cluster["consumers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["rewrite_sql"].is_string())
}

#[test]
fn union_summaries_yield_no_made_up_base_and_outrank_nothing_actionable() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-shared-core-ranking")
        .join(format!("summaries-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let orders = "SELECT o.order_id, c.carrier_name FROM p.raw.orders o JOIN p.raw.shipments s ON o.order_id = s.order_id JOIN p.raw.carriers c ON s.carrier_id = c.carrier_id";
    let mut files = vec![
        (
            "workflow_settings.yaml".to_string(),
            "defaultProject: p\ndefaultDataset: d\n".to_string(),
        ),
        (
            "definitions/orders_by_carrier.sqlx".to_string(),
            format!("config {{ type: \"table\" }}\n{orders}\n"),
        ),
        (
            "definitions/late_orders_by_carrier.sqlx".to_string(),
            format!("config {{ type: \"table\" }}\n{orders} WHERE s.late\n"),
        ),
    ];
    for name in ["tickets_today", "tickets_week", "tickets_month"] {
        files.push((
            format!("definitions/{name}.sqlx"),
            format!("config {{ type: \"table\" }}\n{}\n", summary()),
        ));
    }
    for (rel, body) in files {
        let target = dir.join(rel);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, body).unwrap();
    }
    let out = Process::new(BIN)
        .args(["shared-core", dir.to_str().unwrap(), "--no-config"])
        .current_dir(&dir)
        .stdin(Stdio::null())
        .output()
        .expect("kumosql binary runs");
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();

    let clusters = doc["clusters"].as_array().unwrap();
    for cluster in clusters {
        for field in ["table", "grain_table"] {
            let table = cluster["base"][field].as_str().unwrap();
            assert!(!table.contains('('), "{table}: {doc}");
        }
    }
    let ranked: Vec<bool> = clusters.iter().map(actionable).collect();
    assert!(ranked.first() == Some(&true), "{doc}");
    assert!(ranked.windows(2).all(|w| w[0] >= w[1]), "{doc}");
    let reads_orders = |c: &&Value| {
        let models = c["models"].as_array().unwrap();
        models
            .iter()
            .any(|m| m.as_str().unwrap().ends_with("late_orders_by_carrier"))
    };
    assert!(clusters.iter().find(reads_orders).is_some_and(actionable));

    let schema: Value = serde_json::from_str(Command::SharedCore.json_schema()).unwrap();
    let errors: Vec<String> = jsonschema::validator_for(&schema)
        .unwrap()
        .iter_errors(&doc)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:?}\n{doc}");
}
