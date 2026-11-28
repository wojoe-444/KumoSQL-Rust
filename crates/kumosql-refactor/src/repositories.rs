//! Connected Dataform repositories: a saved setting, not a one-time page action.
//!
//! The list lives in the `repositories` section of `state.json` (shared by the UI and the CLI). One
//! connected repository is *active*. Loading is the caller's job (git runs outside this module):
//! [`load`] takes the loader as a closure and records its outcome on the entry. Every saved URL and
//! message has credentials removed before it is written or returned.

use std::collections::BTreeSet;
use std::sync::Mutex;

use kumosql_pipeline::git_repo::{parse_branch, parse_remote, sanitize_credentials};
use serde_json::{json, Map, Value};

use crate::workspace::Workspace;

pub const SECTION: &str = "repositories";
pub const MAX_REPOSITORIES: usize = 20;

static LOADING: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

fn loading() -> std::sync::MutexGuard<'static, BTreeSet<String>> {
    LOADING.lock().unwrap_or_else(|e| e.into_inner())
}

/// What a load reports back (the loader's outcome).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LoadOutcome {
    pub label: String,
    pub files: usize,
    pub content_key: Option<String>,
    pub actual_branch: Option<String>,
    pub note: Option<String>,
}

fn clean(value: &Value) -> Value {
    match value {
        Value::String(s) => Value::String(sanitize_credentials(s)),
        other => other.clone(),
    }
}

fn read(ws: &Workspace) -> Value {
    let saved = ws.section(SECTION, json!({}));
    let mut items: Vec<Value> = Vec::new();
    for item in saved
        .get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let ok = item.get("id").is_some_and(Value::is_string)
            && item.get("url").is_some_and(Value::is_string);
        if let (true, Some(map)) = (ok, item.as_object()) {
            items.push(Value::Object(
                map.iter().map(|(k, v)| (k.clone(), clean(v))).collect(),
            ));
        }
    }
    let mut active = saved.get("active").cloned().unwrap_or(Value::Null);
    if !items.iter().any(|i| i.get("id") == Some(&active)) {
        active = items
            .first()
            .and_then(|i| i.get("id").cloned())
            .unwrap_or(Value::Null);
    }
    let data = json!({"items": items, "active": active});
    if data != saved {
        // historical URLs and errors lose their credentials before any answer is returned
        let _ = ws.set_section(SECTION, data.clone());
    }
    data
}

/// `{"repositories": [...], "active": id | null}`, with a `loading` flag on entries being loaded.
pub fn listing(ws: &Workspace) -> Value {
    let data = read(ws);
    let busy = loading().clone();
    let items: Vec<Value> = data["items"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|mut item| {
            if item
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| busy.contains(id))
            {
                item["loading"] = json!(true);
            }
            item
        })
        .collect();
    json!({"repositories": items, "active": data["active"]})
}

/// Save the list of `{url, branch}` entries; existing entries keep their load status. New entries
/// need a data folder for their clones (`storage_configured`).
pub fn replace(
    ws: &Workspace,
    entries: &Value,
    active: Option<&str>,
    storage_configured: bool,
) -> Result<Value, String> {
    let Some(entries) = entries.as_array().filter(|e| e.len() <= MAX_REPOSITORIES) else {
        return Err(format!(
            "repositories must be a list of at most {MAX_REPOSITORIES}"
        ));
    };
    let current: Vec<Value> = read(ws)["items"].as_array().cloned().unwrap_or_default();
    let key_of = |item: &Value| {
        (
            item.get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            item.get("branch")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        )
    };
    let mut items: Vec<Value> = Vec::new();
    let mut seen = BTreeSet::new();
    let mut new_entry = false;
    for entry in entries {
        let Some(map) = entry.as_object() else {
            return Err("each repository must be an object with a url".into());
        };
        let url = parse_remote(map.get("url").and_then(Value::as_str).unwrap_or(""))
            .map_err(|e| e.to_string())?;
        let branch =
            parse_branch(map.get("branch").and_then(Value::as_str)).map_err(|e| e.to_string())?;
        let key = (url.clone(), branch.clone().unwrap_or_default());
        if !seen.insert(key.clone()) {
            continue;
        }
        match current.iter().find(|i| key_of(i) == key) {
            Some(existing) => items.push(existing.clone()),
            None => {
                new_entry = true;
                let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
                items.push(json!({"id": id, "url": url, "branch": branch}));
            }
        }
    }
    if new_entry && !storage_configured {
        return Err("Choose a local data folder first (Settings > Storage). KumoSQL keeps repository clones there.".into());
    }
    let ids: Vec<&str> = items
        .iter()
        .filter_map(|i| i.get("id").and_then(Value::as_str))
        .collect();
    let active = match active {
        Some(a) if ids.contains(&a) => json!(a),
        _ => ids.first().map(|i| json!(i)).unwrap_or(Value::Null),
    };
    let data = json!({"items": items, "active": active});
    ws.set_section(SECTION, data.clone())?;
    Ok(json!({"repositories": data["items"], "active": data["active"]}))
}

/// Remove every connected repository from the saved list (clones and caches are the caller's).
pub fn clear_all(ws: &Workspace) -> Result<usize, String> {
    let count = read(ws)["items"].as_array().map_or(0, Vec::len);
    ws.set_section(SECTION, json!({"items": [], "active": null}))?;
    loading().clear();
    Ok(count)
}

/// Make `id` the active repository (it is not loaded here).
pub fn activate(ws: &Workspace, id: &str) -> Result<(), String> {
    let mut data = read(ws);
    if !data["items"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|i| i.get("id").and_then(Value::as_str) == Some(id))
    {
        return Err("unknown repository".into());
    }
    data["active"] = json!(id);
    ws.set_section(SECTION, data)
}

/// Change one saved entry (re-read first: the list may have been edited while git ran).
pub fn update(
    ws: &Workspace,
    id: &str,
    drop: &[&str],
    fields: Map<String, Value>,
    make_active: bool,
) -> Result<(), String> {
    let mut data = read(ws);
    let Some(items) = data["items"].as_array_mut() else {
        return Ok(());
    };
    let Some(item) = items
        .iter_mut()
        .find(|i| i.get("id").and_then(Value::as_str) == Some(id))
    else {
        return Ok(());
    };
    if let Some(map) = item.as_object_mut() {
        for key in drop {
            map.remove(*key);
        }
        for (k, v) in fields {
            map.insert(k, clean(&v));
        }
    }
    if make_active {
        data["active"] = json!(id);
    }
    ws.set_section(SECTION, data)
}

/// Load one connected repository with `loader(url, branch, refresh)` and record the outcome. The
/// loader's error (credentials removed) is saved on the entry and returned.
pub fn load(
    ws: &Workspace,
    id: &str,
    refresh: bool,
    loader: impl FnOnce(&str, Option<&str>, bool) -> Result<LoadOutcome, String>,
) -> Result<LoadOutcome, String> {
    let data = read(ws);
    let item = data["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|i| i.get("id").and_then(Value::as_str) == Some(id))
        .cloned()
        .ok_or("unknown repository")?;
    let url = item["url"].as_str().unwrap_or("").to_string();
    let branch = item
        .get("branch")
        .and_then(Value::as_str)
        .map(str::to_string);
    loading().insert(id.to_string());
    let result = loader(&url, branch.as_deref(), refresh);
    loading().remove(id);
    let now = crate::util::now_isoformat();
    match result {
        Err(error) => {
            let message = sanitize_credentials(&error);
            let mut fields = Map::new();
            fields.insert("error".into(), json!(message));
            fields.insert("error_at".into(), json!(now));
            update(ws, id, &[], fields, false)?;
            Err(message)
        }
        Ok(outcome) => {
            let mut fields = Map::new();
            fields.insert("last_loaded".into(), json!(now));
            fields.insert("label".into(), json!(outcome.label));
            fields.insert("files".into(), json!(outcome.files));
            fields.insert("content_key".into(), json!(outcome.content_key));
            fields.insert("actual_branch".into(), json!(outcome.actual_branch));
            let mut drop = vec!["error", "error_at", "stale_reason"];
            match &outcome.note {
                Some(note) => {
                    fields.insert("note".into(), json!(note));
                }
                None => drop.push("note"),
            }
            update(ws, id, &drop, fields, true)?;
            Ok(outcome)
        }
    }
}

/// After a fallback to the cached clone, keep the refresh error visible.
pub fn record_stale(ws: &Workspace, id: &str, reason: &str) -> Result<(), String> {
    let mut fields = Map::new();
    fields.insert("stale_reason".into(), json!(reason));
    update(ws, id, &[], fields, false)
}
