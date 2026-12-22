//! `kumosql shared-core` recommends the canonical table deeper in the graph, through the binary on
//! synthetic Dataform projects, offline and with no stand-in contract.

use std::fs;
use std::path::Path;
use std::process::{Command as Process, Stdio};

use kumosql_cli::Command;
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const JOINS: &str = "FROM p.raw.orders AS o JOIN p.raw.stops AS s ON o.stop_id = s.stop_id JOIN p.raw.routes AS r ON s.route_id = r.route_id";
const SIZE: &str =
    "CASE WHEN o.amount > 100 THEN 'large' WHEN o.amount > 10 THEN 'medium' ELSE 'small' END";

type Models = Vec<(&'static str, &'static str, String)>;

fn stop_reports() -> Models {
    let report = |extra: &str, filter: &str| {
        format!("SELECT o.order_id, s.stop_name, r.route_name, {extra} {JOINS}{filter}")
    };
    let size = format!("{SIZE} AS size_band");
    vec![
        ("rpt", "order_stops", report(&size, "")),
        ("rpt", "open_orders", report(&size, " WHERE o.amount > 0")),
        ("rpt", "order_amounts", report("o.amount", "")),
    ]
}

fn route_reports() -> Models {
    let report = |total: &str| {
        format!("SELECT r.route_id, r.route_name, {total} AS total {JOINS} GROUP BY 1, 2")
    };
    vec![
        ("rpt", "route_amounts", report("SUM(o.amount)")),
        ("rpt", "route_orders", report("COUNT(*)")),
    ]
}

/// A fact over a union spine of two branches that read the same raw tables.
fn union_fact() -> (&'static str, &'static str, String) {
    let branch = |kind: &str| {
        format!("SELECT s.stop_id, s.route_id, o.order_id, o.amount FROM p.raw.stops AS s JOIN p.raw.orders AS o ON o.stop_id = s.stop_id WHERE s.stop_kind {kind} 'bus'")
    };
    let sql = format!(
        "WITH spine AS ({} UNION ALL {}) SELECT sp.stop_id, sp.route_id, sp.order_id, sp.amount, r.route_name FROM spine AS sp JOIN p.raw.routes AS r ON sp.route_id = r.route_id",
        branch("="),
        branch("!=")
    );
    ("core", "stop_fact", sql)
}

fn dim_route() -> (&'static str, &'static str, String) {
    ("core", "dim_route", "SELECT route_id, ANY_VALUE(route_name) AS route_name, SUM(amount) AS amount FROM ${ref(\"core\", \"stop_fact\")} GROUP BY route_id".into())
}

/// Writes the project, runs the binary and returns the only cluster.
fn cluster(name: &str, models: &Models) -> Value {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-shared-core-existing")
        .join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("definitions")).unwrap();
    fs::write(
        dir.join("workflow_settings.yaml"),
        "defaultProject: p\ndefaultDataset: d\n",
    )
    .unwrap();
    for (dataset, table, sql) in models {
        fs::write(
            dir.join("definitions").join(format!("{table}.sqlx")),
            format!("config {{ type: \"table\", schema: \"{dataset}\" }}\n{sql}\n"),
        )
        .unwrap();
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
    let schema: Value = serde_json::from_str(Command::SharedCore.json_schema()).unwrap();
    let errors: Vec<String> = jsonschema::validator_for(&schema)
        .unwrap()
        .iter_errors(&doc)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:?}\n{doc}");
    assert_eq!(doc["total"], 1, "{doc}");
    doc["clusters"][0].clone()
}

fn added(cluster: &Value) -> Vec<&str> {
    let columns = cluster["base"]["columns_to_add"].as_array().unwrap();
    columns
        .iter()
        .map(|c| c["expression"].as_str().unwrap())
        .collect()
}

#[test]
fn stop_level_reports_get_the_fact_built_over_a_union_spine() {
    let mut models = stop_reports();
    models.extend([union_fact(), dim_route()]);
    let c = cluster("union", &models);
    assert_eq!(c["base"]["kind"], "existing", "{c}");
    assert_eq!(c["base"]["table"], "p.core.stop_fact", "{c}");
    assert_eq!(c["base"]["grain_table"], "p.raw.orders", "{c}");
    assert_eq!(
        c["base"]["joins_to_add"].as_array().unwrap().len(),
        0,
        "{c}"
    );
    let columns = added(&c);
    assert!(columns.contains(&"p.raw.stops.stop_name"), "{columns:?}");
    assert!(columns.iter().any(|e| e.starts_with("CASE")), "{columns:?}");
    assert!(!columns.contains(&"p.raw.routes.route_name"), "{columns:?}");
}

#[test]
fn route_level_reports_get_a_canonical_table_and_never_a_report() {
    let mut models = route_reports();
    models.extend([union_fact(), dim_route()]);
    let c = cluster("routes", &models);
    assert_eq!(c["base"]["kind"], "existing", "{c}");
    let table = c["base"]["table"].as_str().unwrap();
    assert!(
        ["p.core.stop_fact", "p.core.dim_route"].contains(&table),
        "{c}"
    );
}

#[test]
fn a_model_too_large_to_inline_keeps_its_joins_for_its_readers() {
    let extras: String = (0..25)
        .map(|n| format!(" LEFT JOIN p.raw.extra_{n} AS x{n} ON x{n}.stop_id = s.stop_id"))
        .collect();
    let wide = format!("SELECT s.stop_id, s.route_id, r.route_name FROM p.raw.stops AS s JOIN p.raw.routes AS r ON s.route_id = r.route_id{extras}");
    let fact = "SELECT w.stop_id, w.route_name, o.order_id, o.amount FROM ${ref(\"core\", \"wide_stops\")} AS w JOIN p.raw.orders AS o ON o.stop_id = w.stop_id";
    let mut models = stop_reports();
    models.extend([
        ("core", "wide_stops", wide),
        ("core", "stop_fact", fact.to_string()),
    ]);
    let c = cluster("large", &models);
    assert_eq!(c["base"]["table"], "p.core.stop_fact", "{c}");
    assert_eq!(
        c["base"]["joins_to_add"].as_array().unwrap().len(),
        0,
        "{c}"
    );
    assert!(added(&c).contains(&"p.raw.stops.stop_name"), "{c}");
}

#[test]
fn a_table_deduplicated_by_qualify_is_a_base() {
    let fact = format!("SELECT o.order_id, o.amount, s.stop_id, r.route_name {JOINS} QUALIFY ROW_NUMBER() OVER (PARTITION BY o.order_id ORDER BY o.amount DESC) = 1");
    let mut models = stop_reports();
    models.push(("core", "order_fact", fact));
    let c = cluster("qualify", &models);
    assert_eq!(c["base"]["kind"], "existing", "{c}");
    assert_eq!(c["base"]["table"], "p.core.order_fact", "{c}");
    assert_eq!(c["base"]["grain"], serde_json::json!(["order_id"]), "{c}");
    assert!(added(&c).contains(&"p.raw.stops.stop_name"), "{c}");
    if let Some(sql) = c["base"]["sql"].as_str() {
        assert!(sql.contains("QUALIFY"), "{sql}");
    }
}
