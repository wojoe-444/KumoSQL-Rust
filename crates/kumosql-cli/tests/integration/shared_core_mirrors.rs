//! `kumosql shared-core` through the binary: reports on raw sources and reports on their staging
//! mirrors share one core, with no `--stand-ins` file.

use std::fs;
use std::path::Path;
use std::process::{Command as Process, Stdio};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

/// A mirror that reads its source twice and its own previous rows.
const MIRROR: &str = r#"config { type: "incremental", schema: "stg" }
WITH base AS (SELECT * EXCEPT (loaded_at) FROM raw.TABLE),
     ts AS (SELECT id, loaded_at FROM raw.TABLE),
     re_base AS (SELECT base.*, ts.loaded_at, FARM_FINGERPRINT(TO_JSON_STRING(base)) AS content_hash FROM base INNER JOIN ts ON base.id = ts.id)
SELECT re_base.*, UPPER(re_base.region) AS region_code,
       CASE WHEN prev.id IS NOT NULL AND prev.content_hash = re_base.content_hash THEN prev.last_modified_ts ELSE CURRENT_DATETIME('UTC') END AS last_modified_ts
FROM re_base LEFT JOIN ${self()} AS prev ON re_base.id = prev.id
"#;

#[test]
fn readers_of_staging_mirrors_and_of_raw_sources_form_one_cluster() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-shared-core")
        .join(format!("mirrors-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let mut files = vec![(
        "workflow_settings.yaml".to_string(),
        "defaultProject: p\ndefaultDataset: d\n".to_string(),
    )];
    for table in ["routes", "stops"] {
        files.push((
            format!("definitions/sources/{table}.sqlx"),
            format!("config {{ type: \"declaration\", schema: \"raw\", name: \"{table}\" }}\n"),
        ));
        files.push((
            format!("definitions/stg/{table}.sqlx"),
            MIRROR
                .replace("raw.TABLE", &format!("raw.{table}"))
                .replace(
                    "schema: \"stg\"",
                    &format!("schema: \"stg\", name: \"{table}\""),
                ),
        ));
    }
    for (name, dataset, column) in [
        ("raw_names", "raw", "s.stop_name"),
        ("raw_zones", "raw", "s.zone"),
        ("stg_names", "stg", "s.stop_name"),
        ("stg_zones", "stg", "s.zone"),
    ] {
        files.push((
            format!("definitions/rpt/{name}.sqlx"),
            format!(
                "config {{ type: \"table\", schema: \"rpt\" }}\nSELECT r.id, r.name, {column} FROM {dataset}.routes AS r JOIN {dataset}.stops AS s ON s.route_id = r.id WHERE r.name != '{name}'\n"
            ),
        ));
    }
    for (rel, body) in &files {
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

    assert_eq!(doc["total"], 1, "{doc}");
    let cluster = &doc["clusters"][0];
    let consumers = cluster["consumers"].as_array().unwrap();
    let models = cluster["models"].as_array().unwrap();
    for name in ["raw_names", "raw_zones", "stg_names", "stg_zones"] {
        let model = Value::from(format!("p.rpt.{name}"));
        assert!(models.contains(&model), "{name}: {doc}");
    }
    assert_eq!(models.len(), 4, "{doc}");
    let joins = cluster["joins"].as_array().unwrap();
    assert_eq!(joins.len(), 1, "{doc}");
    assert_eq!(
        joins[0]["tables"],
        serde_json::json!(["p.raw.routes", "p.raw.stops"]),
        "{doc}"
    );
    // each report filters its own rows, so the core is a new one, read from the mirrors
    assert_eq!(cluster["base"]["kind"], "new", "{doc}");
    let sql = cluster["base"]["sql"].as_str().unwrap();
    assert!(
        sql.contains("p.stg.routes") && sql.contains("p.stg.stops"),
        "{doc}"
    );
    assert_eq!(consumers.len(), 4, "{doc}");
    for consumer in consumers {
        assert!(consumer["rewrite_sql"].is_string(), "{doc}");
        assert_eq!(consumer["status"], "hypothesis", "{doc}");
    }
}
