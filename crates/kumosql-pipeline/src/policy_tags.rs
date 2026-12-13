//! BigQuery policy tags a project declares on its columns, read without running anything.
//!
//! A column, or a field nested inside a `RECORD` column, can declare `bigqueryPolicyTags`:
//!
//! * in a Dataform config's `columns` block (`.sqlx`, `publish(...)`):
//!   `columns: {payload: {description: "...", columns: {x: {bigqueryPolicyTags: ["tag"]}}}}`;
//! * in a compiled graph's `actionDescriptor.columns` list (`{path: ["payload", "x"],
//!   bigqueryPolicyTags: [...]}`), or a compiled `columns` mapping shaped like the config block.
//!
//! Each declaration becomes one [`ColumnPolicyTags`] keyed by its full field path, so two nested
//! fields that share a leaf name stay apart. A value that can only be known by running code is
//! kept as unresolved with a reason, never guessed and never mistaken for "no tags"; the
//! expression itself is not kept.
//!
//! These are declarations. This module does not claim that BigQuery enforces them and does not
//! copy them to columns derived from a tagged one. [`diff_policy_tags`] compares two readings so
//! a tag-only change shows up in [`crate::schema_change::diff_pipelines`].

use kumosql_sql::js::JsValue;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::column_docs::why;
use crate::types::ColumnPolicyTags;

/// The config key.
pub const KEY: &str = "bigqueryPolicyTags";

fn push(found: &mut Vec<ColumnPolicyTags>, entry: ColumnPolicyTags) {
    let path: Vec<&str> = entry.path.iter().map(String::as_str).collect();
    if let Some(existing) = found.iter_mut().find(|e| e.is_for(&path)) {
        for tag in entry.tags {
            if !existing.tags.contains(&tag) {
                existing.tags.push(tag);
            }
        }
        if existing.unresolved.is_none() {
            existing.unresolved = entry.unresolved;
        }
    } else {
        found.push(entry);
    }
}

fn tag_text(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn add_tag(tags: &mut Vec<String>, text: &str) {
    if let Some(tag) = tag_text(text) {
        if !tags.contains(&tag) {
            tags.push(tag);
        }
    }
}

/// One `bigqueryPolicyTags` value from a config: a string or a list of strings.
fn js_tags(path: Vec<String>, value: &JsValue) -> ColumnPolicyTags {
    let mut entry = ColumnPolicyTags {
        path,
        ..ColumnPolicyTags::default()
    };
    match value {
        JsValue::String(s) => add_tag(&mut entry.tags, s),
        JsValue::Array(items) => {
            for item in items {
                match item {
                    JsValue::String(s) => add_tag(&mut entry.tags, s),
                    JsValue::Expression(e) => {
                        entry.unresolved.get_or_insert_with(|| why(e));
                    }
                    _ => {
                        entry
                            .unresolved
                            .get_or_insert_with(|| "a declared tag is not text".into());
                    }
                }
            }
        }
        JsValue::Expression(e) => entry.unresolved = Some(why(e)),
        JsValue::Null | JsValue::Undefined => {}
        _ => entry.unresolved = Some("the declared tags are not text".into()),
    }
    entry
}

fn walk_js(prefix: &[String], value: &JsValue, found: &mut Vec<ColumnPolicyTags>) {
    let map = match value {
        JsValue::Object(map) => map,
        JsValue::Expression(e) => {
            let mut path = prefix.to_vec();
            path.push("*".into());
            push(
                found,
                ColumnPolicyTags {
                    path,
                    tags: Vec::new(),
                    unresolved: Some(why(e)),
                },
            );
            return;
        }
        _ => return,
    };
    for (name, entry) in map {
        let mut path = prefix.to_vec();
        path.push(name.clone());
        match entry {
            JsValue::Object(fields) => {
                if let Some(tags) = fields.get(KEY) {
                    if !matches!(tags, JsValue::Null | JsValue::Undefined) {
                        push(found, js_tags(path.clone(), tags));
                    }
                }
                if let Some(nested) = fields.get("columns") {
                    walk_js(&path, nested, found);
                }
            }
            JsValue::Expression(e) => push(
                found,
                ColumnPolicyTags {
                    path,
                    tags: Vec::new(),
                    unresolved: Some(why(e)),
                },
            ),
            _ => {}
        }
    }
}

/// The policy tags of a config's `columns` block, nested fields included.
pub fn policy_tags_from_js(columns: &JsValue) -> Vec<ColumnPolicyTags> {
    let mut found = Vec::new();
    walk_js(&[], columns, &mut found);
    found
}

fn json_tags(path: Vec<String>, value: &Value) -> ColumnPolicyTags {
    let mut entry = ColumnPolicyTags {
        path,
        ..ColumnPolicyTags::default()
    };
    match value {
        Value::String(s) => add_tag(&mut entry.tags, s),
        Value::Array(items) => {
            for item in items {
                match item {
                    Value::String(s) => add_tag(&mut entry.tags, s),
                    _ => {
                        entry
                            .unresolved
                            .get_or_insert_with(|| "a declared tag is not text".into());
                    }
                }
            }
        }
        _ => entry.unresolved = Some("the declared tags are not text".into()),
    }
    entry
}

fn walk_json(
    prefix: &[String],
    map: &serde_json::Map<String, Value>,
    found: &mut Vec<ColumnPolicyTags>,
) {
    for (name, entry) in map {
        let Value::Object(fields) = entry else {
            continue;
        };
        let mut path = prefix.to_vec();
        path.push(name.clone());
        if let Some(tags) = fields.get(KEY).filter(|v| !v.is_null()) {
            push(found, json_tags(path.clone(), tags));
        }
        if let Some(Value::Object(nested)) = fields.get("columns") {
            walk_json(&path, nested, found);
        }
    }
}

/// The policy tags of one compiled-graph entry: `actionDescriptor.columns` (a list of `{path,
/// bigqueryPolicyTags}`, each path a column then its nested fields) or a `columns` mapping.
pub fn compiled_policy_tags(item: &Value) -> Vec<ColumnPolicyTags> {
    let mut found = Vec::new();
    let blocks = [
        item.get("actionDescriptor").and_then(|d| d.get("columns")),
        item.get("columns"),
    ];
    for block in blocks.into_iter().flatten() {
        match block {
            Value::Array(items) => {
                for entry in items {
                    let Some(path) = entry.get("path").and_then(Value::as_array) else {
                        continue;
                    };
                    let parts: Vec<String> = path
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect();
                    if parts.is_empty() || parts.len() != path.len() {
                        continue;
                    }
                    if let Some(tags) = entry.get(KEY).filter(|v| !v.is_null()) {
                        push(&mut found, json_tags(parts, tags));
                    }
                }
            }
            Value::Object(map) => walk_json(&[], map, &mut found),
            _ => {}
        }
    }
    found
}

/// How the declared tags of one column or field differ between two readings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyTagChange {
    /// The column, then each nested field, as the newer reading spells it (the older when gone).
    pub path: Vec<String>,
    /// The declaration before; `None`: none was declared.
    pub before: Option<ColumnPolicyTags>,
    /// The declaration after; `None`: none is declared.
    pub after: Option<ColumnPolicyTags>,
}

fn same(a: &ColumnPolicyTags, b: &ColumnPolicyTags) -> bool {
    let sorted = |t: &[String]| {
        let mut t = t.to_vec();
        t.sort();
        t
    };
    sorted(&a.tags) == sorted(&b.tags) && a.unresolved.is_some() == b.unresolved.is_some()
}

/// The declarations added, removed or changed between two readings of one table. Paths compare
/// without case; tag order does not count. A declaration that is unresolved on either side is
/// reported whenever its readable part or its resolvedness differs.
pub fn diff_policy_tags(
    before: &[ColumnPolicyTags],
    after: &[ColumnPolicyTags],
) -> Vec<PolicyTagChange> {
    fn path_of(e: &ColumnPolicyTags) -> Vec<&str> {
        e.path.iter().map(String::as_str).collect()
    }
    let mut changes = Vec::new();
    for new in after {
        let old = before.iter().find(|o| o.is_for(&path_of(new)));
        if old.is_none_or(|o| !same(o, new)) {
            changes.push(PolicyTagChange {
                path: new.path.clone(),
                before: old.cloned(),
                after: Some(new.clone()),
            });
        }
    }
    for old in before {
        if !after.iter().any(|n| n.is_for(&path_of(old))) {
            changes.push(PolicyTagChange {
                path: old.path.clone(),
                before: Some(old.clone()),
                after: None,
            });
        }
    }
    changes.sort_by_key(|c| c.path.iter().map(|p| p.to_lowercase()).collect::<Vec<_>>());
    changes
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn compiled_paths_keep_nested_fields_apart() {
        let item = json!({"actionDescriptor": {"columns": [
            {"path": ["a", "id"], "bigqueryPolicyTags": ["t1", "t2", "t1"]},
            {"path": ["b", "id"], "bigqueryPolicyTags": "t3"},
            {"path": ["c"], "description": "no tags"},
            {"path": ["d"], "bigqueryPolicyTags": [3]}
        ]}});
        let tags = compiled_policy_tags(&item);
        assert_eq!(tags.len(), 3);
        assert_eq!(tags[0].path, ["a", "id"]);
        assert_eq!(tags[0].tags, ["t1", "t2"]);
        assert_eq!(tags[1].tags, ["t3"]);
        assert!(!tags[2].is_complete());
    }

    #[test]
    fn diff_ignores_order_and_reports_removal() {
        let one = |path: &[&str], tags: &[&str]| ColumnPolicyTags {
            path: path.iter().map(|s| s.to_string()).collect(),
            tags: tags.iter().map(|s| s.to_string()).collect(),
            unresolved: None,
        };
        let before = [one(&["a"], &["x", "y"]), one(&["b"], &["z"])];
        let after = [one(&["A"], &["y", "x"])];
        let changes = diff_policy_tags(&before, &after);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].path, ["b"]);
        assert!(changes[0].after.is_none());
    }
}
