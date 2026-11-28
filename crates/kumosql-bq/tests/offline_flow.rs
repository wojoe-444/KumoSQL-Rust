//! End-to-end flows through the public API only, against a `MockTransport` (no network).

use std::sync::Arc;

use kumosql_bq::access_cache::{check_access_and_cost, AccessCache, BigQueryDryRunner, CostCheck};
use kumosql_bq::auth::{Authenticator, ExecutionContext, TokenProvider};
use kumosql_bq::catalog::{require_billing_project, Catalog, CatalogOptions};
use kumosql_bq::dryrun::{run_bounded_query, BoundedQueryOptions};
use kumosql_bq::env::MapEnv;
use kumosql_bq::schema_fetch::{summary, SchemaFetcher};
use kumosql_bq::settings::StateStore;
use kumosql_bq::transport::{HttpMethod, MockTransport};
use serde_json::json;

fn user_credentials() -> String {
    json!({
        "type": "authorized_user",
        "client_id": "cid",
        "client_secret": "csecret",
        "refresh_token": "1//refresh",
        "account": "analyst@example.com",
    })
    .to_string()
}

struct World {
    _dir: tempfile::TempDir,
    mock: Arc<MockTransport>,
    env: Arc<MapEnv>,
    state: StateStore,
    auth: Arc<Authenticator>,
    catalog: Catalog,
}

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let mock = Arc::new(MockTransport::new());
    let env = Arc::new(
        MapEnv::new()
            .with("CLOUDSDK_CONFIG", dir.path().to_string_lossy())
            .with("GOOGLE_APPLICATION_CREDENTIALS_JSON", user_credentials()),
    );
    let state = StateStore::at(dir.path().join("state.json"));
    let auth = Arc::new(
        Authenticator::new(mock.clone())
            .with_env(env.clone())
            .without_gcloud(),
    );
    let catalog = Catalog::new(
        mock.clone(),
        auth.clone(),
        state.clone(),
        CatalogOptions::memory_only().with_cache_path(dir.path().join("catalog-cache.json")),
    );
    mock.on(
        HttpMethod::Post,
        "/token",
        200,
        json!({"access_token": "ya29.test", "expires_in": 3600}),
    );
    World {
        _dir: dir,
        mock,
        env,
        state,
        auth,
        catalog,
    }
}

#[test]
fn one_token_serves_the_catalog_the_lookup_the_cost_check_and_a_bounded_query() {
    let w = world();
    let table = |fields: serde_json::Value| json!({"tableReference": {"tableId": "orders"}, "type": "TABLE", "schema": {"fields": fields}});
    w.mock.on(
        HttpMethod::Get,
        "/datasets/sales/tables/orders",
        200,
        table(json!([{"name": "id", "type": "INTEGER"}, {"name": "amount", "type": "NUMERIC"}])),
    );
    w.mock.on(
        HttpMethod::Post,
        "/projects/bill/jobs",
        200,
        json!({"statistics": {"totalBytesProcessed": "2048", "query": {
            "statementType": "SELECT",
            "schema": {"fields": [{"name": "id", "type": "INTEGER"}]},
        }}}),
    );
    w.mock.on(
        HttpMethod::Post,
        "/projects/bill/queries",
        200,
        json!({"jobReference": {"jobId": "j1"}, "jobComplete": true,
               "schema": {"fields": [{"name": "id", "type": "INTEGER"}]},
               "rows": [{"f": [{"v": "7"}]}]}),
    );

    // Choose a billing project (checked with a free dry run).
    w.catalog.save_settings(Some("bill"), None).unwrap();
    assert_eq!(require_billing_project(&w.state).unwrap(), "bill");

    // Schema lookup for a table the project does not define, opted in through the environment.
    w.env.set("KUMOSQL_SCHEMA_FETCH", "1");
    let fetcher = SchemaFetcher::new(w.catalog.clone(), w.env.clone());
    let (schemas, stats) = fetcher.resolve(["shop.sales.orders"], "", None);
    assert_eq!(schemas["shop.sales.orders"]["amount"], "NUMERIC");
    assert!(summary(&stats).contains("fetched 1 of 1 tables, 0 failed"));

    // Cost and access, keyed by the account's non-secret namespace.
    let context = ExecutionContext::new(w.env.clone(), w.state.clone());
    let namespace = context.execution_context("");
    let cache = AccessCache::new(3600.0).with_identity(move || namespace.clone());
    let runner = BigQueryDryRunner {
        transport: &*w.mock,
        token: &*w.auth,
        location: None,
    };
    let sources = vec!["shop.sales.orders".to_string()];
    let sql = "SELECT * FROM `shop.sales.orders`";
    let check = CostCheck {
        sql,
        project: Some("bill"),
        sources: &sources,
        byte_cap: 1 << 30,
        refresh: false,
    };
    let assessment = check_access_and_cost(&cache, &check, &runner);
    assert!(assessment.findings.is_empty(), "{assessment:?}");
    assert_eq!(
        cache.readable("shop.sales.orders").unwrap().bytes,
        Some(2048)
    );

    // A bounded query: dry run, then the capped and labelled job.
    let options = BoundedQueryOptions {
        byte_cap: 1 << 20,
        label: "integration".into(),
        ..Default::default()
    };
    let run = run_bounded_query(
        "SELECT id FROM `shop.sales.orders`",
        "bill",
        None,
        &*w.mock,
        &*w.auth,
        &options,
    )
    .unwrap();
    assert_eq!(run.rows, vec![vec![Some("7".to_string())]]);

    // One refresh-token exchange served every request, and every request carried the token.
    assert_eq!(w.mock.requests_to("/token").len(), 1);
    assert_eq!(w.auth.refreshes(), 1);
    for request in w
        .mock
        .requests()
        .iter()
        .filter(|r| !r.path().ends_with("/token"))
    {
        assert_eq!(
            request.header("Authorization"),
            Some("Bearer ya29.test"),
            "{}",
            request.url
        );
    }
    let query = &w.mock.requests_to("/projects/bill/queries")[0];
    assert_eq!(
        query.body.as_ref().unwrap()["labels"]["kumosql"],
        "integration"
    );
    assert_eq!(
        query.body.as_ref().unwrap()["maximumBytesBilled"],
        "1048576"
    );
}

#[test]
fn nothing_reaches_the_network_unless_asked() {
    let w = world();
    let fetcher = SchemaFetcher::new(w.catalog.clone(), w.env.clone());
    let (schemas, stats) = fetcher.resolve(["shop.sales.orders", "sales.items"], "shop", None);
    assert!(schemas.is_empty());
    assert_eq!(stats.skipped_by_reason.get("fetch_off"), Some(&2));

    let cache = AccessCache::new(3600.0).with_identity(|| "acct".to_string());
    let runner = BigQueryDryRunner {
        transport: &*w.mock,
        token: &*w.auth,
        location: None,
    };
    let check = CostCheck {
        sql: "SELECT 1",
        project: None,
        sources: &[],
        byte_cap: 1,
        refresh: false,
    };
    let assessment = check_access_and_cost(&cache, &check, &runner);
    assert_eq!(assessment.gaps.len(), 1);

    assert_eq!(
        w.mock.request_count(),
        0,
        "no request, not even for a token"
    );
}

#[test]
fn settings_and_caches_live_where_they_were_told_to() {
    let w = world();
    w.mock.on(
        HttpMethod::Post,
        "/projects/bill/jobs",
        200,
        json!({"statistics": {}}),
    );
    w.catalog.save_settings(Some("bill"), Some(1.0)).unwrap();
    let stored: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(w.state.path().unwrap()).unwrap()).unwrap();
    assert_eq!(
        stored["bigquery"],
        json!({"billingProject": "bill", "queryCacheHours": 1.0})
    );
    assert_eq!(w.catalog.ttl_seconds(), 3600.0);
    assert!(w
        .catalog
        .cache_path()
        .unwrap()
        .starts_with(w.state.path().unwrap().parent().unwrap()));
}
