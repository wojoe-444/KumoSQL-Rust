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
//!
//! Mirrors `kumosql.workflow_configs` and the settings reading of `kumosql.pipeline_loading`.
//! Nothing here contacts Dataform: fetching the API JSON is the caller's job.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{PipelineError, Result};
use crate::pipeline::Pipeline;
use crate::types::Target;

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
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseConfig {
    pub name: String,
    pub git_commitish: Option<String>,
    pub cron: Option<String>,
    pub time_zone: Option<String>,
    pub disabled: bool,
    pub default_database: Option<String>,
    pub default_schema: Option<String>,
    pub schema_suffix: Option<String>,
    pub table_prefix: Option<String>,
    pub vars: BTreeMap<String, String>,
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
            ReleaseConfig {
                name: text(config, &["name"])
                    .map(|n| short(&n))
                    .unwrap_or_default(),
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

/// Map each model to the active production schedules that run it: the models carrying one of a
/// schedule's tags and those it names (every model when it selects nothing), then everything
/// upstream and/or downstream of them when its dependency flags say so.
pub fn scheduled_models(
    pipeline: &Pipeline,
    rows: &[WorkflowConfig],
) -> BTreeMap<String, Vec<ScheduleEntry>> {
    let upstream = pipeline.upstream();
    let downstream = pipeline.downstream();
    let mut result: BTreeMap<String, Vec<ScheduleEntry>> = BTreeMap::new();
    for row in rows.iter().filter(|r| r.active_production) {
        let tags: BTreeSet<&str> = row.tags.iter().map(String::as_str).collect();
        let mut chosen: BTreeSet<String> = if tags.is_empty() && row.targets.is_empty() {
            pipeline.models.keys().cloned().collect()
        } else {
            pipeline
                .models
                .iter()
                .filter(|(key, model)| {
                    model.tags.iter().any(|t| tags.contains(t.as_str()))
                        || row.targets.iter().any(|t| key_matches(key, t))
                })
                .map(|(k, _)| k.clone())
                .collect()
        };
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
        for key in chosen {
            result.entry(key).or_default().push(ScheduleEntry {
                config: row.name.clone(),
                repo: row.repo.clone(),
                cron: row.cron.clone(),
                time_zone: row.time_zone.clone(),
            });
        }
    }
    result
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
