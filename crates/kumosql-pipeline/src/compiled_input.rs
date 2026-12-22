//! A compiled Dataform graph as the input of a project load.
//!
//! `dataform compile --json` (or an equivalent compile script) gives the exact SQL Dataform runs,
//! with every `${...}` and `includes/` helper already expanded. Given such a graph next to the
//! project folder ([`crate::LoadOptions::compiled_graph`]), the loader:
//!
//! * takes each action's **SQL, target, dependencies and declarations from the graph**
//!   ([`crate::load_compiled_graph_value`]);
//! * keeps the **project-relative `.sqlx` path** of the action (the raw file the same target was
//!   read from, or the graph's `fileName`), because that path is where reports point and where
//!   patches are written;
//! * keeps an action only the raw files define (the graph does not list it) as read from raw
//!   SQLX, and drops the raw diagnostics of the actions the graph covers (a masked `${...}` is
//!   no longer a gap once the graph holds its expansion).
//!
//! [`crate::Pipeline::input_resolution`] says how many actions came from each side.
//!
//! The graph never replaces the text a patch edits: a model keeps the path of its `.sqlx` file,
//! and writers read that file, so `${...}` expressions and `js` blocks stay byte for byte.
//! [`adopt_structure`] is the variant for callers that edit raw text (the project reducer): the
//! models keep their raw SQL and only gain the graph's dependencies and declarations.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::Value;

use crate::error::{PipelineError, Result};
use crate::loader::{load_compiled_graph_value, LoadOptions};
use crate::pipeline::Pipeline;
use crate::types::{decode_text, PipelineDiagnostic, Target};

/// Read and parse the JSON of a compiled graph file.
pub fn read_graph_file(path: &Path) -> Result<Value> {
    let bytes = kumosql_core::fs_paths::read(path).map_err(|e| {
        PipelineError::Load(format!(
            "compiled graph could not be read: {}",
            match e.kind() {
                std::io::ErrorKind::PermissionDenied => "permission denied",
                std::io::ErrorKind::NotFound => "file not found or a broken link",
                _ => "file could not be read",
            }
        ))
    })?;
    let text = decode_text(&bytes);
    let value: Value = serde_json::from_str(&text).map_err(|e| {
        PipelineError::Load(format!(
            "compiled graph is not valid JSON (line {})",
            e.line()
        ))
    })?;
    if !value.is_object() {
        return Err(PipelineError::Load(
            "compiled graph must be a JSON object".into(),
        ));
    }
    Ok(value)
}

/// `(target, is_declaration)` of every action of the graph, as the raw loader takes them to
/// resolve refs it cannot name from the files alone.
pub fn targets(graph: &Value) -> Vec<(Target, bool)> {
    let mut found = Vec::new();
    for (list, declaration) in [
        ("tables", false),
        ("assertions", false),
        ("operations", false),
        ("declarations", true),
    ] {
        for item in graph
            .get(list)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(target) = target_of(item.get("target")) {
                found.push((target, declaration));
            }
        }
    }
    found
}

fn target_of(raw: Option<&Value>) -> Option<Target> {
    let map = raw?.as_object()?;
    let part = |k: &str| map.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    Some(Target::new(part("database"), part("schema"), part("name")))
}

fn normalize(path: &str) -> String {
    path.replace('\\', "/")
}

/// The raw key of the action `target` names: the same lower-cased key, else the same dataset and
/// name when one side has no project, else the one defined in `path`.
fn raw_match(
    raw: &Pipeline,
    by_path: &BTreeMap<String, String>,
    target: &Target,
    path: Option<&str>,
) -> Option<String> {
    let wanted = target.canonical_key();
    if let Some((key, _)) = raw
        .models
        .iter()
        .find(|(_, m)| m.target.canonical_key() == wanted)
    {
        return Some(key.clone());
    }
    if let Some((key, _)) = raw.models.iter().find(|(_, m)| {
        (m.target.database.is_empty() || target.database.is_empty())
            && m.target.schema.eq_ignore_ascii_case(&target.schema)
            && m.target.name.eq_ignore_ascii_case(&target.name)
    }) {
        return Some(key.clone());
    }
    path.and_then(|p| by_path.get(&normalize(p)).cloned())
}

/// The pipeline `graph` describes, with the paths of `raw` (the project's files read the
/// ordinary way) and whatever only the files define.
pub(crate) fn overlay(raw: Pipeline, graph: &Value, options: &LoadOptions) -> Pipeline {
    let Ok(mut compiled) = load_compiled_graph_value(graph, options.source_schema.clone()) else {
        return raw;
    };
    let by_path: BTreeMap<String, String> = raw
        .models
        .iter()
        .filter_map(|(k, m)| m.path.as_ref().map(|p| (normalize(p), k.clone())))
        .collect();
    let mut covered_raw: BTreeSet<String> = BTreeSet::new();
    let mut covered_places: BTreeSet<String> = BTreeSet::new();
    for (key, model) in &mut compiled.models {
        let found = raw_match(&raw, &by_path, &model.target, model.path.as_deref());
        if let Some(raw_key) = found {
            if let Some(raw_model) = raw.models.get(&raw_key) {
                if let Some(path) = &raw_model.path {
                    model.path = Some(path.clone());
                }
                covered_places.insert(raw_key.clone());
                covered_raw.insert(raw_key);
            }
        }
        model.path = model.path.take().map(|path| normalize(&path));
        if let Some(path) = &model.path {
            covered_places.insert(path.clone());
        }
        covered_places.insert(key.clone());
    }
    // declarations: the raw file of the same table names where it is declared
    let raw_sources: BTreeMap<String, String> = raw
        .sources
        .iter()
        .map(|(k, t)| (t.canonical_key(), k.clone()))
        .collect();
    let mut covered_sources: BTreeSet<String> = BTreeSet::new();
    for (key, target) in &compiled.sources {
        covered_places.insert(key.clone());
        if let Some(raw_key) = raw_sources.get(&target.canonical_key()) {
            covered_sources.insert(raw_key.clone());
            covered_places.insert(raw_key.clone());
            if let Some(path) = raw.source_paths.get(raw_key) {
                compiled.source_paths.insert(key.clone(), path.clone());
            }
        }
        if let Some(path) = compiled.source_paths.get(key) {
            covered_places.insert(normalize(path));
        }
    }
    let mut keys: BTreeSet<String> = compiled.models.keys().cloned().collect();
    keys.extend(compiled.sources.keys().cloned());

    // what only the raw files define stays as read from them
    let from_graph = keys.len();
    let mut diagnostics: Vec<PipelineDiagnostic> = std::mem::take(&mut compiled.diagnostics);
    let mut raw = raw;
    for (key, model) in std::mem::take(&mut raw.models) {
        if !covered_raw.contains(&key) {
            compiled.models.entry(key).or_insert(model);
        }
    }
    for (key, target) in std::mem::take(&mut raw.sources) {
        if !covered_sources.contains(&key) && !compiled.models.contains_key(&key) {
            if let Some(path) = raw.source_paths.get(&key) {
                compiled
                    .source_paths
                    .entry(key.clone())
                    .or_insert(path.clone());
            }
            if let Some(keys) = raw.source_unique_keys.get(&key) {
                compiled
                    .source_unique_keys
                    .entry(key.clone())
                    .or_insert_with(|| keys.clone());
            }
            compiled.sources.entry(key).or_insert(target);
        }
    }
    for (table, docs) in std::mem::take(&mut raw.column_docs) {
        compiled.column_docs.entry(table).or_insert(docs);
    }
    for (table, sources) in std::mem::take(&mut raw.column_doc_sources) {
        compiled.column_doc_sources.entry(table).or_insert(sources);
    }
    for (table, unread) in std::mem::take(&mut raw.column_doc_unread) {
        compiled.column_doc_unread.entry(table).or_insert(unread);
    }
    for diagnostic in std::mem::take(&mut raw.diagnostics) {
        let gap_of_graph = matches!(
            diagnostic.code.as_str(),
            "compiled_graph_not_requested"
                | "compiled_graph_unavailable"
                | "js_declaration_dynamic"
        );
        let covered = !diagnostic.model.is_empty()
            && (covered_places.contains(&diagnostic.model)
                || covered_places.contains(&normalize(&diagnostic.model)));
        if !gap_of_graph && !covered {
            diagnostics.push(diagnostic);
        }
    }
    diagnostics.push(PipelineDiagnostic::new(
        "",
        "compiled_graph_read",
        format!("{from_graph} actions were resolved from the compiled graph"),
    ));
    compiled.diagnostics = diagnostics;
    for (default, raw_default) in [
        (&mut compiled.default_project, &raw.default_project),
        (&mut compiled.default_dataset, &raw.default_dataset),
        (
            &mut compiled.default_assertion_dataset,
            &raw.default_assertion_dataset,
        ),
        (&mut compiled.default_location, &raw.default_location),
    ] {
        if default.is_empty() {
            *default = raw_default.clone();
        }
    }
    compiled.vars = raw.vars;
    // the graph lists every action, so none of what the files hide stays unknown, but the files
    // are still what two snapshots are compared by
    compiled.input_digest = raw.input_digest;
    compiled.support_digest = raw.support_digest;
    compiled.reads_unlisted_files = raw.reads_unlisted_files;
    // what the folder scan found besides the actions: the generated files and the definitions a
    // later file of the same table replaced
    compiled.generated_files = raw.generated_files;
    compiled.replaced_definitions = raw.replaced_definitions;
    compiled.limits = options.limits.unwrap_or(compiled.limits);
    compiled.warehouse_schema = options.warehouse_schema.clone();
    for (table, columns) in raw.source_schema {
        compiled.source_schema.entry(table).or_insert(columns);
    }
    compiled.compiled_keys = keys;
    compiled.invalidate();
    compiled
}

/// Give `raw` what `graph` knows about the actions both list, without touching their text: every
/// table the graph shows an action reading (its `dependencyTargets` and the tables its SQL names)
/// joins the dependencies read from the files, and the graph's declarations become known sources.
/// For callers that edit the raw SQLX and must write it back unchanged where they do not edit
/// (the project reducer).
///
/// Returns the keys of `raw`'s models and sources that actions only the graph lists read (a
/// `.js` definition, say): no edit of the files covers those actions, so what they read has to
/// stay.
pub fn adopt_structure(
    raw: &mut Pipeline,
    graph: &Value,
    options: &LoadOptions,
) -> BTreeSet<String> {
    let mut outside = BTreeSet::new();
    let Ok(compiled) = load_compiled_graph_value(graph, options.source_schema.clone()) else {
        return outside;
    };
    let by_path: BTreeMap<String, String> = raw
        .models
        .iter()
        .filter_map(|(k, m)| m.path.as_ref().map(|p| (normalize(p), k.clone())))
        .collect();
    // graph key -> the raw model it is
    let of_raw: BTreeMap<&String, String> = compiled
        .models
        .iter()
        .filter_map(|(key, model)| {
            raw_match(raw, &by_path, &model.target, model.path.as_deref()).map(|r| (key, r))
        })
        .collect();
    let table_reads = compiled.table_reads();
    let mut found: BTreeMap<String, Vec<Target>> = BTreeMap::new();
    for (key, model) in &compiled.models {
        let mut names: BTreeSet<String> = table_reads.get(key).cloned().unwrap_or_default();
        names.extend(model.dependencies.iter().map(Target::key));
        let reads = names
            .iter()
            .flat_map(|name| raw_reads(raw, &compiled, &of_raw, name));
        let own = of_raw.get(key);
        // one `.sqlx` file is one action and its inline assertions; anything else that only
        // shares a file with a raw model survives an edit of that model
        let alone = own.is_none_or(|raw_key| {
            !model.path.as_deref().is_some_and(|p| p.ends_with(".sqlx"))
                && !raw.models[raw_key]
                    .target
                    .name
                    .eq_ignore_ascii_case(&model.target.name)
        });
        for (read, target) in reads {
            if alone {
                outside.insert(read.clone());
            }
            if let Some(raw_key) = own.filter(|own| **own != read) {
                found.entry(raw_key.clone()).or_default().push(target);
            }
        }
    }
    let mut adopted: BTreeSet<String> = of_raw.values().cloned().collect();
    // the graph holds the SQL and the reads of the actions it lists, and lists every action
    for raw_key in &adopted {
        if let Some(model) = raw.models.get_mut(raw_key) {
            model.unread.clear();
        }
    }
    raw.unread_definitions.clear();
    raw.unread_tables.clear();
    for (raw_key, targets) in found {
        if let Some(model) = raw.models.get_mut(&raw_key) {
            for target in targets {
                if !model.dependencies.iter().any(|d| d.key() == target.key()) {
                    model.dependencies.push(target);
                }
            }
        }
    }
    let known: BTreeSet<String> = raw
        .models
        .values()
        .map(|m| m.target.canonical_key())
        .chain(raw.sources.values().map(Target::canonical_key))
        .collect();
    for (key, target) in &compiled.sources {
        if known.contains(&target.canonical_key()) {
            if let Some((raw_key, _)) = raw
                .sources
                .iter()
                .find(|(_, t)| t.canonical_key() == target.canonical_key())
            {
                adopted.insert(raw_key.clone());
            }
            continue;
        }
        raw.sources.insert(key.clone(), target.clone());
        if let Some(path) = compiled.source_paths.get(key) {
            raw.source_paths.insert(key.clone(), path.clone());
        }
        adopted.insert(key.clone());
    }
    raw.compiled_keys.extend(adopted);
    raw.invalidate();
    outside
}

/// The models and sources of `raw` (key and target) that `name`, a table an action of the
/// compiled graph reads, may be. A graph compiled under another project or dataset names a model
/// differently from the files, so every table that fits is returned.
fn raw_reads(
    raw: &Pipeline,
    compiled: &Pipeline,
    of_raw: &BTreeMap<&String, String>,
    name: &str,
) -> Vec<(String, Target)> {
    let key = compiled.resolve(name).unwrap_or_else(|| name.to_string());
    let model = |key: &String| (key.clone(), raw.models[key].target.clone());
    if let Some(raw_key) = of_raw.get(&key) {
        return vec![model(raw_key)];
    }
    let target = compiled
        .models
        .get(&key)
        .map(|m| m.target.clone())
        .or_else(|| compiled.sources.get(&key).cloned());
    let Some(target) = target else {
        let Some(found) = raw.resolve(name) else {
            return Vec::new();
        };
        if raw.models.contains_key(&found) {
            return vec![model(&found)];
        }
        return raw
            .sources
            .get(&found)
            .map(|t| vec![(found.clone(), t.clone())])
            .unwrap_or_default();
    };
    let tables: Vec<(&String, &Target)> = raw
        .models
        .iter()
        .map(|(k, m)| (k, &m.target))
        .chain(raw.sources.iter())
        .collect();
    let fitting = |same: &dyn Fn(&Target) -> bool| -> Vec<(String, Target)> {
        tables
            .iter()
            .filter(|(_, t)| same(t))
            .map(|(k, t)| ((*k).clone(), (*t).clone()))
            .collect()
    };
    let exact = fitting(&|t| t.canonical_key() == target.canonical_key());
    if !exact.is_empty() {
        return exact;
    }
    fitting(&|t| {
        t.schema.eq_ignore_ascii_case(&target.schema) && t.name.eq_ignore_ascii_case(&target.name)
    })
}
