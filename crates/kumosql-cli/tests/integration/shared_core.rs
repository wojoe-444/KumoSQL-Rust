//! `kumosql shared-core` through the binary on a tiny synthetic project, offline.

use std::fs;
use std::path::Path;
use std::process::{Command as Process, Stdio};

use kumosql_cli::Command;
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

#[test]
fn shared_core_reports_clusters_without_running_anything() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-shared-core")
        .join(format!("orders-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let files = [
        (
            "workflow_settings.yaml",
            "defaultProject: p\ndefaultDataset: d\n",
        ),
        (
            "definitions/orders_by_carrier.sqlx",
            "config { type: \"table\" }\nSELECT o.order_id, c.carrier_name FROM p.raw.orders o JOIN p.raw.shipments s ON o.order_id = s.order_id JOIN p.raw.carriers c ON s.carrier_id = c.carrier_id\n",
        ),
        (
            "definitions/late_orders_by_carrier.sqlx",
            "config { type: \"table\" }\nSELECT o.order_id, c.carrier_name FROM p.raw.orders o JOIN p.raw.shipments s ON o.order_id = s.order_id JOIN p.raw.carriers c ON s.carrier_id = c.carrier_id WHERE s.late\n",
        ),
    ];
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
    assert_eq!(doc["schema"], "kumosql/shared-core/v1", "{doc}");
    assert_eq!(doc["executed"], false, "{doc}");
    assert!(doc["clusters"].is_array(), "{doc}");

    let schema: Value = serde_json::from_str(Command::SharedCore.json_schema()).unwrap();
    let errors: Vec<String> = jsonschema::validator_for(&schema)
        .unwrap()
        .iter_errors(&doc)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:?}\n{doc}");
}
