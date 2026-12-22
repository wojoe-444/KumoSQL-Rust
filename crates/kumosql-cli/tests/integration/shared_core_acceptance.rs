//! `kumosql shared-core` end to end on a synthetic delivery project: raw tables, staging mirrors,
//! report models that copy one multi-table core (half over raw, half over staging), a canonical
//! stop fact and route dimension, and UNION ALL summaries. Offline, with no stand-ins supplied.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use kumosql_cli::Command;
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const MARKET_BY_REGION: &str = "CASE WHEN r.region IN ('NY', 'NJ', 'PA') THEN 'northeast' WHEN r.region IN ('CA', 'OR', 'WA') THEN 'west' ELSE 'central' END";

const STAGING: &str = r#"config {
  type: "incremental",
  schema: "stg",
  uniqueKey: ["id"]
}

WITH base AS (
  SELECT * EXCEPT (loaded_at) FROM ${ref("raw", "{table}")}
),
ts AS (
  SELECT id, loaded_at FROM ${ref("raw", "{table}")}
),
re_base AS (
  SELECT base.*, ts.loaded_at, FARM_FINGERPRINT(TO_JSON_STRING(base)) AS content_hash
  FROM base
  INNER JOIN ts ON base.id = ts.id
)
SELECT
  re_base.*,
  {derived},
  CASE
    WHEN prev.id IS NOT NULL AND prev.content_hash = re_base.content_hash THEN prev.last_modified_ts
    ELSE CURRENT_DATETIME('UTC')
  END AS last_modified_ts
FROM re_base
LEFT JOIN ${self()} AS prev ON re_base.id = prev.id
"#;

const STOP_FACT: &str = r#"config { type: "table", schema: "core" }

WITH spine AS (
  SELECT st.id AS stop_id, st.route_id, CAST(NULL AS STRING) AS order_id, 'stop' AS record_type
  FROM ${ref("stg", "stops")} AS st
  UNION ALL
  SELECT st.id, st.route_id, od.id, 'order'
  FROM ${ref("stg", "orders")} AS od
  JOIN ${ref("stg", "stops")} AS st ON od.stop_id = st.id
  UNION ALL
  SELECT CAST(NULL AS STRING), rt.id, CAST(NULL AS STRING), 'route'
  FROM ${ref("stg", "routes")} AS rt
)
SELECT
  spine.stop_id,
  spine.order_id,
  spine.route_id,
  spine.record_type,
  r.route_code,
  r.resource_id,
  r.depot_id,
  r.planned_date,
  COALESCE(r.planned_date, DATE(r.scheduled_start_ts)) AS route_date,
  {market} AS market,
  s.sequence_no,
  s.stop_type,
  s.status AS stop_status,
  s.planned_arrival_ts,
  s.arrived_ts,
  o.customer_id,
  o.status AS order_status,
  o.amount_cents
FROM spine
LEFT JOIN ${ref("stg", "routes")} AS r ON spine.route_id = r.id
LEFT JOIN ${ref("stg", "stops")} AS s ON spine.stop_id = s.id
LEFT JOIN ${ref("stg", "orders")} AS o ON spine.order_id = o.id
"#;

const DIM_ROUTE: &str = r#"config { type: "table", schema: "core" }

SELECT
  route_id,
  ANY_VALUE(route_code) AS route_code,
  ANY_VALUE(route_date) AS route_date,
  ANY_VALUE(market) AS market,
  COUNT(DISTINCT stop_id) AS stops,
  COUNTIF(record_type = 'order') AS orders,
  SUM(IF(record_type = 'order', amount_cents, 0)) / 100 AS revenue
FROM ${ref("core", "stop_fact")}
GROUP BY route_id
"#;

/// The reports over the raw tables. `{market}` is the region definition of `market`.
const RAW_REPORTS: [(&str, &str); 5] = [
    (
        "route_day_performance",
        r#"SELECT
  COALESCE(r.planned_date, DATE(r.scheduled_start_ts)) AS route_date,
  {market} AS market,
  COUNT(DISTINCT s.id) AS stops,
  COUNT(o.id) AS orders,
  SUM(o.weight_kg) AS weight_kg
FROM ${ref("raw", "orders")} AS o
JOIN ${ref("raw", "stops")} AS s ON o.stop_id = s.id
JOIN ${ref("raw", "routes")} AS r ON s.route_id = r.id
WHERE r.planned_date >= DATE_SUB(CURRENT_DATE(), INTERVAL 30 DAY)
GROUP BY route_date, market
"#,
    ),
    (
        "market_customers",
        r#"SELECT DISTINCT
  {market} AS market,
  cu.segment,
  o.customer_id,
  s.city
FROM ${ref("raw", "stops")} AS s
JOIN ${ref("raw", "routes")} AS r ON s.route_id = r.id
JOIN ${ref("raw", "orders")} AS o ON o.stop_id = s.id
LEFT JOIN ${ref("raw", "customers")} AS cu ON o.customer_id = cu.id
WHERE o.status != 'cancelled'
"#,
    ),
    (
        "latest_stop_per_route",
        r#"SELECT
  r.id AS route_id,
  r.route_code,
  r.planned_date AS route_date,
  COALESCE(r.market_code, r.region) AS market,
  s.id AS stop_id,
  s.city,
  s.postal_code,
  o.status AS order_status
FROM ${ref("raw", "routes")} AS r
JOIN ${ref("raw", "stops")} AS s ON s.route_id = r.id
JOIN ${ref("raw", "orders")} AS o ON o.stop_id = s.id
QUALIFY ROW_NUMBER() OVER (PARTITION BY r.id ORDER BY s.sequence_no DESC, o.id) = 1
"#,
    ),
    (
        "resource_utilization",
        r#"WITH current_resource AS (
  SELECT id, resource_type, contractor_flag
  FROM ${ref("raw", "resources")}
  WHERE active
  QUALIFY ROW_NUMBER() OVER (PARTITION BY id ORDER BY loaded_at DESC) = 1
)
SELECT
  COALESCE(DATE(s.arrived_ts), r.planned_date) AS route_date,
  res.resource_type,
  res.contractor_flag,
  COUNT(*) AS orders,
  SUM(o.weight_kg) AS weight_kg
FROM ${ref("raw", "orders")} AS o
JOIN ${ref("raw", "stops")} AS s ON o.stop_id = s.id
JOIN ${ref("raw", "routes")} AS r ON s.route_id = r.id
LEFT JOIN current_resource AS res ON r.resource_id = res.id
WHERE s.status = 'completed'
GROUP BY 1, 2, 3
"#,
    ),
    (
        "postal_volume",
        r#"SELECT
  UPPER(SUBSTR(s.postal_code, 1, 3)) AS market,
  DATE_TRUNC(r.planned_date, MONTH) AS month,
  s.city,
  SUM(o.weight_kg) AS weight_kg,
  SUM(o.amount_cents) / 100 AS revenue
FROM ${ref("raw", "orders")} AS o
JOIN ${ref("raw", "stops")} AS s ON o.stop_id = s.id
JOIN ${ref("raw", "routes")} AS r ON s.route_id = r.id
WHERE r.planned_date BETWEEN '2024-01-01' AND '2024-12-31'
GROUP BY 1, 2, 3
"#,
    ),
];

/// The reports over the staging mirrors (resources, depots and customers have none).
const STAGING_REPORTS: [(&str, &str); 5] = [
    (
        "driver_scorecard",
        r#"SELECT
  res.resource_name,
  res.resource_type,
  DATE(s.planned_arrival_ts) AS route_date,
  {market} AS market,
  COUNTIF(s.arrived_ts > s.planned_arrival_ts) AS late_stops,
  COUNT(o.id) AS orders
FROM ${ref("stg", "orders")} AS o
JOIN ${ref("stg", "stops")} AS s ON o.stop_id = s.id
JOIN ${ref("stg", "routes")} AS r ON s.route_id = r.id
JOIN ${ref("raw", "resources")} AS res ON r.resource_id = res.id
GROUP BY 1, 2, 3, 4
"#,
    ),
    (
        "late_stop_exceptions",
        r#"SELECT
  s.id AS stop_id,
  o.id AS order_id,
  r.route_key,
  COALESCE(r.planned_date, DATE(r.scheduled_start_ts)) AS route_date,
  COALESCE(r.market_code, r.region) AS market,
  s.city,
  CASE
    WHEN s.arrived_ts IS NULL THEN 'missing'
    WHEN s.arrived_ts > s.planned_arrival_ts THEN 'late'
    ELSE 'on_time'
  END AS arrival_status
FROM ${ref("stg", "stops")} AS s
JOIN ${ref("stg", "routes")} AS r ON s.route_id = r.id
JOIN ${ref("stg", "orders")} AS o ON o.stop_id = s.id
WHERE s.stop_type = 'delivery' AND r.planned_date >= '2024-06-01'
"#,
    ),
    (
        "customer_first_delivery",
        r#"SELECT
  o.customer_id,
  cu.segment,
  r.planned_date AS route_date,
  UPPER(SUBSTR(s.postal_code, 1, 3)) AS market,
  o.amount
FROM ${ref("stg", "orders")} AS o
JOIN ${ref("stg", "stops")} AS s ON o.stop_id = s.id
JOIN ${ref("stg", "routes")} AS r ON s.route_id = r.id
LEFT JOIN ${ref("raw", "customers")} AS cu ON o.customer_id = cu.id
WHERE o.status = 'delivered'
QUALIFY ROW_NUMBER() OVER (PARTITION BY o.customer_id ORDER BY s.arrived_ts, o.id) = 1
"#,
    ),
    (
        "open_backlog_by_depot",
        r#"WITH open_depots AS (
  SELECT id, depot_name FROM ${ref("raw", "depots")} WHERE closed_date IS NULL
)
SELECT
  d.depot_name,
  r.planned_date AS route_date,
  {market} AS market,
  COUNT(*) AS backlog,
  SUM(o.weight_kg) AS weight_kg
FROM ${ref("stg", "orders")} AS o
JOIN ${ref("stg", "stops")} AS s ON o.stop_id = s.id
JOIN ${ref("stg", "routes")} AS r ON s.route_id = r.id
LEFT JOIN open_depots AS d ON r.depot_id = d.id
WHERE o.status IN ('new', 'assigned')
  AND r.planned_date >= DATE_SUB(CURRENT_DATE(), INTERVAL 14 DAY)
GROUP BY 1, 2, 3
"#,
    ),
    (
        "fleet_mix",
        r#"SELECT DISTINCT
  res.resource_type,
  res.contractor_flag,
  COALESCE(r.market_code, r.region) AS market,
  DATE_TRUNC(r.planned_date, WEEK) AS week
FROM ${ref("stg", "stops")} AS s
JOIN ${ref("stg", "routes")} AS r ON s.route_id = r.id
JOIN ${ref("stg", "orders")} AS o ON o.stop_id = s.id
JOIN ${ref("raw", "resources")} AS res ON r.resource_id = res.id
WHERE s.status != 'skipped'
"#,
    ),
];

const STATE: &str = "CASE WHEN r.status IN ('new', 'assigned') THEN 'open' WHEN r.status = 'cancelled' THEN 'cancelled' ELSE 'closed' END";

/// Three copies of one summary core, each a union over its own window: alike enough to cluster,
/// with nothing but the set operation to build on.
const SUMMARIES: [(&str, &str); 3] = [
    (
        "network_status",
        r#"SELECT 'resource' AS entity, res.resource_type AS label, {state} AS state, COUNT(*) AS n
FROM ${ref("raw", "routes")} AS r
JOIN ${ref("raw", "resources")} AS res ON r.resource_id = res.id
GROUP BY 1, 2, 3
UNION ALL
SELECT 'depot', d.depot_name, {state}, COUNT(*)
FROM ${ref("raw", "routes")} AS r
JOIN ${ref("raw", "depots")} AS d ON r.depot_id = d.id
GROUP BY 1, 2, 3
"#,
    ),
    (
        "network_status_recent",
        r#"SELECT 'resource' AS entity, res.resource_type AS label, {state} AS state, COUNT(*) AS n
FROM ${ref("raw", "routes")} AS r
JOIN ${ref("raw", "resources")} AS res ON r.resource_id = res.id
WHERE r.planned_date >= DATE_SUB(CURRENT_DATE(), INTERVAL 7 DAY)
GROUP BY 1, 2, 3
UNION ALL
SELECT 'depot', d.depot_name, {state}, COUNT(*)
FROM ${ref("raw", "routes")} AS r
JOIN ${ref("raw", "depots")} AS d ON r.depot_id = d.id
WHERE r.planned_date >= DATE_SUB(CURRENT_DATE(), INTERVAL 7 DAY)
GROUP BY 1, 2, 3
"#,
    ),
    (
        "assignment_status",
        r#"SELECT 'depot' AS entity, d.depot_name AS label, {state} AS state, COUNT(DISTINCT r.id) AS n
FROM ${ref("stg", "routes")} AS r
JOIN ${ref("raw", "depots")} AS d ON r.depot_id = d.id
GROUP BY 1, 2, 3
UNION ALL
SELECT 'resource', res.resource_type, {state}, COUNT(DISTINCT r.id)
FROM ${ref("stg", "routes")} AS r
JOIN ${ref("raw", "resources")} AS res ON r.resource_id = res.id
GROUP BY 1, 2, 3
"#,
    ),
];

fn project() -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-shared-core-acceptance")
        .join(format!("delivery-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let mut files = vec![
        (
            "workflow_settings.yaml".to_string(),
            "defaultProject: p\ndefaultDataset: analytics\n".to_string(),
        ),
        (
            "definitions/core/stop_fact.sqlx".to_string(),
            STOP_FACT.replace("{market}", MARKET_BY_REGION),
        ),
        (
            "definitions/core/dim_route.sqlx".to_string(),
            DIM_ROUTE.to_string(),
        ),
    ];
    for table in [
        "routes",
        "stops",
        "orders",
        "resources",
        "depots",
        "customers",
    ] {
        files.push((
            format!("definitions/sources/{table}.sqlx"),
            format!("config {{ type: \"declaration\", schema: \"raw\", name: \"{table}\" }}\n"),
        ));
    }
    for (table, derived) in [
        ("routes", "UPPER(TRIM(re_base.route_code)) AS route_key"),
        (
            "stops",
            "DATE(re_base.planned_arrival_ts) AS planned_arrival_date",
        ),
        ("orders", "ROUND(re_base.amount_cents / 100, 2) AS amount"),
    ] {
        files.push((
            format!("definitions/stg/{table}.sqlx"),
            STAGING
                .replace("{table}", table)
                .replace("{derived}", derived),
        ));
    }
    for (name, body) in RAW_REPORTS.iter().chain(&STAGING_REPORTS) {
        files.push((
            format!("definitions/rpt/{name}.sqlx"),
            format!(
                "config {{ type: \"table\", schema: \"rpt\" }}\n\n{}",
                body.replace("{market}", MARKET_BY_REGION)
            ),
        ));
    }
    for (name, body) in SUMMARIES {
        files.push((
            format!("definitions/summary/{name}.sqlx"),
            format!(
                "config {{ type: \"table\", schema: \"summary\" }}\n\n{}",
                body.replace("{state}", STATE)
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

fn strings(values: &Value) -> Vec<&str> {
    values
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect()
}

#[test]
fn raw_and_staging_copies_share_the_canonical_base() {
    let dir = project();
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

    let reports: Vec<String> = RAW_REPORTS
        .iter()
        .chain(&STAGING_REPORTS)
        .map(|(name, _)| format!("p.rpt.{name}"))
        .collect();
    let clusters = doc["clusters"].as_array().unwrap();
    for cluster in clusters {
        let table = cluster["base"]["table"].as_str().unwrap();
        assert!(!table.contains("(a set operation)"), "{table}: {doc}");
    }

    // One cluster, ranked first, holds every raw and staging report.
    let first = &clusters[0];
    let models = strings(&first["models"]);
    for report in &reports {
        assert!(models.contains(&report.as_str()), "{report}: {doc}");
        let elsewhere = clusters[1..]
            .iter()
            .any(|c| strings(&c["models"]).contains(&report.as_str()));
        assert!(!elsewhere, "{report} is in a second cluster: {doc}");
    }
    for (name, _) in SUMMARIES {
        let summary = format!("p.summary.{name}");
        assert!(!models.contains(&summary.as_str()), "{summary}: {doc}");
    }
    // The summaries do repeat a core, so the checks above are not idle: they are a lower cluster
    // or are left out for want of a real table.
    let clustered = clusters[1..]
        .iter()
        .any(|c| strings(&c["models"]).contains(&"p.summary.network_status"));
    let left_out = doc["skipped"]["cluster_without_a_real_base_table"].as_u64() >= Some(1);
    assert!(clustered || left_out, "{doc}");

    // Its base is the canonical model, with the columns that model lacks.
    let base = &first["base"];
    assert_eq!(base["kind"], "existing", "{base}");
    let table = base["table"].as_str().unwrap();
    assert!(
        ["p.core.stop_fact", "p.core.dim_route"].contains(&table),
        "{base}"
    );
    assert!(base["sql"].is_string(), "{base}");
    let added: BTreeSet<&str> = base["columns_to_add"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert!(!added.is_empty(), "{base}");
    for wanted in ["city", "weight_kg", "resource_type"] {
        assert!(added.contains(wanted), "{wanted}: {added:?}");
    }

    // Every competing definition of `market` and `route_date` is listed with who writes it.
    let conflicts = first["conflicts"].as_array().unwrap();
    let definitions = |concept: &str| -> Vec<(String, Vec<&str>)> {
        let conflict = conflicts
            .iter()
            .find(|c| c["kind"] == "column" && c["concept"] == concept)
            .unwrap_or_else(|| panic!("no column conflict on {concept}: {conflicts:?}"));
        conflict["definitions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| {
                let text = d["expression"].as_str().unwrap().to_lowercase();
                (text, strings(&d["models"]))
            })
            .collect()
    };
    // one definition is one entry: raw and staging writers of it are listed together
    let listed = |concept: &str, is: &dyn Fn(&str) -> bool, who: &[&str]| {
        let all = definitions(concept);
        let together = all.iter().any(|(text, writers)| {
            is(text)
                && who
                    .iter()
                    .all(|name| writers.contains(&format!("p.rpt.{name}").as_str()))
        });
        assert!(together, "{concept} {who:?}: {all:?}");
    };
    listed(
        "market",
        &|t| t.contains("northeast"),
        &[
            "route_day_performance",
            "market_customers",
            "driver_scorecard",
            "open_backlog_by_depot",
        ],
    );
    listed(
        "market",
        &|t| t.contains("market_code"),
        &["latest_stop_per_route", "late_stop_exceptions", "fleet_mix"],
    );
    listed(
        "market",
        &|t| t.contains("postal_code"),
        &["postal_volume", "customer_first_delivery"],
    );
    listed(
        "route_date",
        &|t| t.contains("scheduled_start_ts"),
        &["route_day_performance", "late_stop_exceptions"],
    );
    listed(
        "route_date",
        &|t| t.ends_with(".planned_date"),
        &[
            "latest_stop_per_route",
            "customer_first_delivery",
            "open_backlog_by_depot",
        ],
    );
    listed(
        "route_date",
        &|t| t.contains("arrived_ts"),
        &["resource_utilization"],
    );
    listed(
        "route_date",
        &|t| t.contains("planned_arrival_ts"),
        &["driver_scorecard"],
    );

    // Every report is a consumer with a rewrite over the base and a check of it.
    let consumers = first["consumers"].as_array().unwrap();
    let named: BTreeSet<&str> = consumers
        .iter()
        .map(|c| c["model"].as_str().unwrap())
        .collect();
    for report in &reports {
        assert!(named.contains(report.as_str()), "{report}: {named:?}");
    }
    for consumer in consumers {
        let rewrite = consumer["rewrite_sql"]
            .as_str()
            .unwrap_or_else(|| panic!("no rewrite: {consumer}"));
        assert!(
            rewrite.replace('`', "").contains(table),
            "does not read {table}: {consumer}"
        );
        assert!(consumer["check_sql"].is_string(), "no check: {consumer}");
        let status = consumer["status"].as_str().unwrap();
        assert!(["hypothesis", "proven"].contains(&status), "{consumer}");
    }
}
