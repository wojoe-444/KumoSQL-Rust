//! Settings the UI saves beside the ones `kumosql-refactor` owns: the solver, column-tracing time
//! limits, the opt-in schema lookup, SQL formatting, the local data folder and Dataform schedule
//! lookups. Each lives in its own section of `state.json`; a write changes one section only.

use std::path::{Path, PathBuf};

use kumosql_bq::StateStore;
use kumosql_pipeline::LineageLimits;
use kumosql_sql::formatting::{parse_preferences, FormatPreferences};
use serde_json::{json, Map, Value};

use crate::app::{App, STORAGE_SECTION};

// ------------------------------------------------------------------------ solver

pub const PROVER_SECTION: &str = "prover";
pub const DEFAULT_TIMEOUT_MS: i64 = 5000;
pub const MIN_TIMEOUT_MS: i64 = 500;
pub const MAX_TIMEOUT_MS: i64 = 60_000;
pub const DEFAULT_BOUNDED_ROWS: i64 = 3;
pub const MAX_BOUNDED_ROWS: i64 = 6;

fn whole(value: Option<&Value>) -> Option<i64> {
    value.filter(|v| !v.is_boolean()).and_then(Value::as_i64)
}

/// `{"enabled", "timeout_ms", "bounded_rows"}` with defaults filled in.
pub fn prover_settings(state: &StateStore) -> Value {
    let saved = state.section_object(PROVER_SECTION);
    let enabled = saved
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let timeout = whole(saved.get("timeout_ms")).unwrap_or(DEFAULT_TIMEOUT_MS);
    let rows = whole(saved.get("bounded_rows")).unwrap_or(DEFAULT_BOUNDED_ROWS);
    json!({
        "enabled": enabled,
        "timeout_ms": timeout.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS),
        "bounded_rows": rows.clamp(0, MAX_BOUNDED_ROWS),
    })
}

/// Whether the solver may run (Settings can turn it off).
pub fn prover_enabled(state: &StateStore) -> bool {
    prover_settings(state)["enabled"] == true
}

/// Update the solver settings; values of the wrong type or range are refused.
pub fn save_prover(state: &StateStore, payload: &Value) -> Result<Value, String> {
    let Some(map) = payload.as_object() else {
        return Err("settings must be an object".into());
    };
    let mut current = prover_settings(state);
    if let Some(enabled) = map.get("enabled").filter(|v| !v.is_null()) {
        let Some(enabled) = enabled.as_bool() else {
            return Err("enabled must be true or false".into());
        };
        current["enabled"] = json!(enabled);
    }
    if let Some(timeout) = map.get("timeout_ms").filter(|v| !v.is_null()) {
        match whole(Some(timeout)).filter(|t| (MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(t)) {
            Some(t) => current["timeout_ms"] = json!(t),
            None => {
                return Err(format!(
                    "timeout_ms must be a whole number from {MIN_TIMEOUT_MS} to {MAX_TIMEOUT_MS}"
                ))
            }
        }
    }
    if let Some(rows) = map.get("bounded_rows").filter(|v| !v.is_null()) {
        match whole(Some(rows)).filter(|r| (0..=MAX_BOUNDED_ROWS).contains(r)) {
            Some(r) => current["bounded_rows"] = json!(r),
            None => {
                return Err(format!(
                    "bounded_rows must be a whole number from 0 to {MAX_BOUNDED_ROWS}"
                ))
            }
        }
    }
    state
        .set_section(PROVER_SECTION, current.clone())
        .map_err(|e| e.to_string())?;
    Ok(current)
}

/// `GET /api/prover`: the settings and the facts the solver can use right now.
pub fn prover_status(app: &App) -> Value {
    let mut out = prover_settings(app.state());
    let schema = match (prover_enabled(app.state()), crate::live::loaded(app)) {
        (true, Some(current)) => {
            kumosql_refactor::pipeline_equivalence::prover_schema(&current.pipeline)
        }
        _ => kumosql_prover::ProverSchema::new(),
    };
    let constrained = schema
        .tables
        .values()
        .filter(|t| !t.not_null.is_empty() || !t.unique_keys.is_empty())
        .count();
    out["available"] = json!(true);
    out["tables"] = json!(schema.tables.len());
    out["constrained"] = json!(constrained);
    out["sources"] = json!(if schema.tables.is_empty() {
        Vec::<&str>::new()
    } else {
        vec!["project"]
    });
    out
}

// ------------------------------------------------------------------------ lineage limits

pub const LINEAGE_SECTION: &str = "lineage_limits";
const LIMIT_NAMES: [(&str, &str, f64); 2] = [
    (
        "model_seconds",
        LineageLimits::MODEL_ENV,
        LineageLimits::DEFAULT_MODEL_SECONDS,
    ),
    (
        "total_seconds",
        LineageLimits::TOTAL_ENV,
        LineageLimits::DEFAULT_TOTAL_SECONDS,
    ),
];

fn valid_limit(value: &Value) -> Option<f64> {
    if value.is_boolean() {
        return None;
    }
    value
        .as_f64()
        .filter(|v| v.is_finite() && (0.0..=LineageLimits::MAX_SECONDS).contains(v))
}

fn env_limit(name: &str) -> Option<f64> {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(0.0, LineageLimits::MAX_SECONDS))
}

/// The limits as saved in Settings, defaults filled in (`0` is no limit).
pub fn lineage_settings(state: &StateStore) -> Value {
    let saved = state.section_object(LINEAGE_SECTION);
    let mut out = Map::new();
    for (name, _, default) in LIMIT_NAMES {
        let value = saved.get(name).and_then(valid_limit).unwrap_or(default);
        out.insert(name.into(), json!(value));
    }
    Value::Object(out)
}

/// The limits in force (the environment, then Settings) and which ones the environment fixes.
pub fn lineage_status(state: &StateStore) -> Value {
    let saved = lineage_settings(state);
    let mut out = Map::new();
    let mut locked = Vec::new();
    for (name, env, _) in LIMIT_NAMES {
        let value = match env_limit(env) {
            Some(v) => {
                locked.push(name);
                v
            }
            None => saved[name].as_f64().unwrap_or(0.0),
        };
        out.insert(name.into(), json!(value));
    }
    out.insert("locked".into(), json!(locked));
    Value::Object(out)
}

/// Save `{model_seconds?, total_seconds?}`; returns the saved settings.
pub fn save_lineage(state: &StateStore, payload: &Value) -> Result<Value, String> {
    let Some(map) = payload.as_object() else {
        return Err("settings must be an object".into());
    };
    let mut current = lineage_settings(state);
    for (name, _, _) in LIMIT_NAMES {
        if let Some(value) = map.get(name).filter(|v| !v.is_null()) {
            match valid_limit(value) {
                Some(v) => current[name] = json!(v),
                None => {
                    return Err(format!(
                        "{name} must be a number of seconds from 0 (no limit) to {}",
                        LineageLimits::MAX_SECONDS as u64
                    ))
                }
            }
        }
    }
    state
        .set_section(LINEAGE_SECTION, current.clone())
        .map_err(|e| e.to_string())?;
    Ok(current)
}

/// The limits column tracing runs under.
pub fn lineage_limits(app: &App) -> LineageLimits {
    let status = lineage_status(app.state());
    LineageLimits {
        per_model_secs: status["model_seconds"]
            .as_f64()
            .unwrap_or(LineageLimits::DEFAULT_MODEL_SECONDS),
        total_secs: status["total_seconds"]
            .as_f64()
            .unwrap_or(LineageLimits::DEFAULT_TOTAL_SECONDS),
    }
}

// ------------------------------------------------------------------------ schema lookup

/// `GET /api/schema-fetch`.
pub fn schema_fetch(state: &StateStore) -> Value {
    json!(kumosql_bq::schema_fetch::settings(
        &kumosql_bq::ProcessEnv,
        state
    ))
}

/// `PUT /api/schema-fetch` `{"enabled": bool}`.
pub fn save_schema_fetch(state: &StateStore, payload: &Value) -> Result<Value, String> {
    let Some(map) = payload.as_object() else {
        return Err("settings must be an object".into());
    };
    let enabled = match map.get("enabled") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return Err("enabled must be true or false".into()),
    };
    kumosql_bq::schema_fetch::save_settings(&kumosql_bq::ProcessEnv, state, enabled)
        .map(|s| json!(s))
        .map_err(|e| e.to_string())
}

// ------------------------------------------------------------------------ formatting

pub const FORMAT_SECTION: &str = "format";

/// The saved formatting preferences, the defaults when none or invalid.
pub fn load_format(state: &StateStore) -> FormatPreferences {
    parse_preferences(&state.get_section(FORMAT_SECTION)).unwrap_or_default()
}

pub fn save_format(state: &StateStore, payload: &Value) -> Result<Value, String> {
    let prefs = parse_preferences(payload).map_err(|e| e.to_string())?;
    state
        .set_section(FORMAT_SECTION, prefs.to_json())
        .map_err(|e| e.to_string())?;
    Ok(prefs.to_json())
}

// ------------------------------------------------------------------------ storage

/// Settings, caches and clones that move with the data folder.
const MOVABLE: &[&str] = &[
    "analysis-cache",
    "parse-cache",
    "graph-cache",
    "job-history",
    "data-sources",
    "catalog-cache.json",
    "scope-query-cache.json",
];

/// The folder chosen in Settings → Storage, if any.
pub fn saved_folder(state: &StateStore) -> Option<PathBuf> {
    state
        .section_object(STORAGE_SECTION)
        .get("folder")
        .and_then(Value::as_str)
        .map(PathBuf::from)
}

/// Whether a data folder was chosen (or an environment override pins the clone folder).
pub fn storage_configured(state: &StateStore) -> bool {
    std::env::var("KUMOSQL_GIT_CACHE").is_ok_and(|v| !v.trim().is_empty())
        || saved_folder(state).is_some()
}

fn suggested() -> String {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(|home| PathBuf::from(home).join("KumoSQL").display().to_string())
        .unwrap_or_else(|| "KumoSQL".into())
}

/// `GET /api/storage`.
pub fn describe_storage(app: &App) -> Value {
    let state = app.state();
    json!({
        "folder": saved_folder(state).map(|p| p.display().to_string()),
        "suggested": suggested(),
        "configured": storage_configured(state),
        "pointer": app.home().join("state.json").display().to_string(),
        "files": app.data_dir().display().to_string(),
        "override": std::env::var("KUMOSQL_GIT_CACHE").ok().filter(|v| !v.trim().is_empty()),
    })
}

fn expand(text: &str) -> PathBuf {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix('~') {
        if rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\') {
            if let Some(home) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            {
                return PathBuf::from(home).join(rest.trim_start_matches(['/', '\\']));
            }
        }
    }
    PathBuf::from(text)
}

/// Expand, create if needed and check that a folder is writable; returns its absolute path.
pub fn validate_folder(value: &Value) -> Result<PathBuf, String> {
    let Some(text) = value
        .as_str()
        .filter(|t| !t.trim().is_empty() && t.len() <= 1024 && !t.contains('\0'))
    else {
        return Err("Enter a folder path".into());
    };
    let folder = expand(text);
    if !folder.is_absolute() {
        return Err(
            "Enter a full path, such as C:\\Users\\you\\KumoSQL or /home/you/KumoSQL".into(),
        );
    }
    std::fs::create_dir_all(&folder)
        .map_err(|e| format!("Could not create {}: {e}", folder.display()))?;
    tempfile::NamedTempFile::new_in(&folder)
        .map_err(|e| format!("{} is not writable: {e}", folder.display()))?;
    // Not `canonicalize`: on Windows it returns a `\\?\` path that people do not recognise.
    Ok(folder)
}

fn same(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// `POST /api/storage` `{"folder"}`: choose the local data folder and move caches already kept
/// elsewhere into it (`state.json` stays where it is; clones are fetched again on their next load).
pub fn save_storage(app: &App, value: &Value) -> Result<Value, String> {
    let folder = validate_folder(value)?;
    let previous = app.data_dir();
    let mut moved = Vec::new();
    let mut kept = Vec::new();
    if !same(&previous, &folder) {
        for name in MOVABLE {
            let from = previous.join(name);
            let to = folder.join(name);
            if !from.exists() {
                continue;
            }
            if to.exists() {
                kept.push(name.to_string());
            } else if std::fs::rename(&from, &to).is_ok() {
                moved.push(name.to_string());
            } else {
                kept.push(name.to_string());
            }
        }
    }
    app.state()
        .set_section(
            STORAGE_SECTION,
            json!({"folder": folder.display().to_string()}),
        )
        .map_err(|e| e.to_string())?;
    app.set_data_dir(folder.clone());
    let mut result = describe_storage(app);
    result["migrated"] = if moved.is_empty() && kept.is_empty() {
        Value::Null
    } else {
        json!({"moved": moved, "merged": [], "kept": kept, "from": previous.display().to_string()})
    };
    if !same(&previous, &folder) {
        result["previous"] = json!(previous.display().to_string());
    }
    Ok(result)
}

// ------------------------------------------------------------------------ Dataform schedules

pub const WORKFLOW_SECTION: &str = "workflow_configs";
pub const DEFAULT_LOCATION: &str = "us-central1";

fn valid_location(text: &str) -> bool {
    let bytes = text.as_bytes();
    (2..=41).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

fn valid_project(text: &str) -> bool {
    let bytes = text.as_bytes();
    (1..=100).contains(&bytes.len())
        && bytes[0].is_ascii_alphabetic()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b".:_-".contains(b))
}

/// `host/owner/repo` in lower case: SSH and https forms, `.git` and a trailing `/` compare equal.
pub fn norm_git_url(url: &str) -> String {
    let mut text = url.trim().to_lowercase();
    if let Some(pos) = text.find("://") {
        let scheme = &text[..pos];
        if !scheme.is_empty()
            && scheme.as_bytes()[0].is_ascii_lowercase()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+.-".contains(&b))
        {
            text = text[pos + 3..].to_string();
        }
    }
    if let Some(at) = text.find('@') {
        if !text[..at].contains('/') {
            text = text[at + 1..].to_string();
        }
    }
    if let Some(colon) = text.find(':') {
        let host = &text[..colon];
        if !host.is_empty() && !host.contains('/') {
            let rest = &text[colon + 1..];
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            let port = digits > 0 && rest.as_bytes().get(digits) == Some(&b'/');
            text = if port {
                format!("{host}/{}", &rest[digits + 1..])
            } else {
                format!("{host}/{rest}")
            };
        }
    }
    let mut text = text.trim_end_matches('/').to_string();
    if let Some(stripped) = text.strip_suffix(".git") {
        text = stripped.to_string();
    }
    text.trim_end_matches('/').to_string()
}

fn workflow_settings(state: &StateStore) -> Map<String, Value> {
    state.section_object(WORKFLOW_SECTION)
}

/// The Dataform location searched by default.
pub fn default_location(state: &StateStore) -> String {
    workflow_settings(state)
        .get("location")
        .and_then(Value::as_str)
        .filter(|l| valid_location(l))
        .unwrap_or(DEFAULT_LOCATION)
        .to_string()
}

fn search_for(state: &StateStore, url: &str) -> Value {
    let saved = workflow_settings(state);
    let override_ = saved
        .get("overrides")
        .and_then(|o| o.get(norm_git_url(url)))
        .cloned()
        .unwrap_or(Value::Null);
    let projects: Vec<String> = override_["projects"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|p| valid_project(p))
        .map(str::to_string)
        .collect();
    let projects = if projects.is_empty() {
        kumosql_bq::catalog::selected_projects(state)
    } else {
        projects
    };
    let location = override_["location"]
        .as_str()
        .filter(|l| valid_location(l))
        .map(str::to_string)
        .unwrap_or_else(|| default_location(state));
    json!({"projects": projects, "location": location, "override": override_.is_object()})
}

/// The schedule status of one repository. This build reads Dataform schedules from saved data
/// only and never calls the Dataform API on its own.
pub fn workflow_summary(state: &StateStore, url: &str, refresh: bool) -> Value {
    let mut base = search_for(state, url);
    if base["projects"].as_array().map_or(true, Vec::is_empty) {
        base["state"] = json!("needs_projects");
        base["message"] = json!("Choose the Google Cloud projects Dataform runs in under Settings, BigQuery projects, or set them for this repository.");
        return base;
    }
    if refresh {
        base["state"] = json!("error");
        base["message"] = json!("Reading Dataform schedules needs the Dataform API, which this build does not call; nothing was requested.");
    } else {
        base["state"] = json!("not_loaded");
        base["message"] = json!("Not loaded yet.");
    }
    base
}

/// The `workflow` block of the graph payload (saved data only).
pub fn workflow_annotation(_app: &App, _url: &str) -> Value {
    json!({"state": "not_loaded"})
}

/// Save a per-repository override of projects/location (empty values clear it) and optionally
/// the default location.
pub fn save_workflow(
    state: &StateStore,
    url: Option<&str>,
    projects: &Value,
    location: &Value,
    default: &Value,
) -> Result<Value, String> {
    let mut saved = workflow_settings(state);
    if !default.is_null() {
        let Some(text) = default
            .as_str()
            .map(str::trim)
            .filter(|t| valid_location(t))
        else {
            return Err("location must look like us-central1".into());
        };
        saved.insert("location".into(), json!(text));
    }
    let Some(url) = url else {
        state
            .set_section(WORKFLOW_SECTION, Value::Object(saved))
            .map_err(|e| e.to_string())?;
        return Ok(json!({"location": default_location(state)}));
    };
    let key = norm_git_url(url);
    if key.is_empty() {
        return Err("unknown repository".into());
    }
    let items: Vec<String> = match projects {
        Value::Null => Vec::new(),
        Value::String(text) => text
            .split(|c: char| c.is_whitespace() || c == ',')
            .map(str::to_string)
            .collect(),
        Value::Array(items) if items.iter().all(Value::is_string) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => return Err("projects must be a list of project ids".into()),
    };
    let items: Vec<String> = kumosql_refactor::util::dedup_keep_order(
        items
            .iter()
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty()),
    )
    .into_iter()
    .take(20)
    .collect();
    if let Some(bad) = items.iter().find(|p| !valid_project(p)) {
        return Err(format!("not a project id: {bad}"));
    }
    let location = match location {
        Value::Null => None,
        Value::String(t) if t.trim().is_empty() => None,
        Value::String(t) if valid_location(t.trim()) => Some(t.trim().to_string()),
        _ => return Err("location must look like us-central1".into()),
    };
    let mut overrides = saved
        .get("overrides")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if items.is_empty() && location.is_none() {
        overrides.remove(&key);
    } else {
        let mut entry = json!({"projects": items});
        if let Some(location) = location {
            entry["location"] = json!(location);
        }
        overrides.insert(key, entry);
    }
    saved.insert("overrides".into(), Value::Object(overrides));
    state
        .set_section(WORKFLOW_SECTION, Value::Object(saved))
        .map_err(|e| e.to_string())?;
    Ok(workflow_summary(state, url, false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solver_settings_round_trip_and_validate() {
        let state = StateStore::in_memory();
        assert_eq!(prover_settings(&state)["enabled"], true);
        let saved = save_prover(&state, &json!({"enabled": false, "timeout_ms": 2000})).unwrap();
        assert_eq!(
            (saved["enabled"].clone(), saved["timeout_ms"].clone()),
            (json!(false), json!(2000))
        );
        for bad in [
            json!({"enabled": "yes"}),
            json!({"timeout_ms": 1}),
            json!({"bounded_rows": 7}),
            json!({"bounded_rows": true}),
        ] {
            assert!(save_prover(&state, &bad).is_err());
        }
        assert_eq!(prover_settings(&state)["enabled"], false);
    }

    #[test]
    fn lineage_limits_validate() {
        let state = StateStore::in_memory();
        assert_eq!(lineage_settings(&state)["model_seconds"], 60.0);
        assert_eq!(
            save_lineage(&state, &json!({"model_seconds": 0})).unwrap()["model_seconds"],
            0.0
        );
        assert!(save_lineage(&state, &json!({"total_seconds": -1})).is_err());
        assert!(save_lineage(&state, &json!({"total_seconds": "5"})).is_err());
    }

    #[test]
    fn git_urls_normalize() {
        for url in [
            "https://github.com/Owner/Repo.git",
            "git@github.com:owner/repo.git",
            "ssh://git@github.com:22/owner/repo/",
            "https://token@github.com/owner/repo",
        ] {
            assert_eq!(norm_git_url(url), "github.com/owner/repo", "{url}");
        }
    }

    #[test]
    fn schedule_overrides_validate() {
        let state = StateStore::in_memory();
        let url = "https://github.com/o/r";
        assert_eq!(
            workflow_summary(&state, url, false)["state"],
            "needs_projects"
        );
        let saved = save_workflow(
            &state,
            Some(url),
            &json!("proj-a, proj-b"),
            &json!("europe-west1"),
            &Value::Null,
        )
        .unwrap();
        assert_eq!(saved["projects"], json!(["proj-a", "proj-b"]));
        assert_eq!(saved["location"], "europe-west1");
        assert_eq!(saved["state"], "not_loaded");
        assert!(save_workflow(
            &state,
            Some(url),
            &json!(["1bad"]),
            &Value::Null,
            &Value::Null
        )
        .is_err());
        assert!(save_workflow(
            &state,
            None,
            &Value::Null,
            &Value::Null,
            &json!("Bad Location")
        )
        .is_err());
    }
}
