//! The keep-set of a reduction: which actions the caller names, and which ones `--keep auto`,
//! usage exports and protected patterns add as roots. Roots are never deleted or folded away
//! unless the caller overrides them per action. The set is written to the output (see
//! [`KeepSet::to_json`]) and read back with [`KeepSet::from_json`], so it can be reviewed and
//! reused. Nothing here reads a file: callers hand over parsed usage references.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_analysis::untangle_noise::glob_matches;
use kumosql_pipeline::{ModelKind, Pipeline};
use serde_json::{json, Value};

use super::ReductionError;

/// The word that asks for the keep-set to be inferred.
pub const AUTO: &str = "auto";

/// The lists of `auto_roots` a keep file may hold.
const AUTO_ROOT_FIELDS: [&str; 3] = ["no_readers", "usage_exports", "protected"];

/// The accepted shape of a keep file, as error messages spell it.
pub const KEEP_FILE_FIELDS: &str = "the accepted fields are `explicit` (a list of action names) and `auto_roots.{no_readers,usage_exports,protected}` (lists of action names), optionally under `keep_set` (a whole reduce report)";

/// The error of a keep-set whose roots match no action (a usage export or protected pattern
/// that names nothing in the project). It names no table or path, so callers may show it as is.
pub const EMPTY_KEEP_SET: &str = "the keep-set is empty: no --keep output was named and no usage export table or protected pattern matches an action of the project";

/// One table named by a usage export, and the export it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageRef {
    pub table: String,
    /// A label for the export (a file name, never a full path).
    pub source: String,
}

/// The keep-set, by where each member came from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeepSet {
    /// Named by the caller.
    pub explicit: Vec<String>,
    /// Added by `--keep auto`: no reader other than assertions.
    pub no_readers: Vec<String>,
    /// Referenced by a usage export.
    pub usage_exports: Vec<String>,
    /// Matching a protected schema or name pattern.
    pub protected: Vec<String>,
}

impl KeepSet {
    pub fn to_json(&self) -> Value {
        json!({
            "explicit": self.explicit,
            "auto_roots": {
                "no_readers": self.no_readers,
                "usage_exports": self.usage_exports,
                "protected": self.protected,
            },
        })
    }

    /// Read the shape [`KeepSet::to_json`] writes, or a whole reduce report holding it under
    /// `keep_set`. An object that holds none of the accepted fields, an `auto_roots` that is not
    /// an object or holds an unknown list, and a member that is not a list of names are errors
    /// that name the accepted fields ([`KEEP_FILE_FIELDS`]).
    pub fn from_json(value: &Value) -> Result<KeepSet, String> {
        let value = value.get("keep_set").unwrap_or(value);
        let Some(object) = value.as_object() else {
            return Err(format!(
                "a keep file must be a JSON object; {KEEP_FILE_FIELDS}"
            ));
        };
        if !object.is_empty()
            && !object.contains_key("explicit")
            && !object.contains_key("auto_roots")
        {
            let mut found: Vec<&str> = object.keys().map(String::as_str).collect();
            found.truncate(5);
            return Err(format!(
                "a keep file holds none of the accepted fields (found {}); {KEEP_FILE_FIELDS}",
                found.join(", ")
            ));
        }
        let list = |v: Option<&Value>, what: &str| -> Result<Vec<String>, String> {
            match v {
                None | Some(Value::Null) => Ok(Vec::new()),
                Some(Value::Array(items)) => items
                    .iter()
                    .map(|i| {
                        i.as_str().map(str::to_string).ok_or_else(|| {
                            format!(
                                "`{what}` must list action names as strings; {KEEP_FILE_FIELDS}"
                            )
                        })
                    })
                    .collect(),
                Some(_) => Err(format!(
                    "`{what}` must be a list of action names; {KEEP_FILE_FIELDS}"
                )),
            }
        };
        let roots = match object.get("auto_roots") {
            None | Some(Value::Null) => None,
            Some(Value::Object(roots)) => {
                if let Some(unknown) = roots
                    .keys()
                    .find(|k| !AUTO_ROOT_FIELDS.contains(&k.as_str()))
                {
                    return Err(format!(
                        "`auto_roots.{unknown}` is not an accepted field; {KEEP_FILE_FIELDS}"
                    ));
                }
                Some(roots)
            }
            Some(_) => {
                return Err(format!(
                    "`auto_roots` must be an object of lists; {KEEP_FILE_FIELDS}"
                ))
            }
        };
        let root = |name: &str| {
            list(
                roots.and_then(|r| r.get(name)),
                &format!("auto_roots.{name}"),
            )
        };
        Ok(KeepSet {
            explicit: list(object.get("explicit"), "explicit")?,
            no_readers: root("no_readers")?,
            usage_exports: root("usage_exports")?,
            protected: root("protected")?,
        })
    }
}

/// What the caller adds to the plain `keep` list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeepPolicy {
    /// Tables the usage exports reference.
    pub usage: Vec<UsageRef>,
    /// Schema name globs that must stay (config `protected.schemas`).
    pub protect_schemas: Vec<String>,
    /// Table or action name globs that must stay (config `protected.names`).
    pub protect_names: Vec<String>,
    /// Actions that may be deleted although a usage export or a protected pattern names them.
    pub allow_delete: Vec<String>,
    /// A keep-set saved from an earlier run, used as given.
    pub keep_file: Option<KeepSet>,
    /// Plan only: list deletions and folds with their evidence, prove nothing.
    pub preview: bool,
}

impl KeepPolicy {
    pub fn is_default(&self) -> bool {
        *self == KeepPolicy::default()
    }

    /// Whether this policy names keep roots of its own (a keep file, a usage export or a
    /// protected pattern), so that no explicit `keep` list is required.
    pub fn has_roots(&self) -> bool {
        self.keep_file.is_some()
            || !self.usage.is_empty()
            || !self.protect_schemas.is_empty()
            || !self.protect_names.is_empty()
    }
}

/// What a project offers the derivation.
pub(crate) struct Inputs<'a> {
    pub pipeline: &'a Pipeline,
    /// Action -> the actions it reads.
    pub reads: &'a BTreeMap<String, BTreeSet<String>>,
    /// Lower-case words JavaScript files mention.
    pub js_words: &'a BTreeSet<String>,
}

pub(crate) struct Derived {
    pub set: KeepSet,
    /// Every output to keep, explicit ones first.
    pub kept: Vec<String>,
    /// Action -> why a usage export or protected pattern names it (including allowed ones).
    pub evidence: BTreeMap<String, Vec<String>>,
    pub refused: Vec<Value>,
    pub allowed: Vec<Value>,
    pub unmatched: Vec<String>,
}

fn normalize(name: &str) -> String {
    name.trim()
        .trim_matches(|c| c == '`' || c == '"')
        .replace(['`', '"'], "")
        .to_lowercase()
}

/// Every action a usage table name may mean. A name that fits several actions protects all of
/// them: wrongly keeping an action costs less than wrongly deleting one.
pub(crate) fn usage_matches(pipeline: &Pipeline, table: &str) -> Vec<String> {
    let name = normalize(table);
    let parts: Vec<&str> = name.split('.').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return Vec::new();
    }
    pipeline
        .models
        .iter()
        .filter(|(key, m)| {
            let target = m.target.name.to_lowercase();
            let schema = m.target.schema.to_lowercase();
            key.to_lowercase() == name
                || match parts.len() {
                    1 => !target.is_empty() && parts[0] == target,
                    n => {
                        let (s, t) = (parts[n - 2], parts[n - 1]);
                        !target.is_empty()
                            && t == target
                            && (s == schema || key.to_lowercase() == format!("{s}.{t}"))
                    }
                }
        })
        .map(|(k, _)| k.clone())
        .collect()
}

/// The protected patterns (`protected.schemas` and `protected.names` of the config) that a model
/// matches, as evidence lines; empty when it matches none. Matching ignores case. A name pattern
/// is tried against the name, the `schema.name` form and the model key.
pub fn protected_evidence(
    key: &str,
    schema: &str,
    name: &str,
    protect_schemas: &[String],
    protect_names: &[String],
) -> Vec<String> {
    let (schema, name) = (schema.to_lowercase(), name.to_lowercase());
    let qualified = format!("{schema}.{name}");
    let key = key.to_lowercase();
    let mut lines = Vec::new();
    for original in protect_schemas {
        if !schema.is_empty() && glob_matches(&original.to_lowercase(), &schema) {
            lines.push(format!("matches protected schema pattern {original}"));
        }
    }
    for original in protect_names {
        let glob = original.to_lowercase();
        if (!name.is_empty() && glob_matches(&glob, &name))
            || glob_matches(&glob, &qualified)
            || glob_matches(&glob, &key)
        {
            lines.push(format!("matches protected name pattern {original}"));
        }
    }
    lines
}

fn push_all(into: &mut Vec<String>, items: impl IntoIterator<Item = String>) {
    for item in items {
        crate::util::push_unique(into, item);
    }
}

fn reader_split(
    pipeline: &Pipeline,
    reads: &BTreeMap<String, BTreeSet<String>>,
    key: &str,
) -> (Vec<String>, Vec<String>) {
    let (mut plain, mut assertions) = (Vec::new(), Vec::new());
    for (reader, set) in reads {
        if reader != key && set.contains(key) {
            match pipeline.models.get(reader).map(|m| m.kind) {
                Some(ModelKind::Assertion) => assertions.push(reader.clone()),
                _ => plain.push(reader.clone()),
            }
        }
    }
    (plain, assertions)
}

/// Actions nothing but assertions read (so no other action, no JavaScript file).
fn without_readers(inputs: &Inputs) -> Vec<String> {
    inputs
        .pipeline
        .models
        .iter()
        .filter(|(_, m)| m.kind != ModelKind::Assertion)
        .filter(|(k, m)| {
            !inputs.js_words.contains(&m.target.name.to_lowercase())
                && reader_split(inputs.pipeline, inputs.reads, k).0.is_empty()
        })
        .map(|(k, _)| k.clone())
        .collect()
}

pub(crate) fn derive(
    inputs: &Inputs,
    keep: &[String],
    policy: &KeepPolicy,
    resolve: &dyn Fn(&[String]) -> Result<Vec<String>, ReductionError>,
    needed_from: &dyn Fn(&[String]) -> BTreeSet<String>,
) -> Result<Derived, ReductionError> {
    let auto = keep.iter().any(|k| k.trim().eq_ignore_ascii_case(AUTO));
    let names: Vec<String> = keep
        .iter()
        .filter(|k| !k.trim().eq_ignore_ascii_case(AUTO))
        .cloned()
        .collect();
    let resolve_all = |names: &[String]| -> Result<Vec<String>, ReductionError> {
        if names.is_empty() {
            Ok(Vec::new())
        } else {
            resolve(names)
        }
    };
    let mut set = KeepSet {
        explicit: resolve_all(&names)?,
        ..KeepSet::default()
    };
    if let Some(file) = &policy.keep_file {
        push_all(&mut set.explicit, resolve_all(&file.explicit)?);
        set.no_readers = resolve_all(&file.no_readers)?;
        set.usage_exports = resolve_all(&file.usage_exports)?;
        set.protected = resolve_all(&file.protected)?;
    }
    if auto {
        push_all(&mut set.no_readers, without_readers(inputs));
    }
    // usage exports and protected patterns
    let mut evidence: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut fresh_usage: Vec<String> = Vec::new();
    let mut fresh_protected: Vec<String> = Vec::new();
    let mut unmatched: BTreeSet<String> = BTreeSet::new();
    for reference in &policy.usage {
        let found = usage_matches(inputs.pipeline, &reference.table);
        if found.is_empty() {
            if !normalize(&reference.table).is_empty() {
                unmatched.insert(normalize(&reference.table));
            }
            continue;
        }
        for key in found {
            let line = format!(
                "usage export {}: {}",
                reference.source,
                reference.table.trim()
            );
            let lines = evidence.entry(key.clone()).or_default();
            if !lines.contains(&line) {
                lines.push(line);
            }
            crate::util::push_unique(&mut fresh_usage, key);
        }
    }
    for (key, model) in &inputs.pipeline.models {
        let lines = protected_evidence(
            key,
            &model.target.schema,
            &model.target.name,
            &policy.protect_schemas,
            &policy.protect_names,
        );
        if !lines.is_empty() {
            evidence.entry(key.clone()).or_default().extend(lines);
            fresh_protected.push(key.clone());
        }
    }
    push_all(&mut set.usage_exports, fresh_usage);
    push_all(&mut set.protected, fresh_protected);
    // per-action override
    let allow: Vec<String> = resolve_all(&policy.allow_delete)?;
    let mut allowed = Vec::new();
    for key in &allow {
        let named_by_caller = set.explicit.contains(key);
        if let Some(lines) = evidence.get(key) {
            set.usage_exports.retain(|k| k != key);
            set.protected.retain(|k| k != key);
            allowed
                .push(json!({"model": key, "evidence": lines, "explicit_keep": named_by_caller}));
        }
    }
    for list in [
        &mut set.explicit,
        &mut set.no_readers,
        &mut set.usage_exports,
        &mut set.protected,
    ] {
        list.sort();
        list.dedup();
    }
    // explicit keeps keep the order the caller gave them
    let mut kept: Vec<String> = Vec::new();
    let given = if let Some(file) = &policy.keep_file {
        let mut order = resolve_all(&names)?;
        push_all(&mut order, resolve_all(&file.explicit)?);
        order
    } else {
        resolve_all(&names)?
    };
    push_all(&mut kept, given);
    for list in [
        &set.explicit,
        &set.no_readers,
        &set.usage_exports,
        &set.protected,
    ] {
        push_all(&mut kept, list.iter().cloned());
    }
    if kept.is_empty() {
        // roots were asked for (`auto`, a usage export, a protected pattern, a keep file) but
        // none of them matched an action
        let asked = auto
            || policy.keep_file.is_some()
            || !policy.usage.is_empty()
            || !policy.protect_schemas.is_empty()
            || !policy.protect_names.is_empty();
        return Err(ReductionError(if asked {
            EMPTY_KEEP_SET.into()
        } else {
            "name at least one output to keep".into()
        }));
    }
    // roots the caller did not choose, that only the usage exports or protected patterns retain
    let chosen: Vec<String> = set
        .explicit
        .iter()
        .chain(&set.no_readers)
        .cloned()
        .collect();
    let baseline = if chosen.is_empty() {
        BTreeSet::new()
    } else {
        needed_from(&chosen)
    };
    let refused = set
        .usage_exports
        .iter()
        .chain(&set.protected)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|k| !baseline.contains(*k))
        .map(|k| {
            json!({
                "model": k,
                "evidence": evidence.get(k).cloned().unwrap_or_default(),
                "reason": "kept: a usage export or a protected pattern names it",
                "allow_with": format!("--allow-delete {k}"),
            })
        })
        .collect();
    Ok(Derived {
        set,
        kept,
        evidence,
        refused,
        allowed,
        unmatched: unmatched.into_iter().collect(),
    })
}

const GROUPS: [(&str, &str); 7] = [
    ("no_readers", "Nothing reads it"),
    ("only_assertion_readers", "Only assertions read it"),
    (
        "unneeded_by_kept_outputs",
        "Read only by actions that are also removed",
    ),
    (
        "no_longer_read",
        "The actions that read it were rewritten and no longer do",
    ),
    ("folded", "Folded into another action"),
    (
        "assertion_dropped",
        "Assertion over actions that go or change",
    ),
    (
        "declaration_unused",
        "Declaration no remaining action reads",
    ),
];

/// The deletions and folds of a reduction, grouped by reason, each with the evidence used.
pub(crate) fn deletion_groups(
    inputs: &Inputs,
    derived: &Derived,
    usage_configured: bool,
    removed: &[Value],
    dropped_assertions: &[Value],
) -> Vec<Value> {
    let mut groups: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
    let gone: BTreeSet<&str> = removed
        .iter()
        .chain(dropped_assertions)
        .filter_map(|e| e["model"].as_str())
        .collect();
    let entries = removed
        .iter()
        .map(|e| (e, false))
        .chain(dropped_assertions.iter().map(|e| (e, true)));
    for (entry, assertion) in entries {
        let model = entry["model"].as_str().unwrap_or_default();
        let why = entry["why"].as_str().unwrap_or_default();
        let (plain, assertions) = reader_split(inputs.pipeline, inputs.reads, model);
        let folded = why.starts_with("folded into") || why.starts_with("merged into");
        let reason = if assertion || entry["kind"] == "assertion" {
            "assertion_dropped"
        } else if entry["kind"] == "declaration" {
            "declaration_unused"
        } else if folded {
            "folded"
        } else if plain.is_empty() && assertions.is_empty() {
            "no_readers"
        } else if plain.is_empty() {
            "only_assertion_readers"
        } else if plain.iter().any(|r| !gone.contains(r.as_str())) {
            "no_longer_read"
        } else {
            "unneeded_by_kept_outputs"
        };
        let usage_lines = derived.evidence.get(model).cloned().unwrap_or_default();
        let in_usage = usage_lines.iter().any(|l| l.starts_with("usage export"));
        let mut evidence = vec![why.to_string()];
        match reason {
            "no_readers" => evidence.push("no action reads it".into()),
            "only_assertion_readers" => evidence.push(format!(
                "read only by assertions: {}",
                assertions.join(", ")
            )),
            "unneeded_by_kept_outputs" => evidence.push(format!(
                "read only by removed actions: {}",
                plain.join(", ")
            )),
            "no_longer_read" => evidence.push(format!(
                "no longer read by the rewritten actions: {}",
                plain
                    .iter()
                    .filter(|r| !gone.contains(r.as_str()))
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            _ => {}
        }
        evidence.push(if in_usage {
            "appears in a usage export: removed only because --allow-delete said so".to_string()
        } else if usage_configured {
            "not referenced by any usage export".to_string()
        } else {
            "no usage export was given".to_string()
        });
        groups.entry(reason).or_default().push(json!({
            "model": model, "path": entry["path"], "kind": entry["kind"],
            "evidence": evidence, "readers": plain, "assertion_readers": assertions,
            "in_usage_export": in_usage, "usage_evidence": usage_lines,
        }));
    }
    GROUPS
        .iter()
        .filter_map(|(reason, label)| {
            let items = groups.remove(reason)?;
            Some(json!({"reason": reason, "description": label, "count": items.len(), "items": items}))
        })
        .collect()
}

/// The keep-set part of a reduction report.
pub(crate) fn report(
    inputs: &Inputs,
    derived: &Derived,
    policy: &KeepPolicy,
    removed: &[Value],
    dropped_assertions: &[Value],
) -> Value {
    let mut out = json!({
        "keep_set": derived.set.to_json(),
        "keep_refusals": {"refused": derived.refused, "allowed": derived.allowed},
        "deletion_groups": deletion_groups(inputs, derived, !policy.usage.is_empty(), removed, dropped_assertions),
        "preview": policy.preview,
    });
    if !policy.usage.is_empty() {
        out["usage_exports"] = json!({
            "references": policy.usage.len(),
            "unmatched": derived.unmatched,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_keep_file_round_trips_alone_or_inside_a_report() {
        let set = KeepSet {
            explicit: vec!["a".into()],
            no_readers: vec!["b".into()],
            usage_exports: vec!["c".into()],
            protected: vec!["d".into()],
        };
        assert_eq!(KeepSet::from_json(&set.to_json()).unwrap(), set);
        let report = json!({"schema": "kumosql/reduce/v1", "keep_set": set.to_json()});
        assert_eq!(KeepSet::from_json(&report).unwrap(), set);
        // missing lists are empty, as before
        let partial = KeepSet::from_json(&json!({"explicit": ["a"]})).unwrap();
        assert_eq!(partial.explicit, ["a"]);
        assert!(partial.no_readers.is_empty());
        assert_eq!(KeepSet::from_json(&json!({})).unwrap(), KeepSet::default());
    }

    #[test]
    fn a_malformed_keep_file_names_the_accepted_fields() {
        for (bad, says) in [
            (json!(["a", "b"]), "must be a JSON object"),
            (json!({"keep": ["a"]}), "found keep"),
            (json!({"explicit": "a"}), "`explicit` must be a list"),
            (
                json!({"explicit": [1]}),
                "`explicit` must list action names",
            ),
            (
                json!({"auto_roots": ["a"]}),
                "`auto_roots` must be an object",
            ),
            (
                json!({"auto_roots": {"usage": ["a"]}}),
                "`auto_roots.usage` is not an accepted field",
            ),
            (
                json!({"auto_roots": {"protected": "a"}}),
                "`auto_roots.protected` must be a list",
            ),
        ] {
            let error = KeepSet::from_json(&bad).unwrap_err();
            assert!(error.contains(says), "{bad}: {error}");
            assert!(
                error.contains("`explicit`")
                    && error.contains("`auto_roots.{no_readers,usage_exports,protected}`"),
                "{bad}: {error}"
            );
        }
    }
}
