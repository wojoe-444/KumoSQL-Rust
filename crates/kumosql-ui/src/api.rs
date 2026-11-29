//! The JSON API under `/api/`, behind the request boundary of [`crate::http`].
//!
//! Every handler is synchronous (the server runs it on a blocking thread) and answers a
//! [`Reply`]: `200` with a JSON body, `400` for a request the server refuses with a message,
//! `404` for an unknown route and `502` when an outside service (BigQuery, GitHub) failed.

use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

use axum::http::Method;
use kumosql_refactor::scope_queries::{self, BigQueryExecutor, QueryExecutor};
use kumosql_refactor::{
    catalogs, data_sources, reduction_app, refactor, repositories, scopes, shared_models, tags,
};
use kumosql_rewrite::{apply_rule_instance, combine_steps, get_rule, FormatSqlRule, RewriteRule};
use serde_json::{json, Map, Value};

use crate::app::App;
use crate::http::{
    Reply, MAX_GITHUB_REQUEST_BYTES, MAX_JOBS_REQUEST_BYTES, MAX_REQUEST_BYTES, MAX_UI_STATE_BYTES,
};
use crate::live;
use crate::{equivalences, github, insights, settings};

/// One API request after the boundary checks: its route, query and JSON body.
#[derive(Debug, Clone)]
pub struct ApiRequest {
    pub method: Method,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub body: Value,
}

impl ApiRequest {
    fn arg(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn scope(&self) -> Option<&str> {
        self.arg("scope").filter(|s| !s.is_empty())
    }

    fn required(&self, name: &str) -> Result<&str, Failure> {
        match self.arg(name) {
            Some(v) if !v.is_empty() && v.len() <= 1024 => Ok(v),
            _ => Err(bad(format!("{name} is required"))),
        }
    }

    fn field(&self, name: &str) -> &Value {
        self.body.get(name).unwrap_or(&Value::Null)
    }
}

/// An error answer: a status and its JSON body.
#[derive(Debug, Clone)]
pub struct Failure {
    pub status: u16,
    pub body: Value,
}

type Answer = Result<Value, Failure>;

fn bad(message: impl AsRef<str>) -> Failure {
    Failure {
        status: 400,
        body: json!({"error": message.as_ref()}),
    }
}

fn status(code: u16, message: impl AsRef<str>) -> Failure {
    Failure {
        status: code,
        body: json!({"error": message.as_ref()}),
    }
}

fn not_found() -> Failure {
    status(404, "not found")
}

fn to_bad<E: std::fmt::Display>(error: E) -> Failure {
    bad(error.to_string())
}

/// Sections of `PUT /api/settings/<section>`.
pub const SETTINGS_SECTIONS: &[&str] = &[
    "ui",
    "format",
    "scopes",
    "scope_queries",
    "tag_rules",
    "catalogs",
    "data_sources",
    "refactor",
];

/// Every `POST` route.
pub const POST_ROUTES: &[&str] = &[
    "/api/transform",
    "/api/github/connect",
    "/api/github/file",
    "/api/github/load",
    "/api/project/git",
    "/api/project",
    "/api/project/clear",
    "/api/jobs",
    "/api/jobs/clear",
    "/api/changes/compare",
    "/api/scope-queries",
    "/api/repositories",
    "/api/repositories/refresh",
    "/api/repositories/activate",
    "/api/repositories/clear",
    "/api/storage",
    "/api/workflow-configs/refresh",
    "/api/workflow-configs/settings",
    "/api/tag-rules/preview",
    "/api/catalogs/preview",
    "/api/catalogs/active",
    "/api/data-sources/populate",
    "/api/equivalences",
    "/api/equivalences/remove",
    "/api/prove-tables",
    "/api/prove-queries",
    "/api/consolidate-tables",
    "/api/refactor/run",
    "/api/refactor/cancel",
    "/api/shared-models/patch",
    "/api/reduce/run",
];

/// Every `PUT` route outside `/api/settings/`.
pub const PUT_ROUTES: &[&str] = &[
    "/api/schema-fetch",
    "/api/lineage-limits",
    "/api/prover",
    "/api/catalog/settings",
    "/api/catalog/selection",
    "/api/tags",
];

/// The largest JSON body a write route accepts, or `None` for a route that does not exist.
pub fn body_limit(method: &Method, path: &str) -> Option<usize> {
    if *method == Method::PUT {
        if PUT_ROUTES.contains(&path) {
            return Some(MAX_UI_STATE_BYTES);
        }
        let section = path.strip_prefix("/api/settings/")?;
        return SETTINGS_SECTIONS
            .contains(&section)
            .then_some(if section == "ui" {
                MAX_UI_STATE_BYTES
            } else {
                MAX_REQUEST_BYTES
            });
    }
    if *method == Method::POST && POST_ROUTES.contains(&path) {
        return Some(if path == "/api/jobs" {
            MAX_JOBS_REQUEST_BYTES
        } else if path.starts_with("/api/github/") {
            MAX_GITHUB_REQUEST_BYTES
        } else {
            MAX_REQUEST_BYTES
        });
    }
    None
}

/// Answer one API request.
pub fn handle(app: &Arc<App>, request: &ApiRequest) -> Reply {
    let answer = if request.method == Method::GET {
        get(app, request)
    } else if request.method == Method::PUT {
        put(app, request)
    } else if request.method == Method::POST {
        if request.body.is_object() {
            post(app, request)
        } else {
            Err(bad("request must be a JSON object"))
        }
    } else {
        Err(status(501, "unsupported method"))
    };
    match answer {
        Ok(value) => Reply::ok(value),
        Err(failure) => Reply::json(failure.status, &failure.body),
    }
}

// ------------------------------------------------------------------------ GET

fn get(app: &Arc<App>, request: &ApiRequest) -> Answer {
    let ws = app.workspace();
    let path = request.path.as_str();
    Ok(match path {
        "/api/version" => {
            json!({"version": kumosql_core::VERSION, "commit": kumosql_core::VERSION_COMMIT})
        }
        "/api/diagnostics" => json!({"text": diagnostics(app), "redacted": true}),
        "/api/status" => live::server_status(app),
        "/api/refactor/status" => app.refactor.status(),
        "/api/refactor" => {
            let current = live::loaded(app);
            refactor::classes_view(
                &ws,
                current.as_ref().map(|l| &*l.pipeline),
                &app.cached_values(&ws),
            )
        }
        "/api/shared-models" => match live::loaded(app) {
            None => json!({"loaded": false, "groups": []}),
            Some(current) => {
                let mut out = shared_models::repeated_payload(&current.pipeline, &current.files);
                out["label"] = json!(current.label);
                out
            }
        },
        "/api/reduce" => {
            let current = live::loaded(app);
            reduction_app::reduction_payload(
                current.as_ref().map(|l| &*l.pipeline),
                current.as_ref().map_or("", |l| l.label.as_str()),
                current.as_ref().is_some_and(|l| !l.files.is_empty()),
            )
        }
        "/api/reduce/status" => app.reduction.status(),
        "/api/equivalences" => equivalences::listing(&app.data_dir()),
        "/api/prover" => settings::prover_status(app),
        "/api/lineage-limits" => settings::lineage_status(app.state()),
        "/api/schema-fetch" => settings::schema_fetch(app.state()),
        "/api/settings" => json!({
            "ui": ws.section("ui", json!({})),
            "format": settings::load_format(app.state()).to_json(),
            "scopes": scopes::list_scopes(&ws).iter().map(scopes::Scope::to_json).collect::<Vec<_>>(),
            "tag_rules": tags::list_rules(&ws).iter().map(tags::TagRule::to_json).collect::<Vec<_>>(),
            "catalogs": catalogs::list_catalogs(&ws, false).iter().map(catalogs::Catalog::to_json).collect::<Vec<_>>(),
            "data_sources": data_sources::list_sources(&ws).iter().map(data_sources::Source::to_json).collect::<Vec<_>>(),
        }),
        "/api/data-sources" => json!({
            "types": data_sources::TYPES.iter().map(|(k, l)| json!({"key": k, "label": l})).collect::<Vec<_>>(),
            "sources": data_sources::describe(&ws),
            "default_cache_hours": kumosql_bq::catalog::query_cache_hours(app.state()),
            "billing_project": ws.billing_project(),
            "tag_fields": data_sources::tag_fields(&ws),
        }),
        "/api/catalogs" => {
            let objects = live::objects(app, &ws);
            catalogs::snapshot(&ws, &objects, &app.cached_values(&ws))
        }
        "/api/tags" => {
            let objects = live::objects(app, &ws);
            let mut out = tags::snapshot(&ws, &objects, &app.cached_values(&ws));
            out["syncing"] = json!(false);
            out["sync_errors"] = json!([]);
            out
        }
        "/api/scope-queries" => json!({
            "settings": scope_queries::get_settings(&ws).to_json(),
            "billing_project": ws.billing_project(),
            "cache_hours": ws.query_cache_seconds() / 3600.0,
            "cached": app.scope_queries.cached_queries(&ws),
        }),
        "/api/storage" => settings::describe_storage(app),
        "/api/repositories" => repositories::listing(&ws),
        "/api/workflow-configs" => {
            let listing = repositories::listing(&ws);
            let summaries: Map<String, Value> = listing["repositories"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    let id = item["id"].as_str()?;
                    let url = item["url"].as_str()?;
                    Some((
                        id.to_string(),
                        settings::workflow_summary(app.state(), url, false),
                    ))
                })
                .collect();
            json!({"default_location": settings::default_location(app.state()), "repositories": summaries})
        }
        "/api/scope-fields" => scope_fields(app),
        "/api/sqlfluff/rules" => json!(kumosql_sql::formatting::format_rules()),
        "/api/rules" => json!(kumosql_rewrite::available_rules()
            .iter()
            .filter_map(|name| get_rule(name)
                .ok()
                .map(|rule| json!({"name": name, "summary": rule.summary()})))
            .collect::<Vec<_>>()),
        "/api/impact" => live::impact_payload(
            app,
            request.required("node")?,
            request.required("column")?,
            request.arg("change").unwrap_or("drop"),
            request.scope(),
        )
        .map_err(bad)?,
        "/api/overlaps" => {
            live::overlaps_payload(app, request.required("node")?, request.scope()).map_err(bad)?
        }
        "/api/graph" => live::graph_or_empty(app, request.scope()).map_err(bad)?,
        "/api/cost" => {
            let rate = match request.arg("rate").filter(|r| !r.is_empty()) {
                None => None,
                Some(text) => Some(
                    text.trim()
                        .parse::<f64>()
                        .ok()
                        .filter(|r| r.is_finite())
                        .ok_or_else(|| bad("price per TiB must be a number"))?,
                ),
            };
            insights::cost_payload(app, request.scope(), rate).map_err(bad)?
        }
        "/api/changes" => insights::changes_payload(app, request.scope()).map_err(bad)?,
        _ if path.starts_with("/api/catalog/") => return catalog_get(app, request),
        _ => return Err(not_found()),
    })
}

fn diagnostics(app: &App) -> String {
    let mut out = vec![
        format!(
            "KumoSQL diagnostics (names withheld), {}",
            chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ")
        ),
        String::new(),
        "== Versions ==".into(),
        format!(
            "KumoSQL: {}{}",
            kumosql_core::VERSION,
            kumosql_core::VERSION_COMMIT
                .map(|c| format!(" ({c})"))
                .unwrap_or_default()
        ),
        format!("OS: {} ({})", std::env::consts::OS, std::env::consts::ARCH),
        String::new(),
        "== Storage ==".into(),
        format!(
            "Local data folder: {}",
            if settings::saved_folder(app.state()).is_some() {
                "chosen"
            } else {
                "default location"
            }
        ),
        format!(
            "Data folder writable: {}",
            tempfile::NamedTempFile::new_in(app.data_dir()).is_ok()
        ),
        String::new(),
        "== Loaded ==".into(),
    ];
    match live::loaded(app) {
        Some(current) => out.push(format!(
            "A project with {} models and {} files{}; job history: {} rows",
            current.pipeline.models.len(),
            current.files.len(),
            if current.remote.is_some() {
                " (from git)"
            } else {
                ""
            },
            live::job_records(app).len()
        )),
        None => out.push("Nothing loaded".into()),
    }
    out.push(format!("Analysis: {}", live::analysis_status(app)["state"]));
    out.push(String::new());
    if app.redactor.enabled() {
        out.push(
            "== Recent log (names replaced by placeholders; request query values are never logged) =="
                .into(),
        );
        // every line again through the redactor: this report is meant to be shared
        out.extend(
            app.console
                .recent(300)
                .iter()
                .map(|line| app.redactor.scrub_always(line)),
        );
    } else {
        out.push("== Recent log ==".into());
        out.push("(left out: the server was started with --no-redact, so its log shows real names; start it without that option to include a redacted log)".into());
    }
    out.join("\n")
}

fn scope_fields(app: &App) -> Value {
    let ws = app.workspace();
    let current = live::loaded(app);
    let records: Vec<Map<String, Value>> = live::job_records(app)
        .iter()
        .map(scopes::job_record)
        .collect();
    let context = current.as_ref().map(|_| live::model_context(app, &ws));
    let default_context = scopes::RecordContext::default();
    let mut fields = scopes::discover_fields(
        current.as_ref().map(|l| &*l.pipeline),
        &records,
        None,
        context.as_ref().map_or(&default_context, |c| &c.record),
        5,
        200,
    );
    for source in data_sources::list_sources(&ws) {
        let rows = data_sources::records(&ws, &source);
        for column in data_sources::columns_of(&ws, &source) {
            let mut examples: Vec<String> = Vec::new();
            for row in rows.iter().take(200) {
                if let Some(value) = row
                    .get(&column)
                    .filter(|v| !kumosql_refactor::util::is_blank(Some(v)))
                {
                    let text = kumosql_refactor::util::py_str(value);
                    if !examples.contains(&text) && examples.len() < 5 {
                        examples.push(text);
                    }
                }
            }
            fields.push(scopes::FieldInfo {
                name: column,
                source: source.name.clone(),
                kind: "text".into(),
                examples,
            });
        }
    }
    let mut known: BTreeSet<String> = fields
        .iter()
        .map(|f| kumosql_refactor::util::fold(&f.name))
        .collect();
    let lookup = scopes::saved_lookup(&ws);
    for scope in scopes::list_scopes(&ws) {
        for name in scope.fields_used(&lookup).unwrap_or_default() {
            if known.insert(kumosql_refactor::util::fold(&name)) {
                fields.push(scopes::FieldInfo {
                    name,
                    source: "saved".into(),
                    kind: "text".into(),
                    examples: Vec::new(),
                });
            }
        }
    }
    json!({
        "fields": fields.iter().map(scopes::FieldInfo::to_json).collect::<Vec<_>>(),
        "operators": scopes::OPERATORS.iter().map(|(_, op, label)| json!({"op": op, "label": label})).collect::<Vec<_>>(),
        "domains": scopes::all_domains(&ws).iter().map(|(k, l)| json!({"key": k, "label": l})).collect::<Vec<_>>(),
        "loaded": current.map(|l| l.label),
    })
}

fn no_bigquery() -> Failure {
    status(
        502,
        "BigQuery is not available in this server (started offline); nothing was requested",
    )
}

fn catalog_get(app: &App, request: &ApiRequest) -> Answer {
    let state = app.state();
    match request.path.as_str() {
        "/api/catalog/selection" => {
            return Ok(json!({"projects": kumosql_bq::catalog::selected_projects(state)}))
        }
        "/api/catalog/settings" => return Ok(json!(kumosql_bq::catalog::bigquery_settings(state))),
        "/api/catalog/projects"
        | "/api/catalog/datasets"
        | "/api/catalog/tables"
        | "/api/catalog/table" => {}
        _ => return Err(not_found()),
    }
    let refresh = request.arg("refresh") == Some("1");
    let catalog = app.catalog().ok_or_else(no_bigquery)?;
    let result = match request.path.as_str() {
        "/api/catalog/projects" => {
            let this = catalog.clone();
            catalog.cached(
                "projects\u{1f}all",
                move || this.list_projects().map(|items| json!(items)),
                refresh,
            )
        }
        "/api/catalog/datasets" => catalog.cached_datasets(request.required("project")?, refresh),
        "/api/catalog/tables" => catalog.cached_tables(
            request.required("project")?,
            request.required("dataset")?,
            refresh,
        ),
        _ => {
            let (project, dataset, table) = (
                request.required("project")?,
                request.required("dataset")?,
                request.required("table")?,
            );
            match catalog.describe_table(project, dataset, table, refresh) {
                Err(error) if error.is_denial() => {
                    return Err(Failure {
                        status: 502,
                        body: json!({"error": error.to_string(), "removed": true}),
                    })
                }
                other => other,
            }
        }
    };
    result
        .map(|cached| json!(cached))
        .map_err(|e| status(502, e.to_string()))
}

// ------------------------------------------------------------------------ PUT

fn put(app: &Arc<App>, request: &ApiRequest) -> Answer {
    let ws = app.workspace();
    let body = &request.body;
    let state = app.state();
    match request.path.as_str() {
        "/api/schema-fetch" => return settings::save_schema_fetch(state, body).map_err(bad),
        "/api/lineage-limits" => return settings::save_lineage(state, body).map_err(bad),
        "/api/prover" => {
            settings::save_prover(state, body).map_err(bad)?;
            return Ok(settings::prover_status(app));
        }
        "/api/catalog/settings" => {
            let Some(map) = body.as_object() else {
                return Err(bad("settings must be an object"));
            };
            let catalog = app.catalog().ok_or_else(no_bigquery)?;
            let billing = match map.get("billingProject") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.as_str()),
                Some(_) => return Err(bad("billingProject must be text")),
            };
            let hours = match map.get("queryCacheHours") {
                None | Some(Value::Null) => None,
                Some(v) if !v.is_boolean() && v.is_number() => v.as_f64(),
                Some(_) => return Err(bad("queryCacheHours must be a number")),
            };
            return catalog
                .save_settings(billing, hours)
                .map(|saved| json!(saved))
                .map_err(warehouse_failure);
        }
        "/api/catalog/selection" => {
            let catalog = app.catalog().ok_or_else(no_bigquery)?;
            let Some(items) = body.get("projects").and_then(Value::as_array) else {
                return Err(bad("projects must be a list of project ids"));
            };
            let mut projects = Vec::new();
            for item in items {
                match item.as_str() {
                    Some(p) => projects.push(p.to_string()),
                    None => return Err(bad("projects must be a list of project ids")),
                }
            }
            return catalog
                .select_projects(&projects)
                .map(|saved| json!({"projects": saved}))
                .map_err(warehouse_failure);
        }
        "/api/tags" => {
            let Some(keys) = body.get("keys").and_then(Value::as_array) else {
                return Err(bad("send the objects to change as keys"));
            };
            let list = |name: &str| -> Result<Vec<Value>, Failure> {
                match body.get(name) {
                    None | Some(Value::Null) => Ok(Vec::new()),
                    Some(Value::Array(items)) => Ok(items.clone()),
                    Some(_) => Err(bad(format!("{name} must be a list of tags"))),
                }
            };
            let objects = live::objects(app, &ws);
            tags::change_manual(&ws, keys, &list("add")?, &list("remove")?, &objects)
                .map_err(bad)?;
            return Ok(tags::snapshot(&ws, &objects, &app.cached_values(&ws)));
        }
        _ => {}
    }
    let Some(section) = request.path.strip_prefix("/api/settings/") else {
        return Err(not_found());
    };
    match section {
        "ui" => {
            if !body.is_object() {
                return Err(bad("ui settings must be an object"));
            }
            ws.set_section("ui", body.clone())
                .map_err(|e| status(500, e))?;
            Ok(body.clone())
        }
        "format" => settings::save_format(state, body).map_err(bad),
        "scope_queries" => scope_queries::save_settings(&ws, body)
            .map(|s| s.to_json())
            .map_err(bad),
        "tag_rules" => tags::save_rules(&ws, body)
            .map(|rules| json!(rules.iter().map(tags::TagRule::to_json).collect::<Vec<_>>()))
            .map_err(bad),
        "catalogs" => catalogs::save_catalogs(&ws, body)
            .map(|items| {
                json!(items
                    .iter()
                    .map(catalogs::Catalog::to_json)
                    .collect::<Vec<_>>())
            })
            .map_err(bad),
        "data_sources" => data_sources::save_sources(&ws, body)
            .map(|items| {
                json!(items
                    .iter()
                    .map(data_sources::Source::to_json)
                    .collect::<Vec<_>>())
            })
            .map_err(bad),
        "refactor" => refactor::save_classes(&ws, body)
            .map(|c| c.to_json())
            .map_err(bad),
        "scopes" => {
            let Some(items) = body.as_array() else {
                return Err(bad("scopes must be a list"));
            };
            let domains = scopes::all_domains(&ws);
            let parsed = items
                .iter()
                .map(|item| scopes::parse_scope_with(item, &domains))
                .collect::<Result<Vec<_>, _>>()
                .map_err(to_bad)?;
            let saved = scopes::save_scopes(&ws, parsed).map_err(to_bad)?;
            Ok(json!(saved
                .iter()
                .map(scopes::Scope::to_json)
                .collect::<Vec<_>>()))
        }
        _ => Err(not_found()),
    }
}

fn warehouse_failure(error: kumosql_bq::BqError) -> Failure {
    let text = error.to_string();
    let validation = matches!(error, kumosql_bq::BqError::InvalidInput(_));
    status(if validation { 400 } else { 502 }, text)
}

// ------------------------------------------------------------------------ POST

fn text_field<'a>(request: &'a ApiRequest, name: &str) -> Option<&'a str> {
    request.field(name).as_str()
}

fn flag(request: &ApiRequest, name: &str) -> bool {
    request.field(name) == &Value::Bool(true)
}

fn github_transport(app: &App) -> Result<&dyn github::GitHubTransport, Failure> {
    app.connections
        .github
        .as_deref()
        .ok_or_else(|| bad("GitHub browsing is not available in this server (started offline); nothing was requested"))
}

fn executor<'a>(
    app: &'a App,
    ws: &kumosql_refactor::Workspace,
) -> Result<Option<BigQueryExecutor<'a>>, Failure> {
    match &app.connections.bigquery {
        None => Ok(None),
        Some(access) => {
            BigQueryExecutor::for_workspace(ws, access.transport.as_ref(), access.tokens.as_ref())
                .map(Some)
                .map_err(bad)
        }
    }
}

fn post(app: &Arc<App>, request: &ApiRequest) -> Answer {
    let ws = app.workspace();
    let path = request.path.as_str();
    match path {
        "/api/transform" => transform(
            app,
            request.field("sql"),
            request.field("rules"),
            request.field("format"),
        )
        .map_err(bad),
        "/api/github/connect" => {
            github::connect(github_transport(app)?, request.field("url")).map_err(bad)
        }
        "/api/github/file" => github::read_file(
            github_transport(app)?,
            request.field("url"),
            request.field("branch"),
            request.field("path"),
        )
        .map_err(bad),
        "/api/github/load" | "/api/project/git" => {
            let url =
                text_field(request, "url").ok_or_else(|| bad("enter a git repository URL"))?;
            let branch = text_field(request, "branch").filter(|b| !b.trim().is_empty());
            live::load_git(app, url, branch, flag(request, "refresh"))
                .map(|loaded| loaded.to_json())
                .map_err(bad)
        }
        "/api/project" => {
            let loaded =
                live::load_files(app, request.field("files"), text_field(request, "label"))
                    .map_err(bad)?;
            Ok(json!({"loaded": true, "label": loaded.label, "files": loaded.files.len()}))
        }
        "/api/project/clear" => {
            live::clear_project(app);
            Ok(json!({"loaded": false}))
        }
        "/api/jobs" => {
            live::load_job_history(app, request.field("text"), request.field("filename"))
                .map(|count| json!({"jobs": count}))
                .map_err(bad)
        }
        "/api/jobs/clear" => {
            live::clear_job_history(app);
            Ok(json!({"jobs": 0}))
        }
        "/api/changes/compare" => {
            let scope = text_field(request, "scope").filter(|s| !s.is_empty());
            insights::compare_branch(app, request.field("base"), flag(request, "refresh"), scope)
                .map_err(bad)
        }
        "/api/scope-queries" => scope_query(app, &ws, request),
        "/api/repositories" => repositories::replace(
            &ws,
            request.field("repositories"),
            text_field(request, "active"),
            settings::storage_configured(app.state()),
        )
        .map_err(bad),
        "/api/repositories/refresh" => {
            load_repository(app, text_field(request, "id").unwrap_or(""), true)
        }
        "/api/repositories/activate" => {
            let id = text_field(request, "id").unwrap_or("");
            repositories::activate(&ws, id).map_err(bad)?;
            load_repository(app, id, false)
        }
        "/api/repositories/clear" => {
            let removed = repositories::clear_all(&ws).map_err(bad)?;
            live::forget_project(app);
            app.console.say(&format!("cleared {removed} repositories"));
            let mut out = repositories::listing(&ws);
            out["removed"] = json!(removed);
            out["clones"] = json!(0);
            out["schedule_lookups"] = json!(0);
            Ok(out)
        }
        "/api/storage" => settings::save_storage(app, request.field("folder")).map_err(bad),
        "/api/workflow-configs/refresh" | "/api/workflow-configs/settings" => {
            let listing = repositories::listing(&ws);
            let id = request.field("id");
            let item = listing["repositories"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|i| &i["id"] == id)
                .cloned()
                .ok_or_else(|| bad("unknown repository"))?;
            let url = item["url"].as_str().unwrap_or("");
            if path.ends_with("/refresh") {
                Ok(settings::workflow_summary(app.state(), url, true))
            } else {
                settings::save_workflow(
                    app.state(),
                    Some(url),
                    request.field("projects"),
                    request.field("location"),
                    request.field("defaultLocation"),
                )
                .map_err(bad)
            }
        }
        "/api/tag-rules/preview" => {
            let objects = live::objects(app, &ws);
            tags::preview_rule(&ws, &request.body, &objects, &app.cached_values(&ws), 10)
                .map_err(bad)
        }
        "/api/catalogs/preview" => {
            let objects = live::objects(app, &ws);
            catalogs::preview(&ws, &request.body, &objects, &app.cached_values(&ws), 10)
                .map_err(bad)
        }
        "/api/catalogs/active" => catalogs::set_active(&ws, request.field("active"))
            .map(|active| json!({"active": active}))
            .map_err(bad),
        "/api/data-sources/populate" => {
            let id = text_field(request, "id").unwrap_or("");
            let source = data_sources::get_source(&ws, id)
                .ok_or_else(|| bad("no saved data source with that id"))?;
            let runner = executor(app, &ws)?;
            let table = data_sources::populate(
                &ws,
                &source,
                runner.as_ref().map(|r| r as &dyn QueryExecutor),
                flag(request, "refresh"),
            )
            .map_err(bad)?;
            let mut out = table.status(ws.now());
            out["id"] = json!(source.id);
            Ok(out)
        }
        "/api/equivalences" => equivalences::add(&app.data_dir(), &request.body)
            .map(|added| json!({"added": added.to_json()}))
            .map_err(bad),
        "/api/equivalences/remove" => {
            let dir = app.data_dir();
            let removed = if request.body.get("entry").is_some() {
                // exactly one saved entry, as GET listed it (a row's Remove button)
                equivalences::remove_entry(&dir, request.field("entry"))
            } else {
                // every entry of one status for a table, as `equivalence remove` does: equal when
                // the status is left out, every status when it is null
                equivalences::remove_status(
                    &dir,
                    request.field("right"),
                    request.field("left"),
                    request.body.get("status"),
                )
            }
            .map_err(bad)?;
            Ok(json!({"removed": removed}))
        }
        "/api/prove-queries" => {
            let (left, right) = (
                text_field(request, "left").unwrap_or(""),
                text_field(request, "right").unwrap_or(""),
            );
            let schema = live::loaded(app)
                .map(|l| kumosql_refactor::pipeline_equivalence::prover_schema(&l.pipeline));
            kumosql_refactor::pipeline_equivalence::prove_queries(left, right, schema.as_ref())
                .map_err(bad)
        }
        "/api/prove-tables" => {
            let current = live::loaded(app).ok_or_else(|| bad(live::NOT_LOADED))?;
            let (left, right) = (
                text_field(request, "left").ok_or_else(|| bad("name the first table"))?,
                text_field(request, "right").ok_or_else(|| bad("name the second table"))?,
            );
            kumosql_refactor::pipeline_equivalence::prove_models(
                &current.pipeline,
                left,
                right,
                &Default::default(),
            )
            .map(|result| result.to_json())
            .map_err(bad)
        }
        "/api/consolidate-tables" => {
            let current = live::loaded(app).ok_or_else(|| bad(live::NOT_LOADED))?;
            let tables: Vec<String> = request
                .field("tables")
                .as_array()
                .ok_or_else(|| bad("tables must be a list of table names"))?
                .iter()
                .map(|t| {
                    t.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| bad("tables must be a list of table names"))
                })
                .collect::<Result<_, _>>()?;
            let target =
                text_field(request, "target").ok_or_else(|| bad("name the target table"))?;
            let options = kumosql_refactor::consolidate::ConsolidateOptions {
                stable_selection: flag(request, "stable_selection"),
                ..Default::default()
            };
            kumosql_refactor::consolidate::consolidate_tables(
                &current.pipeline,
                &tables,
                target,
                &options,
            )
            .map(|result| result.to_json())
            .map_err(|e| Failure {
                status: 400,
                body: {
                    let mut b = e.to_json();
                    if b.get("error").is_none() {
                        b["error"] = json!(e.to_string());
                    }
                    b
                },
            })
        }
        "/api/refactor/run" => run_refactor(app, &ws, request),
        "/api/refactor/cancel" => Ok(app.refactor.cancel()),
        "/api/shared-models/patch" => {
            let Some(id) = text_field(request, "id") else {
                return Err(bad("choose a repeated WITH table"));
            };
            let name = match request.field("name") {
                Value::Null => None,
                Value::String(s) if s.is_empty() => None,
                Value::String(s) => Some(s.clone()),
                _ => return Err(bad("the model name must be text")),
            };
            let kind = match request.field("kind") {
                Value::Null => None,
                Value::String(s) if s.is_empty() => None,
                Value::String(s) => Some(s.clone()),
                _ => return Err(bad("kind must be text")),
            };
            let current = live::loaded(app).ok_or_else(|| bad(live::NOT_LOADED))?;
            if current.files.is_empty() {
                return Err(bad(
                    "the loaded project's files are not available; load it again",
                ));
            }
            if !settings::prover_enabled(app.state()) {
                return Err(bad("the solver is turned off in Settings"));
            }
            let options = shared_models::ExtractOptions {
                name,
                kind,
                pipeline: Some(&current.pipeline),
                ..Default::default()
            };
            shared_models::extract_shared_model(&current.files, id, &options)
                .map(|patch| patch.to_json())
                .map_err(to_bad)
        }
        "/api/reduce/run" => {
            let current = live::loaded(app).ok_or_else(|| bad(live::NOT_LOADED))?;
            if current.files.is_empty() {
                return Err(bad(
                    "the loaded project's files are not available; load it again",
                ));
            }
            let known: BTreeSet<String> = current.pipeline.models.keys().cloned().collect();
            let run = reduction_app::parse_request(&request.body, &known).map_err(to_bad)?;
            if !settings::prover_enabled(app.state()) {
                return Err(bad("the solver is turned off in Settings"));
            }
            app.reduction
                .start((*current.files).clone(), run)
                .map_err(to_bad)
        }
        _ => Err(not_found()),
    }
}

fn load_repository(app: &Arc<App>, id: &str, refresh: bool) -> Answer {
    let ws = app.workspace();
    let mut loaded_key = None;
    let outcome = repositories::load(&ws, id, refresh, |url, branch, refresh| {
        let result = live::load_git(app, url, branch, refresh)?;
        loaded_key = Some(result.content_key.clone());
        Ok(repositories::LoadOutcome {
            label: result.label,
            files: result.files,
            content_key: Some(result.content_key),
            actual_branch: result.actual_branch,
            note: result.note,
        })
    })
    .map_err(bad)?;
    let listing = repositories::listing(&ws);
    let last_loaded = listing["repositories"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|i| i["id"] == id)
        .map(|i| i["last_loaded"].clone())
        .unwrap_or(Value::Null);
    let mut out = json!({
        "loaded": true, "label": outcome.label, "files": outcome.files,
        "content_key": outcome.content_key.or(loaded_key), "actual_branch": outcome.actual_branch,
        "id": id, "last_loaded": last_loaded,
    });
    if let Some(note) = outcome.note {
        out["note"] = json!(note);
    }
    Ok(out)
}

/// Reload the active connected repository: show the saved copy of its last commit at once, then
/// fetch the latest commit (falling back to the cached clone). Never fails the server.
pub fn autoload(app: &Arc<App>) {
    let ws = app.workspace();
    let listing = repositories::listing(&ws);
    let Some(active) = listing["active"].as_str().map(str::to_string) else {
        return;
    };
    let item = listing["repositories"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|i| i["id"] == active.as_str())
        .cloned()
        .unwrap_or(Value::Null);
    let remote = live::Remote {
        url: item["url"].as_str().unwrap_or("").to_string(),
        branch: item["branch"].as_str().map(str::to_string),
        actual: item["actual_branch"].as_str().map(str::to_string),
    };
    if live::restore_snapshot(
        app,
        item["content_key"].as_str().unwrap_or(""),
        item["label"].as_str().unwrap_or(""),
        Some(remote),
    ) {
        app.console
            .say("start-up repository reload > showing the saved copy while the latest commit is checked");
    }
    if let Err(refresh_error) = load_repository(app, &active, true) {
        app.console.warn(
            "start-up repository reload: could not fetch the latest commit; trying the saved copy",
        );
        match load_repository(app, &active, false) {
            Ok(_) => {
                let reason = refresh_error.body["error"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                let _ = repositories::record_stale(&ws, &active, &reason);
            }
            Err(error) => app.console.warn(&format!(
                "start-up repository reload: repository not loaded: {}",
                // the git message can name the repository: placeholders unless --no-redact
                app.redactor
                    .scrub(error.body["error"].as_str().unwrap_or(""))
            )),
        }
    }
}

fn scope_query(app: &App, ws: &kumosql_refactor::Workspace, request: &ApiRequest) -> Answer {
    let Some(sql) = text_field(request, "query").filter(|s| !s.trim().is_empty()) else {
        return Err(bad("write the SQL query first"));
    };
    let column = match request.field("column") {
        Value::Null => None,
        Value::String(s) if s.is_empty() => None,
        Value::String(s) => Some(s.as_str()),
        _ => return Err(bad("column must be text")),
    };
    match request
        .body
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("status")
    {
        "status" => {
            let saved = app.scope_queries.peek(ws, sql, column).map_err(bad)?;
            Ok(json!({"result": saved.map(|r| r.to_json(20))}))
        }
        "check" => {
            scope_queries::validate_query(sql).map_err(bad)?;
            let access = app.connections.bigquery.as_ref().ok_or_else(no_bigquery)?;
            let project = ws.billing_project();
            if project.is_empty() {
                return Err(bad("choose a billing project in Settings → BigQuery projects before checking queries"));
            }
            let location = kumosql_bq::settings::execution_location(ws.state());
            let plan = kumosql_bq::dry_run(
                sql,
                &project,
                (!location.is_empty()).then_some(location.as_str()),
                access.transport.as_ref(),
                access.tokens.as_ref(),
            )
            .map_err(|e| status(502, e.to_string()))?;
            let cap = scope_queries::get_settings(ws).max_bytes_billed;
            let mut plan = json!(plan);
            plan["max_bytes_billed"] = json!(cap);
            Ok(json!({"plan": plan}))
        }
        mode @ ("run" | "refresh") => {
            let runner = executor(app, ws)?;
            let result = app
                .scope_queries
                .result_for(
                    ws,
                    sql,
                    column,
                    mode == "refresh",
                    runner.as_ref().map(|r| r as &dyn QueryExecutor),
                )
                .map_err(bad)?;
            Ok(json!({"result": result.to_json(20)}))
        }
        _ => Err(bad("mode must be status, check, run or refresh")),
    }
}

fn run_refactor(app: &Arc<App>, ws: &kumosql_refactor::Workspace, request: &ApiRequest) -> Answer {
    let current = live::loaded(app).ok_or_else(|| bad(live::NOT_LOADED))?;
    if !settings::prover_enabled(app.state()) {
        return Err(bad("the solver is turned off in Settings"));
    }
    let lookup = scopes::saved_lookup(ws);
    let classes = match request.field("classes") {
        Value::Null => refactor::load_classes(ws),
        data if data.as_object().is_some_and(|m| m.is_empty()) => refactor::load_classes(ws),
        data => refactor::parse_classes(data, &lookup).map_err(bad)?,
    };
    let positive = |name: &str, default: f64| -> Result<f64, Failure> {
        match request.field(name) {
            Value::Null => Ok(default),
            v => v
                .as_f64()
                .filter(|n| *n > 0.0 && n.is_finite() && !v.is_boolean())
                .ok_or_else(|| bad(format!("{name} must be a positive number"))),
        }
    };
    let max_states = positive("max_states", 200.0)? as usize;
    let max_seconds = positive("max_seconds", 600.0)?;
    let roles = refactor::classify(&current.pipeline, &classes, &lookup, &app.cached_values(ws));
    {
        let mut state = app.refactor.state.lock().unwrap_or_else(|e| e.into_inner());
        if state["state"] == "running" {
            return Err(bad("a search is already running"));
        }
        *state = json!({"state": "running", "line": "", "partial": null, "tried": 0});
    }
    *app.refactor
        .started
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    app.refactor.cancel.store(false, Ordering::SeqCst);
    let worker = Arc::clone(app);
    let pipeline = Arc::clone(&current.pipeline);
    std::thread::Builder::new()
        .name("kumosql-refactor-search".into())
        .spawn(move || {
            let cancel = Arc::clone(&worker.refactor.cancel);
            let progress_app = Arc::clone(&worker);
            let options = refactor::SearchOptions {
                schema: Some(kumosql_refactor::pipeline_equivalence::prover_schema(
                    &pipeline,
                )),
                max_states,
                max_seconds,
                cancelled: Some(Arc::new(move || cancel.load(Ordering::SeqCst))),
                progress: Some(Arc::new(move |line: &str| {
                    progress_app.refactor.update(|s| s["line"] = json!(line))
                })),
            };
            let outcome = crate::console::catch(|| refactor::search(&pipeline, &roles, &options));
            if let Err(failure) = &outcome {
                worker
                    .console
                    .report_failure("the refactor search stopped unexpectedly", failure);
            }
            worker.refactor.update(|s| match outcome {
                Ok(result) => {
                    s["state"] = json!(if result.stopped == "cancel" {
                        "cancelled"
                    } else {
                        "done"
                    });
                    s["tried"] = json!(result.tried);
                    s["result"] = result.to_json(&pipeline);
                }
                Err(_) => {
                    s["state"] = json!("error");
                    s["error"] = json!("the search stopped unexpectedly");
                }
            });
        })
        .map_err(|e| status(500, e.to_string()))?;
    Ok(app.refactor.status())
}

// ------------------------------------------------------------------------ transform

fn complexity(sql: &str) -> Value {
    kumosql_sql::formatting::complexity(sql)
        .map(|c| c.to_json())
        .unwrap_or(Value::Null)
}

/// `POST /api/transform`: apply the selected rules in order and report every step's verification.
pub fn transform(app: &App, sql: &Value, names: &Value, format: &Value) -> Result<Value, String> {
    let Some(sql) = sql.as_str() else {
        return Err("sql must be a string".into());
    };
    let names: Vec<String> = match names.as_array() {
        Some(items) if !items.is_empty() && items.iter().all(Value::is_string) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => return Err("select at least one transformation".into()),
    };
    let known = kumosql_rewrite::available_rules();
    let unique: BTreeSet<&String> = names.iter().collect();
    if names.len() > known.len()
        || unique.len() != names.len()
        || names.iter().any(|n| !known.contains(n))
    {
        return Err("unknown or duplicate transformation".into());
    }
    if sql.trim().is_empty() {
        return Err("paste SQL or SQLX to transform".into());
    }
    let prefs = if format.is_null() {
        settings::load_format(app.state())
    } else {
        kumosql_sql::formatting::parse_preferences(format).map_err(|e| e.to_string())?
    };
    let formatter = FormatSqlRule::new(prefs);
    let mut steps = Vec::new();
    let mut current = sql.to_string();
    for name in &names {
        let step = if name == formatter.name() {
            apply_rule_instance(&formatter, &current)
        } else {
            let rule = get_rule(name).map_err(|e| e.to_string())?;
            apply_rule_instance(rule.as_ref(), &current)
        };
        current = step.sql.clone();
        steps.push(step);
    }
    let result = combine_steps(sql, steps);
    let rule_success = result.steps.iter().all(|s| s.rule_success);
    let candidate = if rule_success {
        result.sql.clone()
    } else {
        String::new()
    };
    Ok(json!({
        "complexity": {
            "before": complexity(sql),
            "after": if candidate.is_empty() { Value::Null } else { complexity(&candidate) },
        },
        "sql": candidate,
        "success": result.success(),
        "rule_success": rule_success,
        "verification": result.verification.to_json(),
        "steps": result.steps.iter().map(|step| json!({
            "rule": step.rule,
            "changes": step.changes,
            "success": step.success(),
            "rule_success": step.rule_success,
            "verification": step.verification.to_json(),
            "diagnostics": step.diagnostics.iter().map(|d| json!({
                "code": d.code, "message": d.message, "statement_index": d.statement_index,
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    }))
}
