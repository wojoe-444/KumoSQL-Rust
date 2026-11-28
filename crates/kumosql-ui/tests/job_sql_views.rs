//! Scheduled-job SQL beside a Dataform project and the BigQuery views it reads, in the UI (ports
//! the `ui --project` wiring of KumoSQL #958): `UiOptions::job_sql` loads job folders beside the
//! project, a view known from the saved catalog stops lineage as `opaque_view` without any call,
//! view definitions are read only behind the schema-lookup opt-in (and only with the free
//! `tables.get`), and the graph names where a model came from (`provenance`).

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use common::*;
use kumosql_pipeline::ColumnRef;
use kumosql_ui::{BigQueryAccess, Connections, UiOptions, UiServer};
use serde_json::{json, Value};

const DAILY_REVENUE: &str = "shop-analytics.marts.daily_revenue";
const CUSTOMERS: &str = "shop-analytics.marts.customers";
const ORDERS_DAILY: &str = "shop-legacy.sandbox.orders_daily";
const ORDERS_CLEAN: &str = "shop-legacy.sandbox.orders_clean";
const V_CUSTOMERS: &str = "shop-legacy.raw.v_customers";

fn write(root: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

/// A Dataform project whose models read a table an old scheduled job writes and a view.
fn project(root: &Path) {
    write(
        root,
        &[
            (
                "workflow_settings.yaml",
                "defaultProject: shop-analytics\ndefaultLocation: US\ndefaultDataset: marts\ndataformCoreVersion: 3.0.0\n",
            ),
            (
                "definitions/sources/orders_daily.sqlx",
                "config {\n  type: \"declaration\",\n  database: \"shop-legacy\",\n  schema: \"sandbox\",\n  name: \"orders_daily\"\n}\n",
            ),
            (
                "definitions/sources/v_customers.sqlx",
                "config {\n  type: \"declaration\",\n  database: \"shop-legacy\",\n  schema: \"raw\",\n  name: \"v_customers\"\n}\n",
            ),
            (
                "definitions/marts/daily_revenue.sqlx",
                "config { type: \"table\" }\n\nSELECT order_day, revenue AS daily_revenue\nFROM ${ref(\"orders_daily\")}\nWHERE revenue > 0\n",
            ),
            (
                "definitions/marts/customers.sqlx",
                "config { type: \"table\" }\n\nSELECT customer_id, name\nFROM ${ref(\"v_customers\")}\n",
            ),
        ],
    );
}

/// The old job: two steps through a temporary table, writing the declared table last.
fn jobs(root: &Path) {
    write(
        root,
        &[
            (
                "jobs.yaml",
                "defaults:\n  project: shop-legacy\n  dataset: sandbox\njobs:\n  - job_id: daily_orders\n    script: daily_orders.sql\n    steps:\n      - step: 1\n        destination: orders_clean\n      - step: 2\n        destination: sandbox.orders_daily\n",
            ),
            (
                "daily_orders.sql",
                "DECLARE run_date DATE DEFAULT CURRENT_DATE();\n\nCREATE TEMP TABLE paid AS\nSELECT order_id, amount, DATE(created_at) AS order_day\nFROM raw.orders\nWHERE status = 'paid';\n\nCREATE OR REPLACE TABLE orders_clean AS\nSELECT order_id, amount, order_day\nFROM paid\nWHERE order_day <= run_date;\n\nCREATE OR REPLACE TABLE sandbox.orders_daily AS\nSELECT order_day, SUM(amount) AS revenue\nFROM orders_clean\nGROUP BY order_day;\n",
            ),
        ],
    );
}

fn listing(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).unwrap().flatten() {
            if entry.path().is_dir() {
                stack.push(entry.path());
            } else {
                out.insert(entry.path(), std::fs::read(entry.path()).unwrap());
            }
        }
    }
    out
}

fn node<'a>(graph: &'a Value, id: &str) -> &'a Value {
    graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == id)
        .unwrap_or_else(|| panic!("{id} in {}", graph["nodes"]))
}

fn has_edge(graph: &Value, from: &str, to: &str) -> bool {
    graph["edges"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["from"] == from && e["to"] == to)
}

/// The schema lookup's opt-in decides these tests; one set in the environment overrides Settings.
fn lookup_set_in_environment() -> bool {
    std::env::var_os("KUMOSQL_SCHEMA_FETCH").is_some()
}

fn turn_lookup_on(home: &Path) {
    std::fs::write(
        home.join("state.json"),
        json!({"schema_fetch": {"enabled": true}}).to_string(),
    )
    .unwrap();
}

/// A saved catalog that knows `shop-legacy.raw.v_customers` is a view (no definition saved).
fn save_catalog_with_a_view(home: &Path) {
    let key = kumosql_bq::catalog::table_key("shop-legacy", "raw", "v_customers");
    let now = chrono::Utc::now().timestamp() as f64;
    let cache =
        json!({key: {"at": now, "data": {"id": "v_customers", "type": "VIEW", "schema": []}}});
    std::fs::write(
        home.join(kumosql_bq::catalog::CACHE_FILE_NAME),
        cache.to_string(),
    )
    .unwrap();
}

fn bigquery(mock: &Arc<kumosql_bq::MockTransport>) -> Connections {
    Connections {
        bigquery: Some(BigQueryAccess {
            transport: mock.clone(),
            tokens: Arc::new(kumosql_bq::Authenticator::new(mock.clone()).with_token("test-token")),
        }),
        github: None,
    }
}

#[test]
fn job_sql_is_loaded_beside_the_project_and_the_graph_names_each_job_step() {
    let folder = tempfile::tempdir().unwrap();
    let (root, job_folder) = (folder.path().join("dataform"), folder.path().join("jobs"));
    project(&root);
    jobs(&job_folder);
    let before = listing(folder.path());
    let (r, j) = (root.clone(), job_folder.clone());
    let running = start_with(move |o| {
        o.project = Some(r);
        o.job_sql = vec![j];
    });
    let graph = running.get("/api/graph");
    // each statement that writes a table is a model, carrying its job and step
    let daily = node(&graph, ORDERS_DAILY);
    assert_eq!(daily["kind"], "model", "{daily}");
    assert_eq!(
        daily["provenance"],
        json!({"job_id": "daily_orders", "step": 2})
    );
    assert_eq!(
        node(&graph, ORDERS_CLEAN)["provenance"],
        json!({"job_id": "daily_orders", "step": 1})
    );
    assert!(node(&graph, DAILY_REVENUE).get("provenance").is_none());
    assert!(
        has_edge(&graph, ORDERS_CLEAN, ORDERS_DAILY),
        "{}",
        graph["edges"]
    );
    assert!(
        has_edge(&graph, ORDERS_DAILY, DAILY_REVENUE),
        "{}",
        graph["edges"]
    );

    // lineage continues from the Dataform column through every job step
    let app = running.server.app();
    let loaded = kumosql_ui::live::loaded(app).unwrap();
    let trace = loaded
        .pipeline
        .trace_column(&ColumnRef::new(DAILY_REVENUE, "daily_revenue"));
    let chain: Vec<(String, Option<String>, Option<u32>)> = trace
        .hops
        .iter()
        .map(|h| (h.model.clone(), h.job_id.clone(), h.step))
        .collect();
    assert_eq!(
        chain,
        vec![
            (DAILY_REVENUE.to_string(), None, None),
            (
                ORDERS_DAILY.to_string(),
                Some("daily_orders".into()),
                Some(2)
            ),
            (
                ORDERS_CLEAN.to_string(),
                Some("daily_orders".into()),
                Some(1)
            ),
        ]
    );
    assert!(loaded
        .pipeline
        .diagnostics
        .iter()
        .any(|d| d.code == "job_sql_loaded"));
    // the same files with job SQL are analysed apart from the files alone
    assert_ne!(loaded.cache_key(), loaded.key);
    wait_for_analysis(&running);
    running.get("/api/cost");
    assert_eq!(
        listing(folder.path()),
        before,
        "a project or job folder changed"
    );

    // restarted on the same data folder without job SQL: the declared table is a source again,
    // and nothing saved for the load with jobs is shown
    let Running { server, home } = running;
    server.shutdown();
    let server = UiServer::start(UiOptions {
        project: Some(root),
        ..UiOptions::isolated(home.path())
    })
    .unwrap();
    let running = Running { server, home };
    let graph = running.get("/api/graph");
    let daily = node(&graph, ORDERS_DAILY);
    assert_eq!(daily["kind"], "source", "{daily}");
    assert!(daily.get("provenance").is_none());
    assert!(!graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n["id"] == ORDERS_CLEAN));
    let loaded = kumosql_ui::live::loaded(running.server.app()).unwrap();
    assert_eq!(loaded.cache_key(), loaded.key);
}

#[test]
fn job_sql_needs_a_project_and_a_bad_job_folder_is_named_at_start() {
    let home = tempfile::tempdir().unwrap();
    let folder = tempfile::tempdir().unwrap();
    let error = UiServer::start(UiOptions {
        job_sql: vec![folder.path().join("jobs")],
        ..UiOptions::isolated(home.path())
    })
    .unwrap_err();
    assert_eq!(error.to_string(), "--job-sql needs --project");

    let root = folder.path().join("dataform");
    project(&root);
    let broken = folder.path().join("broken");
    write(
        &broken,
        &[(
            "jobs.yaml",
            "jobs:\n  - job_id: nightly_totals\n    script: missing.sql\n",
        )],
    );
    let error = UiServer::start(UiOptions {
        project: Some(root),
        job_sql: vec![broken],
        ..UiOptions::isolated(home.path())
    })
    .unwrap_err()
    .to_string();
    assert!(
        error.starts_with("could not load project: could not load --job-sql:"),
        "{error}"
    );
    assert!(error.contains("nightly_totals"), "{error}");
}

#[test]
fn a_view_known_from_the_saved_catalog_stops_lineage_and_nothing_is_called() {
    if lookup_set_in_environment() {
        return;
    }
    let folder = tempfile::tempdir().unwrap();
    project(folder.path());
    let home = tempfile::tempdir().unwrap();
    save_catalog_with_a_view(home.path());
    let mock = Arc::new(kumosql_bq::MockTransport::new());
    let server = UiServer::start(UiOptions {
        project: Some(folder.path().to_path_buf()),
        connections: bigquery(&mock),
        ..UiOptions::isolated(home.path())
    })
    .unwrap();
    let running = Running { server, home };
    let graph = running.get("/api/graph");
    let view = node(&graph, V_CUSTOMERS);
    assert_eq!(
        (&view["kind"], &view["opaque_view"]),
        (&json!("source"), &json!(true)),
        "{view}"
    );
    assert!(node(&graph, ORDERS_DAILY).get("opaque_view").is_none());
    let loaded = kumosql_ui::live::loaded(running.server.app()).unwrap();
    let trace = loaded
        .pipeline
        .trace_column(&ColumnRef::new(CUSTOMERS, "name"));
    assert!(
        trace
            .unknown
            .iter()
            .any(|(c, reason)| c.table == V_CUSTOMERS && reason == "opaque_view"),
        "{:?}",
        trace.unknown
    );
    assert!(trace.sources.is_empty(), "a view's columns are not sources");
    // with the schema lookup off nothing reaches BigQuery: no table, view or query call
    assert_eq!(mock.request_count(), 0, "{:?}", mock.requests());
}

#[test]
fn view_definitions_are_read_only_behind_the_opt_in_and_only_with_the_free_call() {
    if lookup_set_in_environment() {
        return;
    }
    use kumosql_bq::transport::HttpMethod;
    let folder = tempfile::tempdir().unwrap();
    project(folder.path());
    let home = tempfile::tempdir().unwrap();
    turn_lookup_on(home.path());
    let mock = Arc::new(kumosql_bq::MockTransport::new());
    mock.on(
        HttpMethod::Get,
        "/projects/shop-legacy/datasets/raw/tables/v_customers",
        200,
        json!({"type": "VIEW", "tableReference": {"tableId": "v_customers"},
               "view": {"query": "SELECT customer_id, name FROM `shop-legacy.raw.customers`", "useLegacySql": false}}),
    );
    mock.on(
        HttpMethod::Get,
        "/projects/shop-legacy/datasets/sandbox/tables/orders_daily",
        403,
        json!({"error": {"code": 403, "message": "Access Denied", "status": "PERMISSION_DENIED"}}),
    );
    mock.on(
        HttpMethod::Get,
        "/projects/shop-legacy/datasets/raw/tables/customers",
        200,
        json!({"type": "TABLE", "tableReference": {"tableId": "customers"},
               "schema": {"fields": [{"name": "customer_id", "type": "INT64"}, {"name": "name", "type": "STRING"}]}}),
    );
    let server = UiServer::start(UiOptions {
        project: Some(folder.path().to_path_buf()),
        connections: bigquery(&mock),
        ..UiOptions::isolated(home.path())
    })
    .unwrap();
    let running = Running { server, home };
    let graph = running.get("/api/graph");
    // the view's definition is a model of kind view, and lineage continues through it
    let view = node(&graph, V_CUSTOMERS);
    assert_eq!(view["kind"], "view", "{view}");
    assert_eq!(view["provenance"]["fetched_from"], "tables.get");
    assert!(view["provenance"]["fetched_at"]
        .as_str()
        .is_some_and(|t| t.ends_with('Z')));
    assert!(view.get("opaque_view").is_none());
    assert!(has_edge(&graph, "shop-legacy.raw.customers", V_CUSTOMERS));
    let loaded = kumosql_ui::live::loaded(running.server.app()).unwrap();
    let trace = loaded
        .pipeline
        .trace_column(&ColumnRef::new(CUSTOMERS, "name"));
    let sources: Vec<String> = trace.sources.iter().map(|s| s.to_string()).collect();
    assert_eq!(sources, ["shop-legacy.raw.customers.name"]);
    // a table BigQuery would not describe is a gap, never a guess
    let gap = graph["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["asset"] == ORDERS_DAILY)
        .unwrap_or_else(|| panic!("{}", graph["gaps"]));
    assert_eq!(gap["kind"], "view_definition_unreadable", "{gap}");
    assert!(gap["message"]
        .as_str()
        .unwrap()
        .contains("not readable (permission)"));
    assert_ne!(loaded.cache_key(), loaded.key);
    // only free metadata calls (tables.get, and the dataset listing for a table it could not
    // describe): no query or job, so INFORMATION_SCHEMA.VIEWS (billed) was never asked
    let requests = mock.requests();
    assert!(!requests.is_empty());
    assert!(
        requests.iter().all(|r| r.method == HttpMethod::Get
            && r.path().contains("/tables")
            && !r.path().contains("/queries")
            && !r.path().contains("/jobs")),
        "{requests:?}"
    );
    assert_eq!(
        mock.requests_to("/datasets/raw/tables/v_customers").len(),
        1
    );
}

#[test]
fn with_the_lookup_on_and_no_bigquery_access_views_stay_opaque_and_say_so() {
    if lookup_set_in_environment() {
        return;
    }
    let folder = tempfile::tempdir().unwrap();
    project(folder.path());
    let home = tempfile::tempdir().unwrap();
    turn_lookup_on(home.path());
    save_catalog_with_a_view(home.path());
    let server = UiServer::start(UiOptions {
        project: Some(folder.path().to_path_buf()),
        ..UiOptions::isolated(home.path())
    })
    .unwrap();
    let running = Running { server, home };
    let loaded = kumosql_ui::live::loaded(running.server.app()).unwrap();
    let note = loaded
        .pipeline
        .diagnostics
        .iter()
        .find(|d| d.code == "view_fetch_skipped")
        .expect("a view_fetch_skipped note");
    assert_eq!(note.message, kumosql_ui::live::VIEW_FETCH_SKIPPED);
    let graph = running.get("/api/graph");
    assert_eq!(node(&graph, V_CUSTOMERS)["opaque_view"], true);
    // a note, not a gap: the graph is as complete as without the lookup
    assert!(!graph["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|g| g["kind"] == "view_fetch_skipped"));
}
