//! A Dataform project's settings files: the `config {}` blocks of its `.sqlx` files (`kumosql
//! sqlx-config show` and `edit`) and its production schedules (`kumosql schedules`).
//!
//! [`sqlx_config_edit`] is the only one that can write, and only with
//! [`SqlxConfigEditArgs::apply`]: each file atomically, after comparing it with the plan, and
//! read back afterwards. Nothing here contacts Dataform: the schedules come from files the caller
//! exported or wrote.
//!
//! An error names the argument or the file, never a value of a config or a command.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use kumosql_analysis::baseline::GateResult;
use kumosql_pipeline::actions::{read_gaps, ActionUnknown};
use kumosql_pipeline::project_discovery::IgnoreRules;
use kumosql_pipeline::sqlx_config::{
    self as configs, CommandError, EditPlan, FileResult, ShowRow, Written,
};
use kumosql_pipeline::workflow_configs::{
    parse_release_configs_in, parse_schedule_file, parse_workflow_configs, resolve_schedules,
    ReleaseConfig, ScheduleEntry, ScheduleOptions, ScheduleResolution, ScheduleStatus,
    WorkflowConfig, WorkflowResolution,
};
use kumosql_pipeline::{InputResolution, ModelKind};
use serde::Serialize;
use serde_json::Value;

use crate::gates::gated;
use crate::project_scan::{configured_ignore, entries, find_project, record};
use crate::{
    display_name, load_project_with, require_file, CliError, Command, Envelope, ErrorKind, Output,
    ProjectLocation,
};

fn bad_input(message: impl Into<String>) -> CliError {
    CliError::new(ErrorKind::BadInput, message)
}

fn bad_args(message: impl Into<String>) -> CliError {
    CliError::new(ErrorKind::BadArguments, message)
}

// ------------------------------------------------------------------ the project folder

/// The folder of the project under a given folder, and the paths its `ignore` globs leave out.
struct ProjectFolder {
    folder: PathBuf,
    rules: IgnoreRules,
}

impl ProjectFolder {
    fn find(project_dir: &Path) -> Result<Self, CliError> {
        let ignore = configured_ignore();
        let found = find_project(project_dir, &ignore)?;
        let rules = IgnoreRules::new(&ignore)
            .map_err(bad_input)?
            .under(&found.folder);
        let folder = if found.folder.is_empty() {
            project_dir.to_path_buf()
        } else {
            project_dir.join(&found.folder)
        };
        record(ProjectLocation {
            folder: found.label(),
            ignored: entries(found.ignored),
        });
        Ok(ProjectFolder { folder, rules })
    }

    /// Whether `path` (from the project folder) lies in an ignored folder.
    fn ignores(&self, path: &str) -> bool {
        path.match_indices('/').any(|(end, _)| {
            let folder = &path[..end];
            let name = folder.rsplit('/').next().unwrap_or(folder);
            self.rules.reason(folder, name).is_some()
        })
    }
}

/// What is wrong with a command, without the words of it the parser quotes.
fn command_error(text: &str, error: &CommandError) -> CliError {
    let message = error.message.as_str();
    let what = if message.starts_with("expected =, +=") {
        "expected =, += or -= after the path"
    } else if message.starts_with("expected in, =") {
        "expected in, =, !=, ~, like or has after the path"
    } else if message.starts_with("unexpected '") {
        "unexpected text"
    } else if message.starts_with("not a regular expression") {
        "not a regular expression"
    } else if message.contains("is not a Dataform action type") {
        "not a Dataform action type (table, view, incremental, assertion, operations, declaration, test)"
    } else if [
        "expected a key",
        "expected a value",
        "expected ')'",
        "expected '(' after in",
        "expected ',' or ')'",
        "a value is missing",
        "a value must be written out",
        "+= and -= take",
        "a path names a key",
        "an edit is missing",
        "like takes a quoted pattern",
        "~ takes a quoted pattern",
    ]
    .iter()
    .any(|known| message.starts_with(known))
    {
        message
    } else {
        "it does not parse"
    };
    let before = text.get(..error.position).unwrap_or(text);
    bad_args(format!(
        "the sqlx-config command is wrong at character {}: {what}",
        before.chars().count() + 1
    ))
}

// ------------------------------------------------------------------ sqlx-config show

/// One value of a config block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfigValue {
    /// The path as asked for.
    pub path: String,
    /// The value as JavaScript text; absent when the block has none or it is computed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Why the value is not known: only Dataform can compute it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unknown: Option<String>,
}

/// One file of [`sqlx_config_show`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShownConfig {
    pub path: String,
    pub action_type: Option<String>,
    /// `matched`, `unknown` (the where clause cannot be decided) or `unreadable`.
    pub status: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
    pub values: Vec<ConfigValue>,
}

/// The report of [`sqlx_config_show`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SqlxConfigShowOutput {
    /// `.sqlx` files looked at.
    pub files_read: usize,
    /// How many the where clause selects.
    pub matched: usize,
    pub files: Vec<ShownConfig>,
    /// Folders and files that could not be listed.
    pub unlisted: Vec<String>,
}

fn shown(row: ShowRow) -> ShownConfig {
    let values = row
        .values
        .into_iter()
        .map(|(path, text)| {
            let computed = text
                .strip_prefix("<unknown: ")
                .and_then(|t| t.strip_suffix('>'))
                .map(str::to_string);
            ConfigValue {
                path,
                value: (computed.is_none() && text != "-").then_some(text),
                unknown: computed,
            }
        })
        .collect();
    ShownConfig {
        path: row.path,
        action_type: row.action_type,
        status: row.status,
        reason: row.reason,
        values,
    }
}

/// `kumosql sqlx-config show`: values of the config blocks of a project's `.sqlx` files.
///
/// `selection` is `PATH, PATH where CONDITION`; both halves may be left out. Without paths the
/// type, name, tags and labels are shown. `files` are path globs from the project folder.
pub fn sqlx_config_show(
    project_dir: &Path,
    selection: Option<&str>,
    files: &[String],
) -> Result<Envelope<SqlxConfigShowOutput>, CliError> {
    let selection = selection.unwrap_or_default();
    let command =
        configs::parse_command(selection, true).map_err(|e| command_error(selection, &e))?;
    let project = ProjectFolder::find(project_dir)?;
    let (rows, read, unlisted) = configs::show_project(&project.folder, &command, files);
    let ignored = configs::project_files(&project.folder, files)
        .0
        .iter()
        .filter(|(path, _)| project.ignores(path))
        .count();
    let files: Vec<ShownConfig> = rows
        .into_iter()
        .filter(|row| !project.ignores(&row.path))
        .map(shown)
        .collect();
    Ok(Envelope::new(
        Command::SqlxConfigShow,
        SqlxConfigShowOutput {
            files_read: read - ignored,
            matched: files.iter().filter(|f| f.status == "matched").count(),
            files,
            unlisted,
        },
    ))
}

// ------------------------------------------------------------------ sqlx-config edit

/// What [`sqlx_config_edit`] does.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct SqlxConfigEditArgs {
    pub project_dir: PathBuf,
    /// The edits: `labels.team = "finance" where type in (table, view)`. Not with `plan`.
    pub command: Option<String>,
    /// Path globs from the project folder; none means every `.sqlx` file.
    pub files: Vec<String>,
    /// Lines of context in each diff.
    pub context: usize,
    /// Apply this saved plan in place of a command.
    pub plan: Option<PathBuf>,
    /// Save the plan to this new file.
    pub save_plan: Option<PathBuf>,
    /// Write the changed files.
    pub apply: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EditStatus {
    /// Nothing was written.
    Planned,
    /// Every planned change was written.
    Applied,
    /// Some planned changes were not written; `written` says which and why.
    PartlyApplied,
}

/// A file an edit leaves alone, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LeftFile {
    pub path: String,
    pub reason: String,
}

/// One file of an applied plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WrittenFile {
    pub path: String,
    pub written: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

/// The report of [`sqlx_config_edit`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SqlxConfigEditOutput {
    pub status: EditStatus,
    pub command: String,
    /// Files by outcome.
    pub summary: Value,
    /// The files the command changes, each with its diff and its SHA-256 before and after.
    pub files: Vec<Value>,
    /// Files the command selects but cannot edit safely.
    pub refused: Vec<LeftFile>,
    /// Assertion files, and labels on an action that has none.
    pub skipped: Vec<LeftFile>,
    /// Folders and files that could not be listed.
    pub unlisted: Vec<String>,
    /// The file the plan was saved to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub written: Option<Vec<WrittenFile>>,
    pub gates: Vec<GateResult>,
}

fn left(results: Vec<&FileResult>) -> Vec<LeftFile> {
    results
        .into_iter()
        .map(|r| LeftFile {
            path: r.path.clone(),
            reason: r.reason.clone(),
        })
        .collect()
}

fn left_of(saved: &Value, key: &str) -> Vec<LeftFile> {
    let text = |entry: &Value, key: &str| entry[key].as_str().unwrap_or_default().to_string();
    saved[key]
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| LeftFile {
            path: text(entry, "path"),
            reason: text(entry, "reason"),
        })
        .collect()
}

fn gate(name: &str, count: usize, message: String) -> GateResult {
    GateResult {
        gate: name.into(),
        passed: count == 0,
        measured: count as f64,
        threshold: 0.0,
        offenders: Vec::new(),
        message,
    }
}

type EditResult = Result<Envelope<SqlxConfigEditOutput>, CliError>;

/// Add what was written and the gates to a report.
fn finish_edit(mut output: SqlxConfigEditOutput, written: Option<Vec<Written>>) -> EditResult {
    output.gates.push(gate(
        "refused",
        output.refused.len(),
        format!(
            "{} file(s) could not be edited safely",
            output.refused.len()
        ),
    ));
    if let Some(written) = written {
        let files: Vec<WrittenFile> = written
            .into_iter()
            .map(|w| WrittenFile {
                path: w.path,
                written: w.ok,
                reason: w.reason,
            })
            .collect();
        let failed = files.iter().filter(|w| !w.written).count();
        output.status = if failed == 0 {
            EditStatus::Applied
        } else {
            EditStatus::PartlyApplied
        };
        output.gates.push(gate(
            "apply",
            failed,
            format!("{failed} planned file(s) were not written"),
        ));
        output.written = Some(files);
    }
    Ok(Envelope::new(Command::SqlxConfigEdit, output))
}

fn save_new(plan: &EditPlan, path: &Path) -> Result<String, CliError> {
    let name = display_name(path);
    if path.exists() {
        return Err(bad_args(format!(
            "the output file {name} exists; give a new name"
        )));
    }
    let failed = || {
        CliError::new(
            ErrorKind::NotReadable,
            format!("the plan file {name} could not be written"),
        )
    };
    let mut text = serde_json::to_string_pretty(&plan.to_json()).map_err(|_| failed())?;
    text.push('\n');
    kumosql_assets::fsutil::write_atomic(path, text.as_bytes()).map_err(|_| failed())?;
    Ok(name)
}

/// `kumosql sqlx-config edit`: change the config blocks of many `.sqlx` files with one command.
///
/// Every byte the edit does not touch stays as it is. A plan by default; with
/// [`SqlxConfigEditArgs::apply`] the changed files are written. A file whose edit would touch a
/// value only Dataform can compute is refused, and assertion files are left alone unless the
/// where clause names their type.
pub fn sqlx_config_edit(args: &SqlxConfigEditArgs) -> EditResult {
    if let Some(path) = &args.plan {
        if args.command.is_some() || !args.files.is_empty() || args.save_plan.is_some() {
            return Err(bad_args(
                "a saved plan has its own command and files: give --plan with --apply only",
            ));
        }
        if !args.apply {
            return Err(bad_args(
                "a saved plan is only read to apply it: add --apply",
            ));
        }
        require_file(path, "plan file")?;
        let saved = configs::load_plan(path).map_err(|_| {
            bad_input(format!(
                "{} is not a sqlx-config plan of this version; make one with kumosql sqlx-config edit --output FILE",
                display_name(path)
            ))
        })?;
        let project = ProjectFolder::find(&args.project_dir)?;
        let text = saved["command"].as_str().unwrap_or_default().to_string();
        let (written, _) = configs::apply_saved_plan(&project.folder, &saved)
            .map_err(|e| command_error(&text, &e))?;
        let output = SqlxConfigEditOutput {
            status: EditStatus::Planned,
            command: text,
            summary: saved["summary"].clone(),
            files: saved["files"].as_array().cloned().unwrap_or_default(),
            refused: left_of(&saved, "refused"),
            skipped: left_of(&saved, "skipped"),
            unlisted: Vec::new(),
            saved: None,
            written: None,
            gates: Vec::new(),
        };
        return finish_edit(output, Some(written));
    }
    let Some(text) = args.command.as_deref() else {
        return Err(bad_args(
            "give an edit, such as 'labels.team = \"finance\" where type = table', or --plan FILE",
        ));
    };
    let command = configs::parse_command(text, false).map_err(|e| command_error(text, &e))?;
    let project = ProjectFolder::find(&args.project_dir)?;
    let mut plan = configs::plan_edit(&project.folder, &command, &args.files, args.context);
    plan.results.retain(|r| !project.ignores(&r.path));
    let saved = match &args.save_plan {
        Some(path) => Some(save_new(&plan, path)?),
        None => None,
    };
    let output = SqlxConfigEditOutput {
        status: EditStatus::Planned,
        command: command.text.clone(),
        summary: plan.summary(),
        files: plan.changed().iter().map(|r| r.to_json()).collect(),
        refused: left(plan.refused()),
        skipped: left(
            plan.results
                .iter()
                .filter(|r| r.status == "skipped")
                .collect(),
        ),
        unlisted: plan.problems.clone(),
        saved,
        written: None,
        gates: Vec::new(),
    };
    let written = args.apply.then(|| configs::apply_plan(&plan));
    finish_edit(output, written)
}

// ------------------------------------------------------------------ schedules

/// What [`schedules`] reads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ScheduleArgs {
    pub project_dir: PathBuf,
    /// A compiled graph of the project (`--compiled`).
    pub compiled: Option<PathBuf>,
    /// Workflow configurations (JSON or YAML), as the Dataform API lists them.
    pub workflows: PathBuf,
    /// Release configurations. Without them every release is read as one without overrides.
    pub releases: Option<PathBuf>,
    /// The name of the release that builds production.
    pub production_release: String,
    /// The Dataform repository of the project: rows of other repositories select nothing.
    pub repository: Option<String>,
    /// Exit with status 3 on these.
    pub fail_on: Vec<ScheduleGate>,
}

/// The production schedules of a project, for a report that asks which tables run together.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ScheduleFiles {
    /// As [`ScheduleArgs::workflows`].
    pub workflows: PathBuf,
    /// As [`ScheduleArgs::releases`].
    pub releases: Option<PathBuf>,
    /// As [`ScheduleArgs::production_release`].
    pub production_release: String,
    /// As [`ScheduleArgs::repository`].
    pub repository: Option<String>,
}

/// What [`ScheduleArgs::fail_on`] can name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScheduleGate {
    /// An active production schedule has no single release, or names a table it cannot select.
    Unresolved,
    /// A model is built by no schedule.
    Unscheduled,
}

/// One workflow configuration and what it runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScheduledWorkflow {
    pub cron: Option<String>,
    pub time_zone: Option<String>,
    pub tags: Vec<String>,
    /// The tables it names.
    pub targets: Vec<String>,
    pub include_dependencies: bool,
    pub include_dependents: bool,
    #[serde(flatten)]
    pub resolution: WorkflowResolution,
}

/// The report of [`schedules`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SchedulesOutput {
    pub workflows: Vec<ScheduledWorkflow>,
    /// The schedules that run each model.
    pub models: BTreeMap<String, Vec<ScheduleEntry>>,
    /// Enabled tables, views and operations that no resolved schedule runs.
    pub unscheduled: Vec<String>,
    /// No release file was given: every release was read as one without overrides.
    pub releases_assumed: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<GateResult>,
    /// Actions the project loader could not read.
    pub unread: Vec<ActionUnknown>,
    pub resolution: InputResolution,
}

/// The largest schedule file read.
const MAX_SCHEDULE_BYTES: u64 = 20_000_000;

fn schedule_file(path: &Path, role: &str) -> Result<Value, CliError> {
    let limit = MAX_SCHEDULE_BYTES;
    let text = crate::input::read_text_file(path, role, limit, ErrorKind::NotReadable)?;
    let yaml = !path
        .extension()
        .is_some_and(|x| x.to_string_lossy().eq_ignore_ascii_case("json"));
    parse_schedule_file(text.trim_start_matches('\u{feff}'), yaml).map_err(|_| {
        bad_input(format!(
            "the {role} {} is not valid {}",
            display_name(path),
            if yaml { "YAML" } else { "JSON" }
        ))
    })
}

/// Whether `value` holds a list of configurations: the list itself, or under one of `keys`.
fn lists(value: &Value, keys: [&str; 2]) -> bool {
    value.is_array() || keys.iter().any(|k| value[*k].is_array())
}

fn built(kind: ModelKind) -> bool {
    !matches!(
        kind,
        ModelKind::Assertion | ModelKind::Declaration | ModelKind::Test
    )
}

/// The active production schedules of `files` and the tables of `pipeline` each one runs.
fn read_schedules(
    pipeline: &kumosql_pipeline::Pipeline,
    files: &ScheduleFiles,
) -> Result<(Vec<WorkflowConfig>, ScheduleResolution), CliError> {
    let value = schedule_file(&files.workflows, "workflow configuration file")?;
    if !lists(&value, ["workflowConfigs", "workflow_configs"]) {
        return Err(bad_input(format!(
            "{} holds no list of workflow configurations (workflowConfigs)",
            display_name(&files.workflows)
        )));
    }
    let repository = files.repository.as_deref().unwrap_or_default();
    let rows = parse_workflow_configs(&value, repository, &files.production_release);
    let releases = match &files.releases {
        Some(path) => {
            let value = schedule_file(path, "release configuration file")?;
            if !lists(&value, ["releaseConfigs", "release_configs"]) {
                return Err(bad_input(format!(
                    "{} holds no list of release configurations (releaseConfigs)",
                    display_name(path)
                )));
            }
            parse_release_configs_in(&value, repository)
        }
        None => vec![ReleaseConfig {
            name: files.production_release.clone(),
            ..ReleaseConfig::default()
        }],
    };
    let options = ScheduleOptions {
        repository: files.repository.clone(),
    };
    let resolved = resolve_schedules(pipeline, &rows, &releases, &options);
    Ok((rows, resolved))
}

/// A production schedule that a report used only in part, or not at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnresolvedSchedule {
    /// The name of the workflow configuration.
    pub config: String,
    pub status: ScheduleStatus,
    /// Tables it names that are no table of the project.
    pub unmatched_targets: Vec<String>,
    /// Tables it names that can be several tables of the project.
    pub ambiguous_targets: Vec<String>,
}

/// What production schedules say about each table, and the schedules that could not be used in
/// full.
pub(crate) struct TableSchedules {
    pub(crate) by_table: BTreeMap<String, Vec<String>>,
    pub(crate) unresolved: Vec<UnresolvedSchedule>,
}

fn unresolved_schedules(resolved: &ScheduleResolution) -> Vec<UnresolvedSchedule> {
    let partly = resolved.workflows.iter().filter(|w| unresolved(w));
    partly
        .map(|w| UnresolvedSchedule {
            config: w.config.clone(),
            status: w.status,
            unmatched_targets: w.unmatched_targets.clone(),
            ambiguous_targets: w
                .ambiguous_targets
                .iter()
                .map(|t| t.target.clone())
                .collect(),
        })
        .collect()
}

/// The names of the production schedules that run each table.
pub(crate) fn schedule_names(
    pipeline: &kumosql_pipeline::Pipeline,
    files: &ScheduleFiles,
) -> Result<TableSchedules, CliError> {
    let (_, resolved) = read_schedules(pipeline, files)?;
    let unresolved = unresolved_schedules(&resolved);
    let names = |entries: Vec<ScheduleEntry>| entries.into_iter().map(|e| e.config).collect();
    Ok(TableSchedules {
        by_table: resolved
            .schedules
            .into_iter()
            .map(|(table, entries)| (table, names(entries)))
            .collect(),
        unresolved,
    })
}

/// When the production schedules run each table: the cron expressions, with the time zone of those
/// that name one. A configuration that only runs by hand has none.
pub(crate) fn schedule_times(
    pipeline: &kumosql_pipeline::Pipeline,
    files: &ScheduleFiles,
) -> Result<TableSchedules, CliError> {
    let (_, resolved) = read_schedules(pipeline, files)?;
    let unresolved = unresolved_schedules(&resolved);
    let time = |entry: ScheduleEntry| {
        let cron = entry.cron?;
        Some(match entry.time_zone {
            Some(zone) => format!("{cron} ({zone})"),
            None => cron,
        })
    };
    Ok(TableSchedules {
        by_table: resolved
            .schedules
            .into_iter()
            .map(|(table, entries)| (table, entries.into_iter().filter_map(time).collect()))
            .collect(),
        unresolved,
    })
}

/// `kumosql schedules`: which models each production schedule of a Dataform project runs.
///
/// A schedule selects models by tag, by table name or all of them, with their dependencies or
/// dependents when it says so. Its release's overrides (suffixes, prefix, default datasets)
/// decide which table a name means. What cannot be resolved is reported, not guessed.
pub fn schedules(args: &ScheduleArgs) -> Result<Envelope<SchedulesOutput>, CliError> {
    let pipeline = load_project_with(&args.project_dir, None, args.compiled.as_deref())?;
    let files = ScheduleFiles {
        workflows: args.workflows.clone(),
        releases: args.releases.clone(),
        production_release: args.production_release.clone(),
        repository: args.repository.clone(),
    };
    let (rows, resolved) = read_schedules(&pipeline, &files)?;
    let unscheduled: Vec<String> = pipeline
        .models
        .iter()
        .filter(|(key, model)| {
            !model.disabled && built(model.kind) && !resolved.schedules.contains_key(*key)
        })
        .map(|(key, _)| key.clone())
        .collect();
    let workflows: Vec<ScheduledWorkflow> = rows
        .into_iter()
        .zip(resolved.workflows)
        .map(|(row, resolution): (WorkflowConfig, _)| ScheduledWorkflow {
            cron: row.cron,
            time_zone: row.time_zone,
            tags: row.tags,
            targets: row.targets,
            include_dependencies: row.include_dependencies,
            include_dependents: row.include_dependents,
            resolution,
        })
        .collect();
    let mut gates = Vec::new();
    for wanted in &args.fail_on {
        gates.push(match wanted {
            ScheduleGate::Unresolved => {
                let count = workflows
                    .iter()
                    .filter(|w| unresolved(&w.resolution))
                    .count();
                gate(
                    "unresolved",
                    count,
                    format!("{count} production schedule(s) could not be resolved completely"),
                )
            }
            ScheduleGate::Unscheduled => gate(
                "unscheduled",
                unscheduled.len(),
                format!("{} model(s) are run by no schedule", unscheduled.len()),
            ),
        });
    }
    Ok(Envelope::new(
        Command::Schedules,
        SchedulesOutput {
            workflows,
            models: resolved.schedules,
            unscheduled,
            releases_assumed: args.releases.is_none(),
            gates,
            unread: read_gaps(&pipeline),
            resolution: pipeline.input_resolution(),
        },
    ))
}

fn unresolved(workflow: &WorkflowResolution) -> bool {
    match workflow.status {
        ScheduleStatus::MissingRelease | ScheduleStatus::AmbiguousRelease => true,
        ScheduleStatus::Resolved => {
            !workflow.unmatched_targets.is_empty() || !workflow.ambiguous_targets.is_empty()
        }
        ScheduleStatus::Inactive | ScheduleStatus::OtherRepository => false,
    }
}

// ------------------------------------------------------------------ requests

/// One command on a project's settings files.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DataformFilesRequest {
    /// [`sqlx_config_show`].
    ConfigShow {
        project_dir: PathBuf,
        selection: Option<String>,
        files: Vec<String>,
    },
    /// [`sqlx_config_edit`].
    ConfigEdit(SqlxConfigEditArgs),
    /// [`schedules`].
    Schedules(ScheduleArgs),
}

impl DataformFilesRequest {
    pub(crate) fn run(&self, pretty: bool) -> Output {
        match self {
            Self::ConfigShow {
                project_dir,
                selection,
                files,
            } => Output::document(
                sqlx_config_show(project_dir, selection.as_deref(), files),
                pretty,
            ),
            Self::ConfigEdit(args) => gated(
                sqlx_config_edit(args),
                |r: &SqlxConfigEditOutput| r.gates.as_slice(),
                pretty,
            ),
            Self::Schedules(args) => gated(
                schedules(args),
                |r: &SchedulesOutput| r.gates.as_slice(),
                pretty,
            ),
        }
    }
}
