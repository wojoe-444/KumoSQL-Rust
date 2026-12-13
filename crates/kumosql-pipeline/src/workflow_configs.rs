//! Dataform project settings and production schedules.
//!
//! * [`ProjectSettings`]: what `workflow_settings.yaml` (Dataform 3) or `dataform.json` (older
//!   projects) say about defaults (`defaultProject`/`defaultDatabase`, `defaultDataset`/
//!   `defaultSchema`, `defaultAssertionDataset`/`assertionSchema`, `defaultLocation`), naming
//!   (`projectSuffix`, `datasetSuffix`, `namePrefix`) and `vars`.
//! * [`WorkflowConfig`] and [`ReleaseConfig`]: the schedules Dataform runs in production, read from
//!   the Dataform API's JSON (`workflowConfigs`, `releaseConfigs`) or the same shape in YAML/JSON
//!   files. [`scheduled_models`] works out which models each active production schedule runs
//!   (by tag, by name, with dependencies and dependents).
//! * [`resolve_schedules`]: the same, with each schedule's release configuration applied: its
//!   compilation overrides rename the targets a schedule's `includedTargets` name, and every case
//!   that cannot be resolved (another repository, a missing or ambiguous release, a target that
//!   matches several models, a computed name) is reported rather than guessed.
//!
//! # Disabled actions
//!
//! An action with `disabled: true` is compiled but not run, so neither [`scheduled_models`] nor
//! [`resolve_schedules`] lists it, whether a schedule selects everything, names it, tags it or
//! reaches it through dependencies. Expansion still passes *through* a disabled action, as
//! Dataform's dependency graph keeps disabled actions: with dependencies included, a schedule
//! that selects `c`, where `c` reads disabled `b` and `b` reads `a`, runs `a` and `c`. A
//! `disabled` value that is computed is read as enabled; [`resolve_schedules`] lists such models
//! in [`WorkflowResolution::disabled_unknown`].
//!
//! Mirrors `kumosql.workflow_configs` and the settings reading of `kumosql.pipeline_loading`.
//! Nothing here contacts Dataform: fetching the API JSON is the caller's job.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{PipelineError, Result};
use crate::pipeline::Pipeline;
use crate::types::{DisabledState, Model, ModelKind, Target};

/// Project-wide Dataform settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSettings {
    pub default_project: String,
    pub default_dataset: String,
    /// Where assertions without a `schema` land (empty: the default dataset).
    pub default_assertion_dataset: String,
    pub default_location: String,
    pub project_suffix: String,
    pub dataset_suffix: String,
    pub name_prefix: String,
    /// Plain-string `vars`.
    pub vars: BTreeMap<String, String>,
    pub dataform_core_version: String,
}

impl ProjectSettings {
    /// The dataset an action of `kind` lands in when its config names none.
    pub fn dataset_for(&self, assertion: bool) -> &str {
        if assertion && !self.default_assertion_dataset.is_empty() {
            &self.default_assertion_dataset
        } else {
            &self.default_dataset
        }
    }

    /// The target Dataform compiles an action to: suffixes on project and dataset, prefix on name.
    /// A placeholder part (`{module:expr}`) is not suffixed.
    pub fn apply_naming(&self, target: &Target) -> Target {
        let placeholder = |s: &str| s.starts_with('{') && s.ends_with('}');
        let database = if !target.database.is_empty()
            && !self.project_suffix.is_empty()
            && !placeholder(&target.database)
        {
            format!("{}_{}", target.database, self.project_suffix)
        } else {
            target.database.clone()
        };
        let schema = if !target.schema.is_empty()
            && !self.dataset_suffix.is_empty()
            && !placeholder(&target.schema)
        {
            format!("{}_{}", target.schema, self.dataset_suffix)
        } else {
            target.schema.clone()
        };
        let name = if !target.name.is_empty() && !self.name_prefix.is_empty() {
            format!("{}_{}", self.name_prefix, target.name)
        } else {
            target.name.clone()
        };
        Target::new(database, schema, name)
    }
}

fn yaml_string(value: Option<&serde_yaml::Value>) -> Option<String> {
    match value? {
        serde_yaml::Value::String(s) => Some(s.clone()),
        serde_yaml::Value::Number(n) => Some(n.to_string()),
        serde_yaml::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Read `workflow_settings.yaml`.
pub fn parse_workflow_settings(text: &str) -> Result<ProjectSettings> {
    let text = text.trim_start_matches('\u{feff}');
    if text.trim().is_empty() {
        return Ok(ProjectSettings::default());
    }
    let value: serde_yaml::Value = serde_yaml::from_str(text)?;
    let serde_yaml::Value::Mapping(map) = value else {
        return Err(PipelineError::Load(
            "workflow_settings.yaml is not a mapping".into(),
        ));
    };
    let get = |keys: &[&str]| -> String {
        keys.iter()
            .find_map(|k| yaml_string(map.get(serde_yaml::Value::String((*k).to_string()))))
            .unwrap_or_default()
    };
    let mut vars = BTreeMap::new();
    if let Some(serde_yaml::Value::Mapping(raw)) = map.get(serde_yaml::Value::String("vars".into()))
    {
        for (k, v) in raw {
            if let (Some(k), Some(v)) = (k.as_str(), yaml_string(Some(v))) {
                vars.insert(k.to_string(), v);
            }
        }
    }
    Ok(ProjectSettings {
        default_project: get(&["defaultProject", "defaultDatabase"]),
        default_dataset: get(&["defaultDataset", "defaultSchema"]),
        default_assertion_dataset: get(&["defaultAssertionDataset", "assertionSchema"]),
        default_location: get(&["defaultLocation"]),
        project_suffix: get(&["projectSuffix", "databaseSuffix"]),
        dataset_suffix: get(&["datasetSuffix", "schemaSuffix"]),
        name_prefix: get(&["namePrefix", "tablePrefix"]),
        vars,
        dataform_core_version: get(&["dataformCoreVersion"]),
    })
}

/// Read a legacy `dataform.json`.
pub fn parse_dataform_json(text: &str) -> Result<ProjectSettings> {
    let value: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|_| PipelineError::Load("dataform.json is not valid JSON".into()))?;
    let Some(map) = value.as_object() else {
        return Err(PipelineError::Load("dataform.json is not an object".into()));
    };
    let get = |keys: &[&str]| -> String {
        keys.iter()
            .find_map(|k| map.get(*k).and_then(Value::as_str).map(str::to_string))
            .unwrap_or_default()
    };
    let vars = map
        .get("vars")
        .and_then(Value::as_object)
        .map(|v| {
            v.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default();
    Ok(ProjectSettings {
        default_project: get(&["defaultDatabase", "defaultProject"]),
        default_dataset: get(&["defaultSchema", "defaultDataset"]),
        default_assertion_dataset: get(&["assertionSchema", "defaultAssertionDataset"]),
        default_location: get(&["defaultLocation"]),
        project_suffix: get(&["databaseSuffix", "projectSuffix"]),
        dataset_suffix: get(&["schemaSuffix", "datasetSuffix"]),
        name_prefix: get(&["tablePrefix", "namePrefix"]),
        vars,
        dataform_core_version: get(&["dataformCoreVersion"]),
    })
}

// ------------------------------------------------------------------------ schedules

/// The last part of a resource name (`projects/p/locations/l/repositories/r` -> `r`).
pub fn short(resource: &str) -> String {
    resource
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string()
}

/// One workflow configuration: what a schedule runs and when.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowConfig {
    pub repo: String,
    pub name: String,
    pub tags: Vec<String>,
    /// `database.schema.name` of each included target.
    pub targets: Vec<String>,
    pub include_dependencies: bool,
    pub include_dependents: bool,
    pub cron: Option<String>,
    pub time_zone: Option<String>,
    pub disabled: bool,
    pub release_config: Option<String>,
    /// A cron schedule, not disabled, running the `production` release.
    pub active_production: bool,
    pub updated: Option<String>,
}

fn str_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn first<'v>(map: &'v serde_json::Map<String, Value>, keys: &[&str]) -> Option<&'v Value> {
    keys.iter().find_map(|k| map.get(*k))
}

/// Workflow configurations from the Dataform API's `workflowConfigs` list (or a bare list, in
/// camelCase or snake_case). `repo` names the repository the rows belong to.
pub fn parse_workflow_configs(
    value: &Value,
    repo: &str,
    production_release: &str,
) -> Vec<WorkflowConfig> {
    let items = value
        .get("workflowConfigs")
        .or_else(|| value.get("workflow_configs"))
        .unwrap_or(value);
    let mut rows: Vec<WorkflowConfig> = items
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .map(|config| {
            let empty = serde_json::Map::new();
            let invocation = first(config, &["invocationConfig", "invocation_config"])
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let targets = first(invocation, &["includedTargets", "included_targets"])
                .and_then(Value::as_array)
                .map(|ts| {
                    ts.iter()
                        .filter_map(|t| match t {
                            Value::String(s) => Some(s.clone()),
                            Value::Object(o) => {
                                let parts: Vec<&str> = ["database", "schema", "name"]
                                    .iter()
                                    .filter_map(|k| o.get(*k).and_then(Value::as_str))
                                    .filter(|s| !s.is_empty())
                                    .collect();
                                (!parts.is_empty()).then(|| parts.join("."))
                            }
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            let cron = first(config, &["cronSchedule", "cron_schedule", "cron"])
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let disabled = first(config, &["disabled"])
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let release = first(config, &["releaseConfig", "release_config"])
                .and_then(Value::as_str)
                .map(short)
                .filter(|s| !s.is_empty());
            let flag = |keys: &[&str]| {
                first(invocation, keys)
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            };
            WorkflowConfig {
                repo: short(repo),
                name: first(config, &["name"])
                    .and_then(Value::as_str)
                    .map(short)
                    .unwrap_or_default(),
                tags: str_list(first(invocation, &["includedTags", "included_tags"])),
                targets,
                include_dependencies: flag(&[
                    "transitiveDependenciesIncluded",
                    "transitive_dependencies_included",
                ]),
                include_dependents: flag(&[
                    "transitiveDependentsIncluded",
                    "transitive_dependents_included",
                ]),
                active_production: cron.is_some()
                    && !disabled
                    && release.as_deref() == Some(production_release),
                cron,
                time_zone: first(config, &["timeZone", "time_zone"])
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                disabled,
                release_config: release,
                updated: first(config, &["updateTime", "update_time"])
                    .and_then(Value::as_str)
                    .map(str::to_string),
            }
        })
        .collect();
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    rows
}

/// A release configuration: which commit is compiled, how often, with which settings.
///
/// The `codeCompilationConfig` overrides replace the project's settings when the release is
/// compiled: `defaultDatabase`, `defaultSchema` and `assertionSchema` stand for actions whose
/// config names none, and `databaseSuffix`, `schemaSuffix` and `tablePrefix` replace the
/// project's naming settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseConfig {
    pub name: String,
    /// The repository, from a full resource name
    /// (`projects/p/locations/l/repositories/r/releaseConfigs/production`) or given to
    /// [`parse_release_configs_in`]; empty when not known.
    #[serde(default)]
    pub repo: String,
    pub git_commitish: Option<String>,
    pub cron: Option<String>,
    pub time_zone: Option<String>,
    pub disabled: bool,
    pub default_database: Option<String>,
    pub default_schema: Option<String>,
    #[serde(default)]
    pub default_location: Option<String>,
    #[serde(default)]
    pub assertion_schema: Option<String>,
    #[serde(default)]
    pub database_suffix: Option<String>,
    pub schema_suffix: Option<String>,
    pub table_prefix: Option<String>,
    pub vars: BTreeMap<String, String>,
    /// `codeCompilationConfig` keys this crate does not apply (for example
    /// `builtinAssertionNamePrefix`), by name only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsupported_settings: Vec<String>,
}

impl ReleaseConfig {
    /// Whether any override changes the tables actions write to.
    pub fn renames_targets(&self) -> bool {
        self.default_database.is_some()
            || self.default_schema.is_some()
            || self.assertion_schema.is_some()
            || self.database_suffix.is_some()
            || self.schema_suffix.is_some()
            || self.table_prefix.is_some()
    }
}

/// The `repositories/<r>` part of a resource name, if any.
fn repository_of(resource: &str) -> Option<String> {
    let parts: Vec<&str> = resource.split('/').collect();
    parts
        .iter()
        .position(|p| *p == "repositories")
        .and_then(|i| parts.get(i + 1))
        .filter(|r| !r.is_empty())
        .map(|r| r.to_string())
}

/// The compilation keys [`ReleaseConfig`] reads (camelCase and snake_case).
const COMPILATION_KEYS: &[&str] = &[
    "defaultDatabase",
    "default_database",
    "defaultSchema",
    "default_schema",
    "defaultLocation",
    "default_location",
    "assertionSchema",
    "assertion_schema",
    "databaseSuffix",
    "database_suffix",
    "schemaSuffix",
    "schema_suffix",
    "tablePrefix",
    "table_prefix",
    "vars",
];

/// [`parse_release_configs`] for one repository: a release whose name does not say its
/// repository belongs to `repo`.
pub fn parse_release_configs_in(value: &Value, repo: &str) -> Vec<ReleaseConfig> {
    let mut releases = parse_release_configs(value);
    for release in &mut releases {
        if release.repo.is_empty() {
            release.repo = short(repo);
        }
    }
    releases
}

/// Release configurations from the API's `releaseConfigs` list (or a bare list).
pub fn parse_release_configs(value: &Value) -> Vec<ReleaseConfig> {
    let items = value
        .get("releaseConfigs")
        .or_else(|| value.get("release_configs"))
        .unwrap_or(value);
    items
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .map(|config| {
            let empty = serde_json::Map::new();
            let compile = first(
                config,
                &["codeCompilationConfig", "code_compilation_config"],
            )
            .and_then(Value::as_object)
            .unwrap_or(&empty);
            let text = |m: &serde_json::Map<String, Value>, keys: &[&str]| {
                first(m, keys)
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .filter(|s| !s.is_empty())
            };
            let full_name = text(config, &["name"]).unwrap_or_default();
            let mut unsupported: Vec<String> = compile
                .iter()
                .filter(|(k, v)| !COMPILATION_KEYS.contains(&k.as_str()) && !v.is_null())
                .map(|(k, _)| k.clone())
                .collect();
            if first(compile, &["vars"])
                .and_then(Value::as_object)
                .is_some_and(|v| v.values().any(|v| !v.is_string()))
            {
                unsupported.push("vars (values that are not text)".into());
            }
            ReleaseConfig {
                name: short(&full_name),
                repo: repository_of(&full_name).unwrap_or_default(),
                default_location: text(compile, &["defaultLocation", "default_location"]),
                assertion_schema: text(compile, &["assertionSchema", "assertion_schema"]),
                database_suffix: text(compile, &["databaseSuffix", "database_suffix"]),
                unsupported_settings: unsupported,
                git_commitish: text(config, &["gitCommitish", "git_commitish"]),
                cron: text(config, &["cronSchedule", "cron_schedule"]),
                time_zone: text(config, &["timeZone", "time_zone"]),
                disabled: first(config, &["disabled"])
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                default_database: text(compile, &["defaultDatabase", "default_database"]),
                default_schema: text(compile, &["defaultSchema", "default_schema"]),
                schema_suffix: text(compile, &["schemaSuffix", "schema_suffix"]),
                table_prefix: text(compile, &["tablePrefix", "table_prefix"]),
                vars: first(compile, &["vars"])
                    .and_then(Value::as_object)
                    .map(|v| {
                        v.iter()
                            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                            .collect()
                    })
                    .unwrap_or_default(),
            }
        })
        .collect()
}

/// Workflow or release configurations written in a YAML or JSON file.
pub fn parse_schedule_file(text: &str, yaml: bool) -> Result<Value> {
    if yaml {
        let value: serde_yaml::Value = serde_yaml::from_str(text)?;
        serde_json::to_value(value).map_err(PipelineError::Json)
    } else {
        Ok(serde_json::from_str(text)?)
    }
}

fn key_matches(model_key: &str, target: &str) -> bool {
    let mine: Vec<String> = model_key
        .to_lowercase()
        .split('.')
        .map(str::to_string)
        .collect();
    let wanted: Vec<String> = target
        .to_lowercase()
        .split('.')
        .map(str::to_string)
        .collect();
    if wanted.len() < 2 || mine.len() < 2 {
        return mine == wanted;
    }
    if mine[mine.len() - 2..] != wanted[wanted.len() - 2..] {
        return false;
    }
    mine.len() < 3 || wanted.len() < 3 || mine[0] == wanted[0]
}

/// One schedule that runs a model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleEntry {
    pub config: String,
    pub repo: String,
    pub cron: Option<String>,
    pub time_zone: Option<String>,
}

impl ScheduleEntry {
    fn of(row: &WorkflowConfig) -> Self {
        ScheduleEntry {
            config: row.name.clone(),
            repo: row.repo.clone(),
            cron: row.cron.clone(),
            time_zone: row.time_zone.clone(),
        }
    }
}

/// The models a schedule selects directly by tag (`None` when it selects everything).
fn tagged<'p>(pipeline: &'p Pipeline, row: &WorkflowConfig) -> Option<BTreeSet<&'p String>> {
    if row.tags.is_empty() && row.targets.is_empty() {
        return None;
    }
    let tags: BTreeSet<&str> = row.tags.iter().map(String::as_str).collect();
    Some(
        pipeline
            .models
            .iter()
            .filter(|(_, model)| model.tags.iter().any(|t| tags.contains(t.as_str())))
            .map(|(k, _)| k)
            .collect(),
    )
}

/// `seeds` grown upstream and/or downstream as the row's flags say, through disabled actions
/// too, then split into what runs and the disabled actions left out.
fn expand(
    pipeline: &Pipeline,
    row: &WorkflowConfig,
    mut chosen: BTreeSet<String>,
) -> (Vec<String>, Vec<String>) {
    let upstream = pipeline.upstream();
    let downstream = pipeline.downstream();
    for (flag, edges) in [
        (row.include_dependencies, upstream),
        (row.include_dependents, &downstream),
    ] {
        if !flag {
            continue;
        }
        let mut stack: Vec<String> = chosen.iter().cloned().collect();
        while let Some(node) = stack.pop() {
            for next in edges.get(&node).into_iter().flatten() {
                if pipeline.models.contains_key(next) && chosen.insert(next.clone()) {
                    stack.push(next.clone());
                }
            }
        }
    }
    chosen
        .into_iter()
        .partition(|key| !pipeline.models.get(key).is_some_and(|m| m.disabled))
}

/// Map each model to the active production schedules that run it: the models carrying one of a
/// schedule's tags and those it names (every model when it selects nothing), then everything
/// upstream and/or downstream of them when its dependency flags say so. Disabled actions are
/// left out but expansion passes through them (see the [module docs](self#disabled-actions)).
///
/// Targets are matched against the models' keys as loaded, whatever release the schedule
/// compiles; [`resolve_schedules`] applies the release's overrides and reports what it cannot
/// resolve.
pub fn scheduled_models(
    pipeline: &Pipeline,
    rows: &[WorkflowConfig],
) -> BTreeMap<String, Vec<ScheduleEntry>> {
    let mut result: BTreeMap<String, Vec<ScheduleEntry>> = BTreeMap::new();
    for row in rows.iter().filter(|r| r.active_production) {
        let chosen: BTreeSet<String> = match tagged(pipeline, row) {
            None => pipeline.models.keys().cloned().collect(),
            Some(tagged) => pipeline
                .models
                .keys()
                .filter(|key| {
                    tagged.contains(key) || row.targets.iter().any(|t| key_matches(key, t))
                })
                .cloned()
                .collect(),
        };
        let (runs, _) = expand(pipeline, row, chosen);
        for key in runs {
            result.entry(key).or_default().push(ScheduleEntry::of(row));
        }
    }
    result
}

// ------------------------------------------------------------------------ release resolution

/// What [`resolve_schedules`] needs besides the records.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleOptions {
    /// The Dataform repository the pipeline was loaded from (short or full resource name). When
    /// set, workflow rows of other repositories are reported as
    /// [`ScheduleStatus::OtherRepository`] and select nothing.
    pub repository: Option<String>,
}

/// How one workflow configuration was resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleStatus {
    /// An active production schedule whose release configuration was found and applied.
    Resolved,
    /// Not an active production schedule (no cron, disabled, or another release).
    Inactive,
    /// The row belongs to another repository than [`ScheduleOptions::repository`].
    OtherRepository,
    /// No release configuration of that name was given for the row's repository.
    MissingRelease,
    /// More than one release configuration of that name could be the row's.
    AmbiguousRelease,
}

/// An included target that names more than one model under the release's naming. None of them
/// is selected for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmbiguousTarget {
    pub target: String,
    /// The pipeline keys (as loaded) of the models it could name.
    pub models: Vec<String>,
}

/// A model whose table under the release could not be worked out, so no included target can
/// select it by name. Tags and dependency expansion still reach it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnresolvedModel {
    pub model: String,
    pub reason: String,
}

/// One workflow configuration resolved against its release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowResolution {
    pub config: String,
    pub repo: String,
    pub status: ScheduleStatus,
    /// The release configuration's short name, as the row names it.
    pub release: Option<String>,
    /// The commit the release compiles. The pipeline is analysed as loaded: loading the project
    /// at this revision is the caller's job.
    pub git_commitish: Option<String>,
    /// The release configuration itself is disabled (it is no longer recompiled; the schedule
    /// runs its latest compilation).
    pub release_disabled: bool,
    /// The release's `vars` differ from the `vars` the project was loaded with. Configs computed
    /// from `vars` were read with the project's values.
    pub vars_differ: bool,
    /// Compilation settings of the release that were not applied.
    pub unsupported_settings: Vec<String>,
    /// For [`ScheduleStatus::AmbiguousRelease`]: the repositories of the candidates (empty:
    /// unknown).
    pub release_candidates: Vec<String>,
    /// What the schedule runs: pipeline keys as loaded.
    pub models: Vec<String>,
    /// Disabled actions the selection reached and left out.
    pub disabled_skipped: Vec<String>,
    /// Selected models whose `disabled` is computed, read as enabled.
    pub disabled_unknown: Vec<String>,
    /// Included targets that name no model under the release's naming.
    pub unmatched_targets: Vec<String>,
    pub ambiguous_targets: Vec<AmbiguousTarget>,
    /// Models two or more of which compile to the same table under the release (each group
    /// listed once, by pipeline key).
    pub collisions: Vec<Vec<String>>,
    pub unresolved_models: Vec<UnresolvedModel>,
}

impl WorkflowResolution {
    fn new(row: &WorkflowConfig, status: ScheduleStatus) -> Self {
        WorkflowResolution {
            config: row.name.clone(),
            repo: row.repo.clone(),
            status,
            release: row.release_config.clone(),
            git_commitish: None,
            release_disabled: false,
            vars_differ: false,
            unsupported_settings: Vec::new(),
            release_candidates: Vec::new(),
            models: Vec::new(),
            disabled_skipped: Vec::new(),
            disabled_unknown: Vec::new(),
            unmatched_targets: Vec::new(),
            ambiguous_targets: Vec::new(),
            collisions: Vec::new(),
            unresolved_models: Vec::new(),
        }
    }
}

/// Every workflow configuration resolved, and the models the resolved ones run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleResolution {
    /// Pipeline key (as loaded) -> the [`ScheduleStatus::Resolved`] schedules that run it.
    pub schedules: BTreeMap<String, Vec<ScheduleEntry>>,
    /// One entry per workflow row, in the rows' order.
    pub workflows: Vec<WorkflowResolution>,
}

fn same_repo(a: &str, b: &str) -> bool {
    short(a).eq_ignore_ascii_case(&short(b))
}

/// The release a row runs: `Ok` with it, or `Err` with the status and candidate repositories.
fn release_for<'r>(
    row: &WorkflowConfig,
    releases: &'r [ReleaseConfig],
) -> std::result::Result<&'r ReleaseConfig, (ScheduleStatus, Vec<String>)> {
    let name = row.release_config.as_deref().unwrap_or("");
    let mut named: Vec<&ReleaseConfig> = Vec::new();
    for release in releases.iter().filter(|r| r.name == name) {
        if !named.contains(&release) {
            named.push(release);
        }
    }
    let exact: Vec<&ReleaseConfig> = named
        .iter()
        .copied()
        .filter(|r| !r.repo.is_empty() && !row.repo.is_empty() && same_repo(&r.repo, &row.repo))
        .collect();
    let candidates = if exact.is_empty() {
        named
            .into_iter()
            .filter(|r| r.repo.is_empty() || row.repo.is_empty())
            .collect()
    } else {
        exact
    };
    match candidates.as_slice() {
        [one] => Ok(one),
        [] => Err((ScheduleStatus::MissingRelease, Vec::new())),
        many => Err((
            ScheduleStatus::AmbiguousRelease,
            many.iter().map(|r| r.repo.clone()).collect(),
        )),
    }
}

/// The table `model` compiles to under `release`, or why it is not known.
///
/// Without overrides that rename targets this is the model's target as loaded. Otherwise it is
/// worked out from [`Model::target_origin`]: a config that names its project or dataset keeps
/// it, the release's defaults stand for the rest (`assertionSchema` for assertions, unless the
/// project sets an assertion dataset of its own), and the release's suffixes and prefix replace
/// the project's.
pub fn release_target(
    pipeline: &Pipeline,
    model: &Model,
    release: &ReleaseConfig,
) -> std::result::Result<Target, String> {
    let vars_differ = vars_differ(pipeline, release);
    if let Some(origin) = &model.target_origin {
        if !origin.computed.is_empty() && vars_differ {
            return Err(format!(
                "its {} is computed and the release sets other vars",
                origin.computed.join(" and ")
            ));
        }
    }
    if !release.renames_targets() {
        return Ok(model.target.clone());
    }
    let Some(origin) = &model.target_origin else {
        return Err(
            "how its target was named is not known (a compiled graph or inline SQL), so the release's overrides cannot be applied"
                .into(),
        );
    };
    let logical = &origin.logical;
    let database = match (&release.default_database, origin.database_written) {
        (Some(d), false) => d.clone(),
        _ => logical.database.clone(),
    };
    let schema = if origin.schema_written {
        logical.schema.clone()
    } else if model.kind == ModelKind::Assertion {
        match &release.assertion_schema {
            Some(s) => s.clone(),
            None if !pipeline.default_assertion_dataset.is_empty() => logical.schema.clone(),
            None => release
                .default_schema
                .clone()
                .unwrap_or_else(|| logical.schema.clone()),
        }
    } else {
        release
            .default_schema
            .clone()
            .unwrap_or_else(|| logical.schema.clone())
    };
    let naming = ProjectSettings {
        project_suffix: release
            .database_suffix
            .clone()
            .unwrap_or_else(|| origin.project_suffix.clone()),
        dataset_suffix: release
            .schema_suffix
            .clone()
            .unwrap_or_else(|| origin.dataset_suffix.clone()),
        name_prefix: release
            .table_prefix
            .clone()
            .unwrap_or_else(|| origin.name_prefix.clone()),
        ..ProjectSettings::default()
    };
    Ok(naming.apply_naming(&Target::new(database, schema, logical.name.clone())))
}

fn vars_differ(pipeline: &Pipeline, release: &ReleaseConfig) -> bool {
    release
        .vars
        .iter()
        .any(|(k, v)| pipeline.vars.get(k) != Some(v))
}

/// Map each model to the active production schedules that run it, with each schedule's release
/// configuration applied.
///
/// For each workflow row: rows of another repository ([`ScheduleOptions::repository`]) and rows
/// that are not active production schedules select nothing; the row's release is looked up by
/// name, preferring one of the same repository, and a missing or ambiguous one selects nothing.
/// Then the models it tags, the models whose table under the release matches an included target
/// (a target that matches several models selects none of them), or every model when it selects
/// nothing, are expanded by its dependency flags. Disabled actions are left out (see the
/// [module docs](self#disabled-actions)).
///
/// The result is keyed by the pipeline's keys as loaded, and every case left unresolved is in
/// [`ScheduleResolution::workflows`]. The pipeline is taken as the release's revision: this
/// does not check out [`ReleaseConfig::git_commitish`], and configs computed from `vars` keep
/// the project's values ([`WorkflowResolution::vars_differ`]).
pub fn resolve_schedules(
    pipeline: &Pipeline,
    rows: &[WorkflowConfig],
    releases: &[ReleaseConfig],
    options: &ScheduleOptions,
) -> ScheduleResolution {
    let mut resolution = ScheduleResolution::default();
    for row in rows {
        if let Some(repo) = &options.repository {
            if !row.repo.is_empty() && !same_repo(repo, &row.repo) {
                resolution.workflows.push(WorkflowResolution::new(
                    row,
                    ScheduleStatus::OtherRepository,
                ));
                continue;
            }
        }
        if !row.active_production {
            resolution
                .workflows
                .push(WorkflowResolution::new(row, ScheduleStatus::Inactive));
            continue;
        }
        let release = match release_for(row, releases) {
            Ok(release) => release,
            Err((status, candidates)) => {
                let mut entry = WorkflowResolution::new(row, status);
                entry.release_candidates = candidates;
                resolution.workflows.push(entry);
                continue;
            }
        };
        let mut entry = WorkflowResolution::new(row, ScheduleStatus::Resolved);
        entry.git_commitish = release.git_commitish.clone();
        entry.release_disabled = release.disabled;
        entry.vars_differ = vars_differ(pipeline, release);
        entry.unsupported_settings = release.unsupported_settings.clone();
        let chosen: BTreeSet<String> = match tagged(pipeline, row) {
            None => pipeline.models.keys().cloned().collect(),
            Some(tagged) => {
                let mut chosen: BTreeSet<String> = tagged.into_iter().cloned().collect();
                if !row.targets.is_empty() {
                    let mut named: Vec<(String, String)> = Vec::new();
                    let mut by_table: BTreeMap<String, Vec<String>> = BTreeMap::new();
                    for (key, model) in &pipeline.models {
                        match release_target(pipeline, model, release) {
                            Ok(target) => {
                                by_table
                                    .entry(target.canonical_key())
                                    .or_default()
                                    .push(key.clone());
                                named.push((key.clone(), target.key()));
                            }
                            Err(reason) => entry.unresolved_models.push(UnresolvedModel {
                                model: key.clone(),
                                reason,
                            }),
                        }
                    }
                    entry.collisions = by_table.into_values().filter(|g| g.len() > 1).collect();
                    for wanted in &row.targets {
                        let hits: Vec<String> = named
                            .iter()
                            .filter(|(_, table)| key_matches(table, wanted))
                            .map(|(key, _)| key.clone())
                            .collect();
                        match hits.len() {
                            0 => entry.unmatched_targets.push(wanted.clone()),
                            1 => {
                                chosen.extend(hits);
                            }
                            _ => entry.ambiguous_targets.push(AmbiguousTarget {
                                target: wanted.clone(),
                                models: hits,
                            }),
                        }
                    }
                }
                chosen
            }
        };
        let (runs, skipped) = expand(pipeline, row, chosen);
        entry.disabled_unknown = runs
            .iter()
            .filter(|k| {
                pipeline.models[*k].assertion_scope.model_disabled == DisabledState::Unknown
            })
            .cloned()
            .collect();
        for key in &runs {
            resolution
                .schedules
                .entry(key.clone())
                .or_default()
                .push(ScheduleEntry::of(row));
        }
        entry.models = runs;
        entry.disabled_skipped = skipped;
        resolution.workflows.push(entry);
    }
    resolution
}

/// Normalize a git URL for matching a Dataform repository's remote to a connected one.
pub fn norm_git_url(url: &str) -> String {
    let mut text = url.trim().to_lowercase();
    if let Some(rest) = text.strip_prefix("git@") {
        text = rest.replacen(':', "/", 1);
    }
    for prefix in ["https://", "http://", "ssh://", "git://"] {
        if let Some(rest) = text.strip_prefix(prefix) {
            text = rest.to_string();
        }
    }
    if let Some(at) = text.find('@') {
        if at < text.find('/').unwrap_or(usize::MAX) {
            text = text[at + 1..].to_string();
        }
    }
    text.trim_end_matches('/')
        .trim_end_matches(".git")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_workflow_settings_and_legacy_json() {
        let s = parse_workflow_settings(
            "\u{feff}defaultProject: proj\ndefaultDataset: core\ndefaultAssertionDataset: checks\ndefaultLocation: EU\nnamePrefix: pre\nvars:\n  env: prod\n  n: 3\n",
        )
        .unwrap();
        assert_eq!(s.default_project, "proj");
        assert_eq!(s.dataset_for(true), "checks");
        assert_eq!(s.dataset_for(false), "core");
        assert_eq!(s.vars["n"], "3");
        assert_eq!(s.apply_naming(&Target::new("p", "d", "t")).name, "pre_t");
        let j = parse_dataform_json(r#"{"defaultDatabase":"p","defaultSchema":"d","assertionSchema":"a","schemaSuffix":"dev","vars":{"x":"y"}}"#).unwrap();
        assert_eq!(j.default_assertion_dataset, "a");
        assert_eq!(j.apply_naming(&Target::new("p", "d", "t")).schema, "d_dev");
        assert!(parse_dataform_json("{").is_err());
    }

    #[test]
    fn reads_workflow_and_release_configs() {
        let api = json!({"workflowConfigs": [
            {"name": "projects/p/locations/l/repositories/r/workflowConfigs/nightly", "cronSchedule": "0 2 * * *", "timeZone": "UTC",
             "releaseConfig": "projects/p/locations/l/repositories/r/releaseConfigs/production",
             "invocationConfig": {"includedTags": ["daily"], "transitiveDependenciesIncluded": true}},
            {"name": "w/adhoc", "releaseConfig": "x/production", "invocationConfig": {"includedTargets": [{"database": "p", "schema": "d", "name": "t"}]}}
        ]});
        let rows =
            parse_workflow_configs(&api, "projects/p/locations/l/repositories/r", "production");
        assert_eq!(rows.len(), 2);
        let nightly = rows.iter().find(|r| r.name == "nightly").unwrap();
        assert!(nightly.active_production);
        assert_eq!(nightly.tags, ["daily"]);
        assert_eq!(nightly.repo, "r");
        let adhoc = rows.iter().find(|r| r.name == "adhoc").unwrap();
        assert!(!adhoc.active_production);
        assert_eq!(adhoc.targets, ["p.d.t"]);
        let releases = parse_release_configs(
            &json!({"releaseConfigs": [{"name": "a/production", "gitCommitish": "main", "codeCompilationConfig": {"defaultSchema": "s", "vars": {"k": "v"}}}]}),
        );
        assert_eq!(releases[0].name, "production");
        assert_eq!(releases[0].default_schema.as_deref(), Some("s"));
        let yaml = parse_schedule_file(
            "workflowConfigs:\n  - name: x\n    cronSchedule: '* * * * *'\n",
            true,
        )
        .unwrap();
        assert_eq!(
            parse_workflow_configs(&yaml, "r", "production")[0]
                .cron
                .as_deref(),
            Some("* * * * *")
        );
    }

    #[test]
    fn matches_keys_and_urls() {
        assert!(key_matches("p.d.t", "d.t"));
        assert!(!key_matches("p.d.t", "q.d.t"));
        assert_eq!(
            norm_git_url("git@github.com:Owner/Repo.git"),
            "github.com/owner/repo"
        );
        assert_eq!(
            norm_git_url("https://github.com/owner/repo/"),
            "github.com/owner/repo"
        );
    }
}
