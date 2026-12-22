//! One record per Dataform action: what it is, where it is written, what it reads and what it
//! asserts.
//!
//! [`action_records`] lists every action of a loaded [`Pipeline`] (tables, views, incremental
//! tables, assertions, operations and declarations) with its table, file, tags, the tables its
//! `${ref()}` calls and config `dependencies` name, and its `assertions` block:
//!
//! ```text
//! config {
//!   type: "table", schema: "marts", tags: ["daily"],
//!   assertions: { uniqueKey: ["order_id"], nonNull: ["order_id"], rowConditions: ["amount >= 0"] }
//! }
//! SELECT * FROM ${ref("stg_orders")} JOIN ${ref("missing_table")} USING (id)
//! ```
//!
//! gives `refs: [{schema: "staging", name: "stg_orders", ...}]`, `unresolved_refs:
//! ["missing_table"]` and `assertions: {unique_key: [["order_id"]], non_null: ["order_id"],
//! row_conditions: ["amount >= 0"]}`. A ref that names no action or declaration of the project is
//! never dropped: it is listed in `unresolved_refs`, spelled as the project wrote it (the default
//! dataset and project left out).
//!
//! What the loader could not read (a file, a config block, a computed ref or assertion) is listed
//! in [`ActionsReport::unknown`], never skipped silently. Records are ordered by schema, name and
//! file; every list inside a record is sorted. Nothing is fetched or written.
//!
//! ```no_run
//! use std::path::Path;
//! let report = kumosql_pipeline::actions::load_actions(Path::new("my_dataform_project")).unwrap();
//! for action in &report.actions {
//!     println!("{}.{} ({}) reads {} tables", action.schema, action.name, action.kind, action.refs.len());
//! }
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::generated_files::GeneratedFile;
use crate::loader::{load_sqlx_project_with, LoadOptions};
use crate::pipeline::Pipeline;
use crate::schema_file::SchemaFile;
use crate::types::{is_asset_failure, InputResolution, ModelKind, Target};

/// Diagnostic codes besides the asset failures that mean part of a file or config was not read.
const READ_GAPS: &[&str] = &[
    "config_unreadable",
    "invalid_config",
    "js_declaration_dynamic",
    "compiled_graph_not_requested",
    "compiled_graph_unavailable",
    "compilation_error",
    "include_helper_unevaluated",
    crate::loader::ACTIONS_YAML,
];

/// Every action of a project and what could not be read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionsReport {
    /// Ordered by schema, name and file.
    pub actions: Vec<ActionRecord>,
    /// Files, configs and refs that could not be read, ordered by file.
    pub unknown: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph and how many from raw files.
    #[serde(default)]
    pub resolution: InputResolution,
    /// The files the generated-file marker matched, with the spec each names, the action each
    /// defines and why a file is not a live, configured action (see [`crate::generated_files`]).
    /// Left out when no file is marked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub generated_files: Vec<GeneratedFile>,
}

/// One Dataform action.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionRecord {
    /// The table name the action writes (or declares).
    pub name: String,
    /// The dataset.
    pub schema: String,
    /// The project; empty when the project sets none.
    pub database: String,
    /// `table`, `view`, `incremental`, `assertion`, `operations`, `declaration`,
    /// `materialized_view`, `test`, `sql` (a plain `.sql` file) or `unknown` (a computed type).
    #[serde(rename = "type")]
    pub kind: String,
    /// The project-relative file, forward slashes; `None` for an action no file defines (a
    /// declaration of a compiled graph without `fileName`).
    pub file: Option<String>,
    /// Sorted.
    pub tags: Vec<String>,
    /// `disabled: true`.
    pub disabled: bool,
    /// Tables of the project this action reads through `${ref()}` or config `dependencies`,
    /// sorted and without repeats.
    pub refs: Vec<ActionRef>,
    /// Refs that name no action or declaration of the project, as written (the default dataset
    /// and project left out), sorted.
    pub unresolved_refs: Vec<String>,
    pub assertions: ActionAssertions,
}

/// A table an action reads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ActionRef {
    pub database: String,
    pub schema: String,
    pub name: String,
}

/// The `assertions` block of an action's config.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionAssertions {
    /// `uniqueKey` and each of `uniqueKeys`, each a list of columns. For a declaration, the keys
    /// its config states (top-level `uniqueKey` included).
    pub unique_key: Vec<Vec<String>>,
    /// `nonNull` columns, sorted.
    pub non_null: Vec<String>,
    /// `rowConditions` as written, in config order.
    pub row_conditions: Vec<String>,
}

/// Something about the project that could not be read.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ActionUnknown {
    /// The project-relative file it is about; empty for the project as a whole.
    pub file: String,
    /// The loader's diagnostic code (`sqlx_parse_error`, `read_error`, `unsupported_ref`, ...).
    pub code: String,
    /// What could not be read and what that means. Never quotes file contents.
    pub reason: String,
}

/// The actions of the Dataform project folder at `project_dir`, loaded with default offline
/// options (no compiled graph, no source schema).
pub fn load_actions(project_dir: &Path) -> Result<ActionsReport> {
    let pipeline = load_sqlx_project_with(project_dir, &LoadOptions::default())?;
    Ok(action_records(&pipeline))
}

/// Extract action records from a SQL string or multi-statement script (with optional schema).
pub fn action_records_sql(sql: &str, schema: Option<&SchemaFile>) -> ActionsReport {
    let pipeline = Pipeline::from_sql_with_schema(sql, schema);
    action_records(&pipeline)
}

/// One record per action of `pipeline`, and what its loader could not read.
pub fn action_records(pipeline: &Pipeline) -> ActionsReport {
    let known: BTreeSet<String> = pipeline
        .models
        .values()
        .map(|m| m.target.canonical_key())
        .chain(pipeline.sources.values().map(Target::canonical_key))
        .collect();
    let mut actions = Vec::new();
    for model in pipeline.models.values() {
        let mut refs = BTreeSet::new();
        let mut unresolved = BTreeSet::new();
        for dependency in &model.dependencies {
            if known.contains(&dependency.canonical_key()) {
                refs.insert(action_ref(dependency));
            } else {
                unresolved.insert(as_written(dependency, pipeline));
            }
        }
        let mut tags = model.tags.clone();
        tags.sort();
        tags.dedup();
        let mut non_null = model.non_null.clone();
        non_null.sort();
        non_null.dedup();
        actions.push(ActionRecord {
            name: model.target.name.clone(),
            schema: model.target.schema.clone(),
            database: model.target.database.clone(),
            kind: model.kind.as_str().to_string(),
            file: model.path.clone(),
            tags,
            disabled: model.disabled,
            refs: refs.into_iter().collect(),
            unresolved_refs: unresolved.into_iter().collect(),
            assertions: ActionAssertions {
                unique_key: model.assertion_unique_keys.clone(),
                non_null,
                row_conditions: model.row_conditions.clone(),
            },
        });
    }
    for (key, target) in &pipeline.sources {
        actions.push(ActionRecord {
            name: target.name.clone(),
            schema: target.schema.clone(),
            database: target.database.clone(),
            kind: ModelKind::Declaration.as_str().to_string(),
            file: pipeline.source_paths.get(key).cloned(),
            assertions: ActionAssertions {
                unique_key: pipeline
                    .source_unique_keys
                    .get(key)
                    .cloned()
                    .unwrap_or_default(),
                ..ActionAssertions::default()
            },
            ..ActionRecord::default()
        });
    }
    actions.sort_by(|a, b| {
        (&a.schema, &a.name, &a.file, &a.database, &a.kind).cmp(&(
            &b.schema,
            &b.name,
            &b.file,
            &b.database,
            &b.kind,
        ))
    });
    ActionsReport {
        actions,
        unknown: unknown_of(pipeline),
        resolution: pipeline.input_resolution(),
        generated_files: pipeline.generated_files.clone(),
    }
}

/// What the loader of `pipeline` could not read: unreadable files and folders, config blocks
/// that could not be read, computed assertions. The same list as [`ActionsReport::unknown`], for
/// callers that load a project for another report and must still say what was not read.
pub fn read_gaps(pipeline: &Pipeline) -> Vec<ActionUnknown> {
    unknown_of(pipeline)
}

fn action_ref(target: &Target) -> ActionRef {
    ActionRef {
        database: target.database.clone(),
        schema: target.schema.clone(),
        name: target.name.clone(),
    }
}

/// A ref as the project spelled it: the name, with the dataset (and project) only when they are
/// not the defaults a bare `ref("name")` falls back to.
fn as_written(target: &Target, pipeline: &Pipeline) -> String {
    let database = (!target.database.is_empty() && target.database != pipeline.default_project)
        .then_some(target.database.as_str());
    let schema = (!target.schema.is_empty()
        && (target.schema != pipeline.default_dataset || database.is_some()))
    .then_some(target.schema.as_str());
    [database, schema, Some(target.name.as_str())]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(".")
}

/// The file a diagnostic's asset names: a model or declaration key becomes its file.
fn file_of(asset: &str, pipeline: &Pipeline) -> String {
    if let Some(path) = pipeline.models.get(asset).and_then(|m| m.path.clone()) {
        return path;
    }
    if let Some(path) = pipeline.source_paths.get(asset) {
        return path.clone();
    }
    asset.replace('\\', "/")
}

fn unknown_of(pipeline: &Pipeline) -> Vec<ActionUnknown> {
    let mut found: BTreeSet<ActionUnknown> = BTreeSet::new();
    for diagnostic in &pipeline.diagnostics {
        if !(is_asset_failure(&diagnostic.code) || READ_GAPS.contains(&diagnostic.code.as_str())) {
            continue;
        }
        found.insert(ActionUnknown {
            file: file_of(&diagnostic.model, pipeline),
            code: diagnostic.code.clone(),
            reason: diagnostic.message.clone(),
        });
    }
    let mut computed: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for model in pipeline.models.values() {
        for key in &model.config_reads_unread {
            if key == "assertions" || key.starts_with("assertions.") {
                computed
                    .entry(model.path.clone().unwrap_or_else(|| model.key()))
                    .or_default()
                    .push(key.clone());
            }
        }
    }
    for (file, mut keys) in computed {
        keys.sort();
        keys.dedup();
        found.insert(ActionUnknown {
            file,
            code: "computed_assertions".into(),
            reason: format!(
                "the config's {} {} computed, so the assertions listed for it may be incomplete",
                keys.join(", "),
                if keys.len() == 1 { "is" } else { "are" }
            ),
        });
    }
    found.into_iter().collect()
}
