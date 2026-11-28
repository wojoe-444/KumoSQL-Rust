//! What is wrong with the repository itself, before any warehouse is asked.
//!
//! Mirrors `kumosql.project_checks`. Four checks that need only the loaded project:
//!
//! * `declared_and_built`: a name declared as a source that the project also builds as a model.
//!   Dataform rejects the duplicate, and the warehouse table may come from either definition.
//! * `disabled_read_by_enabled`: a `disabled: true` model that an enabled model reads. Dataform
//!   compiles a disabled action but never runs it, so its table may never have been built or be stale.
//! * `declared_in_several_datasets`: one table name declared in two or more datasets; a
//!   one-argument `ref("name")` to it is ambiguous.
//! * `defined_twice`: two files publish the same table (the loader kept the later one).
//!
//! What this cannot see is the warehouse: whether a table exists there, its partitioning or age.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::pipeline::Pipeline;

/// Examples shown per check.
pub const EXAMPLES: usize = 3;

/// Every check: code, what it means, how to fix it.
pub const CHECKS: &[(&str, &str, &str)] = &[
    (
        "declared_and_built",
        "name is declared as a source and also built as a model",
        "Keep one: delete the declaration if the project builds the table, or delete the model if something outside the project writes it.",
    ),
    (
        "disabled_read_by_enabled",
        "disabled model is read by an enabled model",
        "Enable the model (remove disabled: true), or stop reading it; until then readers see a table that may never have been built.",
    ),
    (
        "declared_in_several_datasets",
        "table name is declared in several datasets",
        "Refer to it with the dataset too, ref(\"dataset\", \"name\"); a one-argument ref(\"name\") is ambiguous.",
    ),
    (
        "defined_twice",
        "two files publish the same table",
        "Give one of the files another name or schema; only one definition is kept.",
    ),
];

/// One finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub check: String,
    /// The table it is about (a project key), or `""` when it is about a name.
    pub table: String,
    /// One example line.
    pub line: String,
    /// Other tables it concerns (readers of a disabled model, keys of a declaration).
    pub related: Vec<String>,
}

/// The last two parts of a key.
pub fn short(key: &str) -> String {
    let parts: Vec<&str> = key.split('.').collect();
    parts[parts.len().saturating_sub(2)..].join(".")
}

fn clip(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.to_string()
    } else {
        format!(
            "{}...",
            text.chars()
                .take(limit.saturating_sub(3))
                .collect::<String>()
        )
    }
}

/// Every static finding of the project, in a fixed order.
pub fn findings(pipeline: &Pipeline) -> Vec<Finding> {
    let mut found = Vec::new();
    for key in pipeline.sources.keys() {
        if let Some(model) = pipeline.models.get(key) {
            if model.builds_a_table() {
                let place = model
                    .path
                    .as_ref()
                    .map(|p| format!(" ({p})"))
                    .unwrap_or_default();
                found.push(Finding {
                    check: "declared_and_built".into(),
                    table: key.clone(),
                    line: format!(
                        "{} is declared as a source and built as a {}{place}",
                        short(key),
                        model.kind
                    ),
                    related: Vec::new(),
                });
            }
        }
    }
    let downstream = pipeline.downstream();
    for (key, model) in &pipeline.models {
        if !model.disabled || !model.builds_a_table() {
            continue;
        }
        let readers: Vec<String> = downstream
            .get(key)
            .into_iter()
            .flatten()
            .filter(|r| *r != key && pipeline.models.get(*r).is_some_and(|m| !m.disabled))
            .cloned()
            .collect();
        if readers.is_empty() {
            continue;
        }
        let mut names = readers
            .iter()
            .take(EXAMPLES)
            .map(|r| short(r))
            .collect::<Vec<_>>()
            .join(", ");
        if readers.len() > EXAMPLES {
            names.push_str(", ...");
        }
        found.push(Finding {
            check: "disabled_read_by_enabled".into(),
            table: key.clone(),
            line: format!(
                "{} is disabled and read by {} enabled: {names}",
                short(key),
                readers.len()
            ),
            related: readers,
        });
    }
    let mut by_name: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (key, target) in &pipeline.sources {
        by_name
            .entry(target.name.clone())
            .or_default()
            .push(key.clone());
    }
    for (name, keys) in &by_name {
        if keys.len() < 2 || name.is_empty() {
            continue;
        }
        let mut keys = keys.clone();
        keys.sort();
        let datasets: std::collections::BTreeSet<String> = keys
            .iter()
            .filter_map(|k| {
                let parts: Vec<&str> = k.split('.').collect();
                (parts.len() >= 2).then(|| parts[parts.len() - 2].to_string())
            })
            .collect();
        let shown = clip(&datasets.into_iter().collect::<Vec<_>>().join(", "), 80);
        found.push(Finding {
            check: "declared_in_several_datasets".into(),
            table: String::new(),
            line: format!("{name} is declared in {} places ({shown})", keys.len()),
            related: keys,
        });
    }
    for item in &pipeline.diagnostics {
        if item.code == "duplicate_model" {
            found.push(Finding {
                check: "defined_twice".into(),
                table: String::new(),
                line: clip(&format!("{} {}", item.model, item.message), 150),
                related: Vec::new(),
            });
        }
    }
    found
}

/// One check's summary row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckSummary {
    pub check: String,
    pub count: usize,
    pub what: String,
    pub examples: Vec<String>,
    pub fix: String,
}

/// Counts per check with examples and the fix (only checks with findings, or only `wanted`).
pub fn summarize_checks(pipeline: &Pipeline, wanted: Option<&str>) -> Vec<CheckSummary> {
    let items = findings(pipeline);
    CHECKS
        .iter()
        .filter(|(code, _, _)| wanted.map_or(true, |w| w == *code))
        .filter_map(|(code, what, fix)| {
            let about: Vec<&Finding> = items.iter().filter(|i| i.check == *code).collect();
            if about.is_empty() {
                return None;
            }
            let limit = if wanted.is_some() { 20 } else { EXAMPLES };
            Some(CheckSummary {
                check: code.to_string(),
                count: about.len(),
                what: what.to_string(),
                examples: about
                    .iter()
                    .take(limit)
                    .map(|i| clip(&i.line, 150))
                    .collect(),
                fix: fix.to_string(),
            })
        })
        .collect()
}

/// What the checks say about one table, one phrase each.
pub fn table_notes(pipeline: &Pipeline, key: &str) -> Vec<String> {
    let mut notes = Vec::new();
    for item in findings(pipeline) {
        match item.check.as_str() {
            "declared_and_built" if item.table == key => notes.push(
                "declared as a source and also built as a model: Dataform rejects the duplicate name, and the warehouse table may come from either"
                    .to_string(),
            ),
            "disabled_read_by_enabled" if item.table == key => notes.push(format!(
                "disabled (disabled: true), so Dataform never runs it, yet {} enabled model{} read it: the table may never have been built or may be stale",
                item.related.len(),
                if item.related.len() == 1 { "" } else { "s" }
            )),
            "disabled_read_by_enabled" if item.related.iter().any(|r| r == key) => notes.push(format!(
                "reads the disabled model {}, which Dataform never runs: its table may be missing or stale",
                short(&item.table)
            )),
            "declared_in_several_datasets" if item.related.iter().any(|r| r == key) => notes.push(format!(
                "{} is declared in {} datasets: a one-argument ref() to it is ambiguous",
                key.rsplit('.').next().unwrap_or(key),
                item.related.len()
            )),
            _ => {}
        }
    }
    notes
}
