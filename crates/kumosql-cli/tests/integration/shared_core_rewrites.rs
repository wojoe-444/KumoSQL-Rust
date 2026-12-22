//! `kumosql shared-core` emits the base, the thin rewrites and the checks for consumers that keep
//! their own `DISTINCT`, rollup, ranking, limit, subqueries and lookup tables.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const JOINS: &str = "FROM ${ref(\"raw\", \"orders\")} AS o JOIN ${ref(\"raw\", \"shipments\")} AS s ON o.order_id = s.order_id JOIN ${ref(\"raw\", \"carriers\")} AS c ON s.carrier_id = c.carrier_id";

const CONSUMERS: [(&str, &str, &str); 7] = [
    (
        "carrier_statuses",
        "SELECT DISTINCT c.carrier_name, o.status {joins}",
        "SELECT DISTINCT",
    ),
    (
        "orders_per_carrier",
        "WITH per_order AS (SELECT o.order_id, c.carrier_name, SUM(s.weight) AS weight {joins} GROUP BY o.order_id, c.carrier_name) SELECT carrier_name, COUNT(*) AS orders, MAX(weight) AS heaviest FROM per_order GROUP BY carrier_name",
        "GROUP BY carrier_name",
    ),
    (
        "heaviest_shipment",
        "SELECT o.order_id, c.carrier_name, s.weight {joins} QUALIFY ROW_NUMBER() OVER (PARTITION BY o.order_id ORDER BY s.weight DESC) = 1",
        "QUALIFY ROW_NUMBER() OVER",
    ),
    (
        "latest_state",
        "WITH latest AS (SELECT order_id, state FROM ${ref(\"raw\", \"events\")} WHERE state IS NOT NULL QUALIFY ROW_NUMBER() OVER (PARTITION BY order_id ORDER BY seq DESC) = 1) SELECT DISTINCT o.order_id, c.carrier_name, l.state {joins} LEFT JOIN latest AS l ON l.order_id = o.order_id",
        "LEFT JOIN latest AS l",
    ),
    (
        "ten_heaviest",
        "SELECT s.shipment_id, c.carrier_name, s.weight {joins} ORDER BY s.weight DESC, s.shipment_id LIMIT 10",
        "LIMIT 10",
    ),
    (
        "tracked_orders",
        "SELECT DISTINCT o.order_id, c.carrier_name {joins} WHERE o.order_id IN (SELECT order_id FROM ${ref(\"raw\", \"events\")})",
        "core.order_id IN (",
    ),
    (
        "unsent_shipments",
        "SELECT s.shipment_id, c.carrier_name {joins} WHERE NOT EXISTS (SELECT 1 FROM ${ref(\"raw\", \"events\")} AS e WHERE e.order_id = o.order_id AND e.state = 'sent')",
        "e.order_id = core.order_id",
    ),
];

fn project(name: &str, extra: &[(&str, &str)]) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-shared-core-rewrites")
        .join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let mut files = vec![(
        "workflow_settings.yaml".to_string(),
        "defaultProject: p\ndefaultDataset: rpt\n".to_string(),
    )];
    for table in ["orders", "shipments", "carriers", "events"] {
        files.push((
            format!("definitions/sources/{table}.sqlx"),
            format!("config {{ type: \"declaration\", schema: \"raw\", name: \"{table}\" }}\n"),
        ));
    }
    let consumers = CONSUMERS.iter().map(|(name, sql, _)| (*name, *sql));
    for (model, sql) in consumers.chain(extra.iter().copied()) {
        let dataset = if model.ends_with("core") {
            "mart"
        } else {
            "rpt"
        };
        files.push((
            format!("definitions/{model}.sqlx"),
            format!(
                "config {{ type: \"table\", schema: \"{dataset}\" }}\n{}\n",
                sql.replace("{joins}", JOINS)
            ),
        ));
    }
    for (rel, body) in files {
        let target = dir.join(rel);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, body).unwrap();
    }
    dir
}

fn cluster(dir: &Path) -> Value {
    let out = Process::new(BIN)
        .args(["shared-core", dir.to_str().unwrap(), "--no-config"])
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .expect("kumosql binary runs");
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["total"], 1, "{doc:#}");
    doc["clusters"][0].clone()
}

/// The SQL in `value`, which must be there and parse.
fn sql(value: &Value, context: &Value) -> String {
    let text = value.as_str().unwrap_or_else(|| panic!("{context:#}"));
    kumosql_sql::parse_query(text).unwrap_or_else(|e| panic!("{e}\n{text}"));
    text.to_string()
}

fn every_consumer_is_rewritten(cluster: &Value) {
    let base = &cluster["base"];
    let table = base["table"].as_str().unwrap();
    sql(&base["sql"], cluster);
    assert!(
        !base["columns_to_add"].as_array().unwrap().is_empty(),
        "{base:#}"
    );
    for (name, _, kept) in CONSUMERS {
        let consumer = cluster["consumers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["model"] == format!("p.rpt.{name}"))
            .unwrap_or_else(|| panic!("{name}: {cluster:#}"));
        let rewrite = sql(&consumer["rewrite_sql"], consumer);
        assert!(rewrite.contains(table), "{rewrite}");
        assert!(rewrite.contains(kept), "{rewrite}");
        assert!(!rewrite.contains("p.raw.shipments"), "{rewrite}");
        let check = sql(&consumer["check_sql"], consumer);
        assert!(
            check.contains("kumo_core") && check.contains("violations"),
            "{check}"
        );
        assert!(check.contains("p.raw.shipments"), "{check}");
        kumosql_sql::validate_generated_readonly_query(&check).unwrap();
        // `proven` only on an admitted proof; never assumed
        let status = consumer["status"].as_str().unwrap();
        assert!(["hypothesis", "proven"].contains(&status), "{consumer:#}");
    }
    let latest = cluster["consumers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["model"] == "p.rpt.latest_state")
        .unwrap();
    let rewrite = latest["rewrite_sql"].as_str().unwrap();
    assert!(
        rewrite.contains("latest AS (") && rewrite.contains("p.raw.events"),
        "{rewrite}"
    );
}

#[test]
fn a_new_core_comes_with_every_rewrite_and_check() {
    let cluster = cluster(&project("new", &[]));
    assert_eq!(cluster["base"]["kind"], "new", "{cluster:#}");
    every_consumer_is_rewritten(&cluster);
}

#[test]
fn an_existing_base_lacking_columns_comes_with_every_rewrite_and_check() {
    let core = "SELECT s.shipment_id, o.order_id, c.carrier_name {joins}";
    let cluster = cluster(&project("existing", &[("shipment_core", core)]));
    assert_eq!(cluster["base"]["kind"], "existing", "{cluster:#}");
    assert_eq!(
        cluster["base"]["table"], "p.mart.shipment_core",
        "{cluster:#}"
    );
    let added: Vec<&str> = cluster["base"]["columns_to_add"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["name"].as_str())
        .collect();
    assert!(
        added.contains(&"status") && added.contains(&"weight"),
        "{added:?}"
    );
    every_consumer_is_rewritten(&cluster);
}

/// Consumers no whole `SELECT` of which fits the base: they read its tables from it one by one.
const BY_TABLE: [(&str, &str, &str); 4] = [
    (
        "orders_with_carriers",
        "SELECT DISTINCT o.order_id, c.carrier_name FROM ${ref(\"raw\", \"orders\")} AS o LEFT JOIN ${ref(\"raw\", \"shipments\")} AS s ON o.order_id = s.order_id LEFT JOIN ${ref(\"raw\", \"carriers\")} AS c ON s.carrier_id = c.carrier_id",
        "LEFT JOIN",
    ),
    (
        "weight_per_order",
        "WITH w AS (SELECT order_id, carrier_id, SUM(weight) AS weight FROM ${ref(\"raw\", \"shipments\")} GROUP BY order_id, carrier_id) SELECT o.order_id, w.weight, c.carrier_name FROM ${ref(\"raw\", \"orders\")} AS o JOIN w ON o.order_id = w.order_id JOIN ${ref(\"raw\", \"carriers\")} AS c ON w.carrier_id = c.carrier_id",
        "GROUP BY order_id, carrier_id",
    ),
    (
        "all_states",
        "SELECT e.state, c.carrier_name {joins} FULL JOIN ${ref(\"raw\", \"events\")} AS e ON e.order_id = o.order_id",
        "FULL JOIN",
    ),
    (
        "order_rows",
        "SELECT o.*, c.carrier_name {joins}",
        "o.*",
    ),
];

#[test]
fn consumers_whose_joins_cannot_move_read_the_base_by_table() {
    let core = "SELECT s.shipment_id, o.order_id, c.carrier_name {joins}";
    let mut extra = vec![("shipment_core", core)];
    extra.extend(BY_TABLE.iter().map(|(name, sql, _)| (*name, *sql)));
    let cluster = cluster(&project("by-table", &extra));
    assert_eq!(
        cluster["base"]["table"], "p.mart.shipment_core",
        "{cluster:#}"
    );
    every_consumer_is_rewritten(&cluster);
    for (name, _, kept) in BY_TABLE {
        let consumers = cluster["consumers"].as_array().unwrap();
        let consumer = consumers
            .iter()
            .find(|c| c["model"] == format!("p.rpt.{name}"))
            .unwrap_or_else(|| panic!("{name}: {cluster:#}"));
        let rewrite = sql(&consumer["rewrite_sql"], consumer);
        assert!(rewrite.contains("`p.mart.shipment_core`"), "{rewrite}");
        assert!(rewrite.contains(kept), "{rewrite}");
        let check = sql(&consumer["check_sql"], consumer);
        kumosql_sql::validate_generated_readonly_query(&check).unwrap();
        assert_eq!(consumer["status"], "hypothesis");
        let notes = consumer["notes"].to_string();
        assert!(notes.contains("from the base one at a time"), "{notes}");
    }
}

#[test]
fn unknown_columns_and_unresolved_expressions_still_get_a_rewrite_and_a_check() {
    let stars = "SELECT * FROM ${ref(\"raw\", \"orders\")} JOIN ${ref(\"raw\", \"shipments\")} USING (order_id) JOIN ${ref(\"raw\", \"carriers\")} USING (carrier_id)";
    let cutoff = "SELECT DISTINCT s.shipment_id, c.carrier_name {joins} WHERE s.weight > ${rules.lightest()}";
    let core = "SELECT s.shipment_id, o.order_id, c.carrier_name {joins}";
    let cluster = cluster(&project(
        "unknown",
        &[
            ("shipment_core", core),
            ("all_columns", stars),
            ("heavy", cutoff),
        ],
    ));
    every_consumer_is_rewritten(&cluster);
    let consumer = |name: &str| -> &Value {
        let all = cluster["consumers"].as_array().unwrap();
        all.iter()
            .find(|c| c["model"] == format!("p.rpt.{name}"))
            .unwrap_or_else(|| panic!("{name}: {cluster:#}"))
    };
    for name in ["all_columns", "heavy"] {
        let consumer = consumer(name);
        let rewrite = sql(&consumer["rewrite_sql"], consumer);
        assert!(rewrite.contains("p.mart.shipment_core"), "{rewrite}");
        sql(&consumer["check_sql"], consumer);
        assert_eq!(consumer["status"], "hypothesis", "{consumer:#}");
    }
    let notes = consumer("heavy")["notes"].to_string();
    assert!(notes.contains("${rules.lightest()}"), "{notes}");
}
