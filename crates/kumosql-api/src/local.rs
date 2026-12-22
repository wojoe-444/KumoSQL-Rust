//! Offline adapters. Keep the index, snapshots and MCP project in memory for one request.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use kumosql_assets::asset_index::{ingest, AssetIndex};
use kumosql_mcp::{Project, Tool};
use kumosql_pipeline::{InputResolution, SchemaFile};
use kumosql_refactor::change_report::{
    build_change_report, unread_definition_files, ReportOptions,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::git_input;
use super::SnapshotSource;
use super::{
    load_project_with, load_schema, require_file, CliError, Command, Envelope, ErrorKind,
    McpCallInputs,
};
use kumosql_analysis::baseline::{GateResult, Offender};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AssetKind {
    Tableau,
    Notebook,
}

#[derive(Debug, Serialize)]
pub struct AssetReferences {
    pub kind: AssetKind,
    pub files: u64,
    pub references: Vec<TableReference>,
    pub unknown: Vec<ScanGap>,
}

#[derive(Debug, Serialize)]
pub struct TableReference {
    pub table: String,
    pub relation: String,
    pub file: String,
    /// File and data source or one-based cell number.
    pub actor: String,
    pub origin: String,
    pub confidence: String,
}

#[derive(Debug, Serialize)]
pub struct ScanGap {
    pub file: String,
    pub what: String,
}

/// Scan a single workbook or notebook, or a folder of the selected kind.
pub fn scan_assets(kind: AssetKind, path: &Path) -> Result<Envelope<AssetReferences>, CliError> {
    scan_assets_with(kind, path, None, None)
}

/// [`scan_assets`] with the project and dataset of the names in notebook SQL that have none.
pub fn scan_assets_with(
    kind: AssetKind,
    path: &Path,
    project: Option<&str>,
    dataset: Option<&str>,
) -> Result<Envelope<AssetReferences>, CliError> {
    if matches!(kind, AssetKind::Tableau) && (project.is_some() || dataset.is_some()) {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "--project and --dataset are for notebooks: a workbook names the project and dataset of its tables",
        ));
    }
    for (value, flag) in [(project, "--project"), (dataset, "--dataset")] {
        if value.is_some_and(|v| v.trim().is_empty()) {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                format!("{flag} is empty"),
            ));
        }
    }
    let (suffixes, count): (&[&str], _) = match kind {
        AssetKind::Tableau => (&["twb", "twbx"], "workbooks"),
        AssetKind::Notebook => (&["ipynb"], "notebooks"),
    };
    if !path.is_dir() {
        require_file(path, "asset")?;
        let ext = path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or_default();
        if !suffixes
            .iter()
            .any(|suffix| ext.eq_ignore_ascii_case(suffix))
        {
            return Err(CliError::new(
                ErrorKind::BadInput,
                "unexpected file extension for this asset kind",
            ));
        }
    }
    let mut index = AssetIndex::in_memory();
    // Resolve an explicitly named link before deriving relative file labels.
    let paths = [kumosql_assets::fsutil::absolute(path)];
    let summary = match kind {
        AssetKind::Tableau => ingest::ingest_workbooks(&mut index, &paths),
        AssetKind::Notebook => ingest::ingest_notebooks(
            &mut index,
            &paths,
            project.unwrap_or_default(),
            dataset.unwrap_or_default(),
        ),
    }
    .map_err(|_| CliError::new(ErrorKind::NotReadable, "the assets could not be scanned"))?;

    // The index also holds absolute paths, timestamps and raw parser errors. Keep
    // only the stable reference fields and the location of each coverage gap.
    let references = index
        .data
        .edges
        .into_values()
        .map(|edge| TableReference {
            table: edge.asset,
            relation: edge.relation,
            file: edge.path,
            actor: edge.actor,
            origin: edge.origin,
            confidence: edge.confidence,
        })
        .collect();
    let unknown = index
        .data
        .gaps
        .into_values()
        .map(|gap| ScanGap {
            file: gap.scope.trim_start_matches("file:").to_owned(),
            what: gap.what,
        })
        .collect();
    Ok(Envelope::new(
        Command::Assets,
        AssetReferences {
            kind,
            files: summary[count].as_u64().unwrap_or_default(),
            references,
            unknown,
        },
    ))
}

/// `kumosql catalog import`: a `kumosql/catalog/v1` catalog imported from local OpenMetadata
/// entity documents, with what was not carried into it.
#[derive(Debug, Serialize)]
pub struct CatalogImport {
    /// The format read: `openmetadata`.
    pub source: &'static str,
    #[serde(flatten)]
    pub import: kumosql_assets::OpenMetadataImport,
}

/// Import OpenMetadata entity documents (JSON or YAML files, or folders of them) into a
/// `kumosql/catalog/v1` catalog. Reads only the paths given; nothing is fetched over the network
/// and nothing is written.
pub fn catalog_import(paths: &[PathBuf]) -> Result<Envelope<CatalogImport>, CliError> {
    use kumosql_assets::semantic_catalog::CatalogError;
    if paths.is_empty() {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "give at least one OpenMetadata file or folder",
        ));
    }
    for path in paths {
        if !path.exists() {
            return Err(CliError::new(
                ErrorKind::NotFound,
                format!(
                    "the OpenMetadata input {} does not exist",
                    super::display_name(path)
                ),
            ));
        }
    }
    let import = kumosql_assets::import_openmetadata_paths(paths).map_err(|error| match error {
        CatalogError::Io { path, .. } => CliError::new(
            ErrorKind::NotReadable,
            format!("the OpenMetadata input {path} could not be read"),
        ),
        CatalogError::UnsupportedExtension { path } => CliError::new(
            ErrorKind::BadInput,
            format!("the OpenMetadata input {path} is not a .json, .yaml or .yml file"),
        ),
        // The parser's message names the file and a line and column only.
        CatalogError::Parse { message, .. } => CliError::new(ErrorKind::BadInput, message),
        _ => CliError::new(
            ErrorKind::BadInput,
            "the OpenMetadata input could not be imported",
        ),
    })?;
    Ok(Envelope::new(
        Command::CatalogImport,
        CatalogImport {
            source: "openmetadata",
            import,
        },
    ))
}

// Project the library report onto stable, structured evidence. Parser messages,
// proof details and counterexamples can contain fragments of the input.
#[derive(Debug, Serialize)]
pub struct ChangeReport {
    pub changes: Vec<ModelChange>,
    pub diagnostics: Vec<SnapshotDiagnostic>,
    /// How many actions of each snapshot were resolved from a compiled graph and how many from
    /// raw files.
    pub resolution: SnapshotResolution,
    /// Where each side was read from: a folder, or a git revision with its commit id.
    pub snapshots: Snapshots,
    /// New members of metric clusters and members whose definition now differs from the rest of
    /// their cluster, with the cluster and the new kinds of difference (`metrics consistency`
    /// shows the whole cluster). Empty `findings` when nothing of the kind changed.
    pub metric_consistency: kumosql_analysis::metrics::MetricChanges,
    /// Readers outside the project (from `--usage`) of tables that neither snapshot has: reported
    /// so they are not lost. Absent without usage or when every reader's table is known.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmatched_external_consumers: Vec<Value>,
    /// The CI gates asked for (`--fail-on behavior_change`), each with its verdict. Absent
    /// without gates. A tripped gate sets the exit status 3; the report is printed in full.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<GateResult>,
}

/// The gates of `change-report`: protected outputs must not change behavior.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangeGates {
    /// `--fail-on behavior_change`: a protected output whose model is classified
    /// `behavior_change` trips the gate.
    pub fail_on_behavior_change: bool,
    /// Schema name globs of protected outputs (config `protected.schemas`).
    pub protect_schemas: Vec<String>,
    /// Table or model name globs of protected outputs (config `protected.names`).
    pub protect_names: Vec<String>,
}

/// Where the two sides of a comparison were read from.
#[derive(Debug, Clone, Serialize)]
pub struct Snapshots {
    pub base: SnapshotSource,
    pub head: SnapshotSource,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct SnapshotResolution {
    pub base: InputResolution,
    pub head: InputResolution,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ModelChange {
    pub model: String,
    /// The project-relative file of the model (head, or base for a removed model).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// The 1-based line of `file` where head first differs from base (1 for an added model);
    /// only when both files could be read, so never a line of compiled SQL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    pub kind: String,
    pub verification: Verification,
    pub consumers: Value,
    pub cost: Value,
    /// With cost inputs: the model's estimated bytes, slot time and money `before` and `after`,
    /// each with its source or the input that is missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_estimate: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract: Option<Value>,
    /// Execution-relevant parts that changed besides the full-refresh query, by name only
    /// (`disabled`, `incremental_query`, `merge_key`, ...); never their SQL.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub definition_changed: Vec<String>,
    /// Readers outside the project that the change reaches (from `--usage`), by type, with the
    /// columns they read and why they are listed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub external_consumers: Vec<Value>,
    /// Exactly one of `config_only`, `refactor`, `behavior_change` and `unclassified` for a
    /// modified model; absent for an added or removed one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    /// The evidence for `class`: what changed, the assumption categories of a proof, the
    /// affected columns and rows with the predicate diff, or the typed `unknown_reason`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class_evidence: Option<Value>,
    /// A condition that covers every difference of an unproven change, when one was found that the
    /// class evidence does not state: rows that satisfy it may still be equal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub except_when: Option<ExceptWhen>,
    /// With `--overlaps`: the tables of the head that already compute what this added or modified
    /// model computes, as `kumosql overlap` reports them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlaps: Option<Value>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ExceptWhen {
    /// The condition, over the columns of `tables`.
    pub sql: String,
    pub tables: Vec<String>,
    /// Whether every row that satisfies the condition differs.
    pub exact: bool,
    pub description: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Verification {
    pub label: String,
    pub checks: Vec<Check>,
    /// For an unproven label: why, where, and what would settle it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown_reason: Option<kumosql_prover::VerdictReason>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Check {
    pub kind: String,
    pub outcome: String,
}

#[derive(Debug, Serialize)]
pub struct SnapshotDiagnostic {
    pub snapshot: String,
    pub asset: String,
    pub code: String,
}

/// Compare local Dataform folders. No Git operations or write paths are involved.
pub fn change_report(
    base: &Path,
    head: &Path,
    schema: Option<&Path>,
) -> Result<Envelope<ChangeReport>, CliError> {
    change_report_with_schema(
        base,
        head,
        None,
        None,
        None,
        load_schema(schema)?.as_ref(),
        &[],
        &crate::CostOptions::default(),
        None,
        &ChangeGates::default(),
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn change_report_with_schema(
    base: &Path,
    head: &Path,
    base_compiled: Option<&Path>,
    head_compiled: Option<&Path>,
    repo: Option<&Path>,
    schema: Option<&SchemaFile>,
    usage: &[PathBuf],
    cost: &crate::CostOptions,
    costs: Option<&Path>,
    gates: &ChangeGates,
    overlaps: bool,
) -> Result<Envelope<ChangeReport>, CliError> {
    if gates.fail_on_behavior_change
        && gates.protect_schemas.is_empty()
        && gates.protect_names.is_empty()
    {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "--fail-on behavior_change needs protected outputs: set protected.schemas or protected.names in kumosql.yaml, or give --protect-schema or --protect-name",
        ));
    }
    let usage = crate::load_usage_opt(usage)?;
    let cost_context = cost.context()?;
    let anchors = git_input::Anchors::new(repo, &[base, head]);
    let mut base_side = git_input::load_side(base, &anchors, schema, base_compiled)?;
    let mut head_side = git_input::load_side(head, &anchors, schema, head_compiled)?;
    crate::project_scan::add_views(&mut base_side.pipeline)?;
    crate::project_scan::add_views(&mut head_side.pipeline)?;
    crate::project_scan::add_known_lineage(&mut base_side.pipeline)?;
    crate::project_scan::add_known_lineage(&mut head_side.pipeline)?;
    let snapshots = Snapshots {
        base: base_side.source.clone(),
        head: head_side.source.clone(),
    };
    let options = ReportOptions {
        base_root: base_side.root.as_deref(),
        head_root: head_side.root.as_deref(),
        base_texts: base_side.texts.as_ref(),
        head_texts: head_side.texts.as_ref(),
        generated_at: Some(String::new()),
        skip_overlaps: !overlaps,
        usage: usage.as_ref(),
        costs: crate::cost_options::supplied_costs(
            costs,
            [&head_side.pipeline, &base_side.pipeline],
        )?,
        cost_inputs: cost_context.as_ref(),
        explain_differences: true,
        ..Default::default()
    };
    let (base, head) = (base_side.pipeline, head_side.pipeline);
    let mut report = build_change_report(&base, &head, &options);
    let resolution = SnapshotResolution {
        base: base.input_resolution(),
        head: head.input_resolution(),
    };
    // Use diagnostic codes from both pipelines instead of the free-form messages.
    // A masked Dataform expression can be on either side, so each side names its own.
    let changes = head.restore_masked(base.restore_masked(report["changes"].take()));
    let mut changes: Vec<ModelChange> = serde_json::from_value(changes)
        .map_err(|_| CliError::internal("the change report has an unexpected shape"))?;
    for change in &mut changes {
        // an exact condition is part of the evidence for the class
        let stated = change.class_evidence.as_ref();
        if stated.is_some_and(|evidence| evidence.get("difference_surface").is_some()) {
            change.except_when = None;
        }
    }
    let unmatched_external_consumers = report["unmatched_external_consumers"]
        .take()
        .as_array()
        .cloned()
        .unwrap_or_default();
    let diagnostics = snapshot_diagnostics(&base, &head);
    let metric_consistency = kumosql_analysis::metrics::metric_consistency_changes(
        &base,
        &head,
        &metric_options(&crate::project_scan::configured_metrics()),
    );
    let metric_consistency = head.restore_masked(base.restore_masked(metric_consistency));
    let gate_results = if gates.fail_on_behavior_change {
        vec![behavior_change_gate(&base, &head, &changes, gates)]
    } else {
        Vec::new()
    };
    Ok(Envelope::new(
        Command::ChangeReport,
        ChangeReport {
            changes,
            diagnostics,
            resolution,
            snapshots,
            metric_consistency,
            unmatched_external_consumers,
            gates: gate_results,
        },
    ))
}

/// The code of a file whose actions could not all be read (see
/// [`kumosql_refactor::change_report::unread_definition_files`]).
const UNREAD_DEFINITIONS: &str = "unread_definitions";

/// What the loader could not read of each side, by code instead of the free-form messages.
pub(crate) fn snapshot_diagnostics(
    base: &kumosql_pipeline::Pipeline,
    head: &kumosql_pipeline::Pipeline,
) -> Vec<SnapshotDiagnostic> {
    let mut diagnostics = Vec::new();
    for (snapshot, pipeline) in [("base", base), ("head", head)] {
        for diagnostic in pipeline.all_diagnostics() {
            diagnostics.push(SnapshotDiagnostic {
                snapshot: snapshot.to_owned(),
                asset: diagnostic.model,
                code: diagnostic.code,
            });
        }
    }
    for (snapshot, path) in unread_definition_files(base, head) {
        diagnostics.push(SnapshotDiagnostic {
            snapshot: snapshot.to_owned(),
            asset: path.to_owned(),
            code: UNREAD_DEFINITIONS.to_owned(),
        });
    }
    diagnostics
}

/// The comparison settings of the `metrics:` section of `kumosql.yaml`, as `metrics candidates`
/// reads them: the split threshold follows a raised pair threshold unless it is set too.
fn metric_options(
    config: &crate::MetricsConfig,
) -> kumosql_analysis::metrics::MetricCandidateOptions {
    let defaults = kumosql_analysis::metrics::MetricCandidateOptions::default();
    let pair_threshold = config
        .candidate_threshold
        .unwrap_or(defaults.pair_threshold);
    kumosql_analysis::metrics::MetricCandidateOptions {
        pair_threshold,
        split_threshold: config
            .split_threshold
            .unwrap_or(defaults.split_threshold)
            .max(pair_threshold),
        abbreviations: config.abbreviations.clone(),
        ..defaults
    }
}

/// The model name a change is listed under: `schema.name`, else the model key.
pub(crate) fn change_name(model: &kumosql_pipeline::Model) -> String {
    let target = &model.target;
    let short = [&target.schema, &target.name]
        .iter()
        .filter(|p| !p.is_empty())
        .map(|p| p.as_str())
        .collect::<Vec<_>>()
        .join(".");
    if short.is_empty() {
        model.key()
    } else {
        short
    }
}

/// `--fail-on behavior_change`: the protected outputs whose model is classified `behavior_change`.
fn behavior_change_gate(
    base: &kumosql_pipeline::Pipeline,
    head: &kumosql_pipeline::Pipeline,
    changes: &[ModelChange],
    gates: &ChangeGates,
) -> GateResult {
    // Head wins: a model that is in both snapshots is protected by its head name.
    let mut by_name = std::collections::BTreeMap::new();
    for (key, model) in base.models.iter().chain(head.models.iter()) {
        by_name.insert(change_name(model), (key, model));
    }
    let mut offenders = Vec::new();
    for change in changes {
        if change.class.as_deref() != Some("behavior_change") {
            continue;
        }
        let Some((key, model)) = by_name.get(&change.model) else {
            continue;
        };
        let why = kumosql_refactor::project_reduction::keep_set::protected_evidence(
            key,
            &model.target.schema,
            &model.target.name,
            &gates.protect_schemas,
            &gates.protect_names,
        );
        if why.is_empty() {
            continue;
        }
        offenders.push(Offender {
            subject: format!("model:{}", change.model),
            baseline: None,
            current: None,
            delta: None,
            detail: Some(format!("class behavior_change; {}", why.join("; "))),
        });
    }
    offenders.sort_by(|a, b| a.subject.cmp(&b.subject));
    let names: Vec<String> = offenders
        .iter()
        .map(|o| o.subject.trim_start_matches("model:").to_string())
        .collect();
    GateResult {
        gate: "behavior_change".to_string(),
        passed: offenders.is_empty(),
        measured: offenders.len() as f64,
        threshold: 0.0,
        message: if offenders.is_empty() {
            "no protected output changed behavior".to_string()
        } else {
            format!(
                "{} protected output(s) changed behavior: {}",
                offenders.len(),
                names.join(", ")
            )
        },
        offenders,
    }
}

/// A tool's arguments can come from a caller-owned JSON string or an explicit file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ToolArguments {
    #[default]
    Empty,
    File(PathBuf),
    Json(String),
}

impl ToolArguments {
    fn parse(&self) -> Result<Value, CliError> {
        let value: Value = match self {
            Self::Empty => return Ok(Value::Object(Default::default())),
            Self::File(path) => {
                require_file(path, "arguments file")?;
                let bytes = kumosql_pipeline::fs_paths::read(path).map_err(|_| {
                    CliError::new(ErrorKind::NotReadable, "cannot read the arguments file")
                })?;
                let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
                serde_json::from_slice(bytes)
            }
            Self::Json(text) => {
                let text = text.strip_prefix('\u{feff}').unwrap_or(text);
                serde_json::from_str(text)
            }
        }
        .map_err(|_| CliError::new(ErrorKind::BadInput, "invalid JSON in tool arguments"))?;
        if !value.is_object() {
            return Err(CliError::new(
                ErrorKind::BadInput,
                "tool arguments must be a JSON object",
            ));
        }
        Ok(value)
    }
}

// A closed list shared by discovery and calls. Every tool here runs on the loaded project, the
// request arguments and the inputs the caller names ([`McpCallInputs`]) without starting a
// subprocess: a call has no warehouse, so the tools that can ask BigQuery (`check_query`,
// `profile_table`, `join_profile`) only answer offline, and no project folder, so they read inline
// rows and no file or DuckDB database. `references` answers from a saved asset index and
// `crosswalk_lookup` from a data folder, so each needs that input. Left out are the tools that are
// commands of their own (`suggest_tests`, `shared_core`, `report_map`). Only the semantic tools (`check_fd_contracts`, `check_stand_ins`, `semantic_coverage`,
// `cube_plan`) read files: the ones their path arguments name inside the project folder, and the
// configured `semantic:` paths of `kumosql.yaml` (bounded in size; nothing is written).
fn local_tools() -> impl Iterator<Item = Tool> {
    kumosql_mcp::tools::all()
        .into_iter()
        .map(|mut tool| {
            // true of these calls, whatever the server can do with a warehouse
            tool.open_world = false;
            tool
        })
        .filter(|tool| {
            matches!(
                tool.name,
                "describe_table"
                    | "trace_column"
                    | "impact"
                    | "find_existing"
                    | "find_tables"
                    | "compare_queries"
                    | "check_query"
                    | "profile_table"
                    | "join_profile"
                    | "list_tables"
                    | "clean_query"
                    | "rewrite_query"
                    | "fix_query"
                    | "format_query"
                    | "convert_to_sqlx"
                    | "project_checks"
                    | "rows_filtered"
                    | "deployed_status"
                    | "writers"
                    | "readers"
                    | "freshness"
                    | "owner"
                    | "where_defined"
                    | "references"
                    | "crosswalk_lookup"
                    | "check_malloy"
                    | "metric_consistency"
                    | "reconcile_summary"
                    | "rules_list"
                    | "check_fd_contracts"
                    | "check_stand_ins"
                    | "semantic_coverage"
                    | "cube_plan"
            )
        })
}

fn allowed_arg_names(tool: &Tool) -> Vec<&'static str> {
    let mut names: Vec<&'static str> = tool.properties.iter().map(|(n, _)| *n).collect();
    names.extend(["max_bytes", "offset", "cursor"]);
    names
}

/// Map a [`kumosql_mcp::ToolError`] from argument checking into a safe structural message that
/// never echoes caller-supplied keys, SQL or identifiers.
fn sanitize_check_error(tool: &Tool, err: &kumosql_mcp::ToolError) -> String {
    let msg = err.message.as_str();
    if msg == "arguments must be an object" {
        return "tool arguments must be a JSON object".into();
    }
    if msg == "pass cursor or offset, not both"
        || msg.starts_with("cursor is not one that ")
        || msg.starts_with("inline input exceeds ")
    {
        return msg.to_string();
    }
    if msg.starts_with("unknown argument ") {
        let names = allowed_arg_names(tool);
        return format!(
            "unknown argument; allowed arguments for {}: {}",
            tool.name,
            names.join(", ")
        );
    }
    if let Some(rest) = msg.strip_prefix("missing argument ") {
        let unquoted = rest.trim_matches('"');
        if let Some(name) = tool.required.iter().copied().find(|n| *n == unquoted) {
            return format!("missing required argument: {name}");
        }
        return "missing required argument (see the tool's inputSchema)".into();
    }
    if let Some(rest) = msg.strip_prefix("argument \"") {
        if let Some((name, _)) = rest.split_once("\" ") {
            if allowed_arg_names(tool).contains(&name) {
                return msg.to_string();
            }
        }
    }
    "invalid tool arguments (see the tool's inputSchema)".into()
}

/// Map a [`kumosql_mcp::ToolError`] from tool execution into a safe structural message that never
/// echoes private SQL, table names, column names, predicates or file paths.
fn sanitize_run_error(err: &kumosql_mcp::ToolError) -> String {
    let msg = err.message.as_str();
    if msg.starts_with("no single table matches ") {
        let multiple = err
            .extra
            .get("candidates")
            .and_then(kumosql_mcp::J::as_array)
            .is_some_and(|a| a.len() > 1);
        return if multiple {
            "ambiguous table name; pass dataset.table or the full table key".into()
        } else {
            "no single table matches the requested name; pass dataset.table or the full table key"
                .into()
        };
    }
    if msg.starts_with("no table named ") {
        return "table not found in this project".into();
    }
    if msg.starts_with("the columns of ") && msg.ends_with(" are not known") {
        return "the requested table's columns are not known (pass --schema if it is a source)"
            .into();
    }
    if msg.contains(" has no column ") {
        return "column not found on the requested table".into();
    }
    if msg.starts_with("no table in the index has a column named ") {
        return "no table of this project has that column".into();
    }
    if msg.ends_with("readers outside its project cannot be told apart") {
        return "the table is known only without its project, so outside_project cannot be answered"
            .into();
    }
    if msg.ends_with(" is not a table name") {
        return "the name is not a table name".into();
    }
    if msg == "this server has no project folder to read files from" {
        return "file and duckdb inputs are not available here (use kumosql mcp serve)".into();
    }
    if msg.ends_with(" is not a column name (or left=right pair)") {
        return "keys must be plain column names or left=right pairs".into();
    }
    if msg.starts_with("inline data exceeds ")
        || msg.starts_with("provide two nonempty arrays with at most ")
        || msg.starts_with("use 1 to ")
        || msg.starts_with("top must be from 1 to ")
        || msg.starts_with("at most ") && msg.ends_with(" key columns")
    {
        return msg.to_string();
    }
    if msg.starts_with("no table of kind ") {
        return "no table of the requested kind in this project".into();
    }
    if msg == "missing argument 'need'" {
        return "missing required argument: need (or pass has_columns)".into();
    }
    if msg.starts_with("has_columns takes two to ") {
        return msg.to_string();
    }
    if msg.starts_with("term must be one column name") {
        return "term must be a single column name".into();
    }
    if msg == kumosql_mcp::tools::semantic_files::NO_FOLDERS
        || msg == kumosql_mcp::tools::semantic_files::NOT_PERMITTED
        || msg.starts_with("a file is larger than ")
        || msg.ends_with(" is not valid JSON or YAML")
        || msg.ends_with(" must be a list of dashboards, each {name, tables, metrics}")
    {
        return msg.to_string();
    }
    if let Some(rest) = msg.strip_prefix(CUBE_PLAN_ERROR) {
        // the planner's messages name files by their last part and quote no file text
        return format!("{CUBE_PLAN_ERROR}{rest}");
    }
    if msg == "no Malloy model to check" {
        return "no Malloy source to check; pass text=...".into();
    }
    if msg.contains("time_limit") {
        return "time_limit is out of range".into();
    }
    if matches!(
        msg,
        "the need is too long (500 characters at most)"
            | "the need has no searchable words"
            | "has_columns is not combined with need or column"
            | "give exactly one of table, sql, expression and term"
            | "pass a column or a predicate"
            | "the predicate is not valid SQL"
            | "the predicate must be one simple condition"
            | "the predicate depends on the time it runs"
            | "the predicate names no column"
            | "the predicate cannot name a field inside a STRUCT column"
            | "pass exactly one of sql and table"
            | "supply SQL to fix"
            | "supply SQL to format"
            | "supply SQL to convert"
            | "supply a SELECT query body"
            | "the query is too long"
            | "the facts are too long"
            | "the SQL is too long (100,000 bytes at most)"
            | "invalid unique keys"
            | "facts must be a JSON object mapping table names to {unique_keys, not_null, functional_dependencies}"
            | "pass a nonempty list of distinct rewrite rules"
            | "this project's files are not available to read"
            | "file paths are not available in offline mode"
            | "cannot read the SQLX blocks"
            | "cannot read SQLX interpolation"
            | "could not finish fixing the query"
            | "contract text is not valid JSON"
            | "catalog_text is not a valid kumosql/catalog/v1 document"
            | "coverage profile must be a valid JSON object"
            | "coverage profile metrics must contain only finite numbers"
            | "at most 100 contracts may be checked in one call"
            | "text exceeds 262144 bytes"
            | "pass text or paths, not both"
            | "no output spec to plan"
            | "no Malloy models folder to plan over"
            | "project_dir is not a folder"
            | "project_dir could not be read as a Dataform project"
            | "bi_dashboards must name a file"
            | "bi_dashboards_text exceeds 262144 bytes"
            | "a configured semantic.contracts path does not exist"
            | "a configured semantic.output_specs path does not exist"
            | "the configured semantic.models path does not exist"
            | "the configured semantic.catalog path does not exist"
            | "a configured semantic.logical_tables path does not exist"
            | "the catalog is not a valid kumosql/catalog/v1 document"
            | "a folder could not be read"
            | "a file could not be read"
            | "at most 1000 contracts may be checked in one call"
            | "at most 1000 files may be read in one call"
            | "facts exceeds 262144 bytes"
            | "malloy_text exceeds 262144 bytes"
            | "catalog_text exceeds 262144 bytes"
            | "profile_text exceeds 262144 bytes"
            | "the query is too long (50,000 characters at most)"
            | "dry_run needs an explicit project"
            | "project is only used with dry_run=true"
            | "refresh is only used with dry_run=true"
            | "top_values must be from 0 to 10"
            | "inline data cannot be combined with file, duckdb, project, run=true or save=true"
            | "give the inline table a name"
            | "provide nonblank data with format"
            | "inline data requires format"
            | "could not profile inline data"
            | "run=true needs an explicit project"
            | "keys names no column"
            | "split_by is one column name, optionally left.column or right.column"
            | "expected row objects"
            | "inline keys and split_by need scalar values with integers in the INT64 range"
            | "ambiguous column names in inline rows"
            | "a key or split_by column is missing from the inline rows"
            | "left_rows and right_rows go together"
            | "inline rows cannot be combined with table names, files, duckdb, project or run"
            | "could not profile the inline join"
            | "left and right are required for table and file joins"
            | "missing name"
            | "missing column"
            | "result cannot be combined with file or table"
            | "result is not a reconciliation or rules-check result"
            | "that rules file is outside the project folder"
            | "no such rules file"
            | "that result file is outside the project folder"
            | "no such result file"
    ) {
        return msg.to_string();
    }
    "the tool could not resolve the request in this project".into()
}

#[derive(Debug, Serialize)]
pub struct McpTools {
    pub tools: Vec<Value>,
}

/// Discover exactly the tools available to [`mcp_call`], without loading a project.
pub fn mcp_tools() -> Envelope<McpTools> {
    let tools = local_tools().map(|tool| tool.definition()).collect();
    Envelope::new(Command::McpTools, McpTools { tools })
}

#[derive(Debug, Serialize)]
pub struct McpCall {
    pub tool: &'static str,
    pub result: kumosql_mcp::J,
}

/// Check arguments and render a bounded answer without starting a server, opening
/// its cache or installing its log handler. A tool error may quote private input.
pub fn mcp_call(
    project_dir: &Path,
    name: &str,
    arguments: &ToolArguments,
    schema: Option<&Path>,
) -> Result<Envelope<McpCall>, CliError> {
    mcp_call_with_semantic(
        project_dir,
        name,
        arguments,
        schema,
        &crate::SemanticPaths::default(),
    )
}

/// [`mcp_call`] with semantic-layer defaults ([`crate::resolve_semantic`], usually the
/// `semantic:` key of `kumosql.yaml`): the semantic tools read them when a call names no input
/// of its own. Path arguments of a call may name files inside `project_dir` or inside the
/// configured paths.
pub fn mcp_call_with_semantic(
    project_dir: &Path,
    name: &str,
    arguments: &ToolArguments,
    schema: Option<&Path>,
    semantic: &crate::SemanticPaths,
) -> Result<Envelope<McpCall>, CliError> {
    mcp_call_with_inputs(
        project_dir,
        name,
        arguments,
        schema,
        semantic,
        &McpCallInputs::default(),
    )
}

/// [`mcp_call_with_semantic`] with the files and folders `mcp serve` reads beside the project
/// ([`McpCallInputs`]). Everything is read locally and nothing is written.
pub fn mcp_call_with_inputs(
    project_dir: &Path,
    name: &str,
    arguments: &ToolArguments,
    schema: Option<&Path>,
    semantic: &crate::SemanticPaths,
    inputs: &McpCallInputs,
) -> Result<Envelope<McpCall>, CliError> {
    mcp_call_inner(project_dir, name, arguments, semantic, inputs, || {
        Ok(load_schema(schema)?.map(Cow::Owned))
    })
}

pub(crate) fn mcp_call_with_schema(
    project_dir: &Path,
    name: &str,
    arguments: &ToolArguments,
    schema: Option<&SchemaFile>,
    inputs: &McpCallInputs,
) -> Result<Envelope<McpCall>, CliError> {
    let semantic = crate::project_scan::configured_semantic();
    mcp_call_inner(project_dir, name, arguments, &semantic, inputs, || {
        Ok(schema.map(Cow::Borrowed))
    })
}

/// The MCP inputs that carry `semantic` to the semantic tools, with `project_dir` as a folder
/// their path arguments may name files in, and [`mcp_cube_planner`] for `cube_plan`.
pub fn mcp_semantic_inputs(
    project_dir: &Path,
    semantic: &crate::SemanticPaths,
) -> kumosql_mcp::Inputs {
    kumosql_mcp::Inputs {
        semantic: kumosql_mcp::SemanticInputs {
            models: semantic.models.clone(),
            output_specs: semantic.output_specs.clone(),
            contracts: semantic.contracts.clone(),
            catalog: semantic.catalog.clone(),
            logical_tables: semantic.logical_tables.clone(),
            ignore: semantic.ignore.clone(),
            roots: vec![project_dir.to_path_buf()],
        },
        cube_planner: Some(mcp_cube_planner),
        ..kumosql_mcp::Inputs::default()
    }
}

/// The prefix of a `cube_plan` planning error.
const CUBE_PLAN_ERROR: &str = "the cube plan failed: ";

/// The planner of the MCP `cube_plan` tool ([`kumosql_mcp::CubePlanner`]):
/// [`crate::cube_plan_output_specs_with_options`] over the call's output specs and models
/// folder, with no cost inputs and no existing cubes. Returns the `kumosql/cube-plan/v1` report,
/// or the error message (which names files by their last part only).
pub fn mcp_cube_planner(call: &kumosql_mcp::CubePlanCall) -> Result<Value, String> {
    let policy = match call.policy.as_deref() {
        None => None,
        Some(name) => Some(
            [
                crate::ContractPolicy::Strict,
                crate::ContractPolicy::Analysis,
                crate::ContractPolicy::Contractual,
                crate::ContractPolicy::Exploratory,
            ]
            .into_iter()
            .find(|p| p.as_str() == name)
            .ok_or_else(|| format!("{CUBE_PLAN_ERROR}unknown policy"))?,
        ),
    };
    let defaults = crate::ExistingCubeOptions::default();
    let existing = crate::ExistingCubeOptions {
        schema: call.schema.clone(),
        project: defaults.project,
        schemas: defaults.schemas,
        names: defaults.names,
        tags: defaults.tags,
        emit_sqlx: defaults.emit_sqlx,
        compiled: defaults.compiled,
        from_models: defaults.from_models,
    };
    let envelope = crate::cube_plan_output_specs_with_options(
        call.request.as_deref(),
        &call.outputs,
        Some(&call.model),
        &call.ignore,
        call.contracts.as_deref(),
        policy,
        &crate::CostOptions::default(),
        &existing,
    )
    .map_err(|e| format!("{CUBE_PLAN_ERROR}{}", e.message))?;
    serde_json::to_value(&envelope.report).map_err(|_| format!("{CUBE_PLAN_ERROR}internal error"))
}

/// The project of one call, joined with the inputs beside it. The loaders' own errors can quote
/// what a file holds, so an unreadable input is named by its flag only.
pub(crate) fn call_project(
    project_dir: &Path,
    schema: Option<&SchemaFile>,
    semantic: &crate::SemanticPaths,
    inputs: &McpCallInputs,
) -> Result<Project, CliError> {
    let (mut settings, _, mcp_inputs) =
        crate::mcp_serve::session_parts(&inputs.serve_options(project_dir, semantic))?;
    // a call names no file or DuckDB database of the project folder: `mcp serve` reads those
    settings.root = None;
    let mut pipeline = load_project_with(project_dir, schema, inputs.compiled.as_deref())?;
    if !inputs.job_sql.is_empty() {
        let jobs = inputs
            .job_sql
            .iter()
            .map(|path| crate::lineage::read_jobs(path, "--job-sql"))
            .collect::<Result<Vec<_>, _>>()?;
        pipeline = kumosql_pipeline::job_sql::with_jobs(&pipeline, &jobs);
    }
    crate::project_scan::add_views(&mut pipeline)?;
    crate::project_scan::add_known_lineage(&mut pipeline)?;
    if let Some(path) = &inputs.boundary {
        // a tool would answer with the problem only when it needs the file
        kumosql_pipeline::boundary::read_boundary_file(path)
            .and_then(|spec| kumosql_pipeline::boundary::build_boundary(spec, &pipeline))
            .map_err(|e| CliError::new(ErrorKind::BadInput, e.to_string()))?;
    }
    if inputs.reads_data_folder() {
        // a view the saved catalog lists stops a trace as a view, not as a plain table
        kumosql_pipeline::view_definitions::remember_catalog_types(
            &mut pipeline,
            &kumosql_mcp::context::saved_catalog(&mcp_inputs),
        );
    }
    if let Some(path) = &inputs.column_attributes {
        crate::parity_core::apply_column_attributes(&mut pipeline, path)?;
    }
    kumosql_mcp::index::apply_docs(&mut pipeline, &inputs.docs);
    check_assumed_grain(&pipeline, &settings.assume_grain)?;
    Ok(Project::for_one_call(
        pipeline,
        settings,
        mcp_inputs,
        inputs.reads_data_folder(),
    ))
}

/// The inputs of a call that has no project: the saved profiles.
pub(crate) fn project_less(inputs: &McpCallInputs) -> Result<Project, CliError> {
    let given = McpCallInputs {
        profiles_dir: inputs.profiles_dir.clone(),
        data_dir: inputs.data_dir.clone(),
        ..Default::default()
    };
    if *inputs != given {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "--compiled, --assume-grain, --column-attributes and --docs need --project",
        ));
    }
    let mut options = given.serve_options(Path::new(""), &crate::SemanticPaths::default());
    options.project = None;
    let (settings, _, mcp_inputs) = crate::mcp_serve::session_parts(&options)?;
    Ok(Project::for_one_call(
        kumosql_pipeline::Pipeline::default(),
        settings,
        mcp_inputs,
        given.reads_data_folder(),
    ))
}

/// Refuse an assumed key that no table would use: the server only logs it. A name with a dataset
/// may be a warehouse table outside the project.
fn check_assumed_grain(
    pipeline: &kumosql_pipeline::Pipeline,
    assumed: &[(String, Vec<String>)],
) -> Result<(), CliError> {
    let refuse = |what: &str| Err(CliError::new(ErrorKind::BadArguments, what));
    for (table, keys) in assumed {
        let Some(key) = pipeline.resolve(table) else {
            if table.contains('.') {
                continue;
            }
            return refuse("--assume-grain names a table that the project does not have");
        };
        let columns = pipeline.output_columns(&key);
        let has = |key: &String| columns.iter().any(|c| c.eq_ignore_ascii_case(key));
        if !columns.is_empty() && !keys.iter().all(has) {
            return refuse("--assume-grain names a column that its table does not have");
        }
    }
    Ok(())
}

/// Check the tool and its arguments before reading the project or a schema path.
fn mcp_call_inner<'a>(
    project_dir: &Path,
    name: &str,
    arguments: &ToolArguments,
    semantic: &crate::SemanticPaths,
    inputs: &McpCallInputs,
    schema: impl FnOnce() -> Result<Option<Cow<'a, SchemaFile>>, CliError>,
) -> Result<Envelope<McpCall>, CliError> {
    let tool = local_tools().find(|t| t.name == name).ok_or_else(|| {
        CliError::new(
            ErrorKind::BadArguments,
            "unsupported local tool (see kumosql mcp tools)",
        )
    })?;
    let args = tool
        .check(Some(&arguments.parse()?))
        .map_err(|err| CliError::new(ErrorKind::BadArguments, sanitize_check_error(&tool, &err)))?;
    let missing = match tool.name {
        // the project loaded for a call holds models, not the text of the files that name them
        "references" if inputs.asset_index.is_none() => {
            Some("references needs --asset-index FILE (kumosql asset-index add makes one)")
        }
        "crosswalk_lookup" if !inputs.reads_data_folder() => {
            Some("crosswalk_lookup needs --data-dir DIR (kumosql equivalence add saves entries)")
        }
        _ => None,
    };
    if let Some(missing) = missing {
        return Err(CliError::new(ErrorKind::BadArguments, missing));
    }
    let schema = schema()?;
    let answered = match (&inputs.asset_index, &tool.assets) {
        // the index alone answers the asset questions, as it does in the server
        (Some(index), Some(_)) => {
            let index = crate::saved_assets::read_index(Some(index))?;
            let principals = inputs.principals.as_str();
            kumosql_mcp::registry::run_assets_bounded(&tool, &index, principals, &args)
        }
        _ => None,
    };
    let answered = match answered {
        Some(answered) => answered,
        None => {
            let project = call_project(project_dir, schema.as_deref(), semantic, inputs)?;
            kumosql_mcp::registry::run_bounded(&tool, &project, &args)
        }
    };
    let result = match answered {
        Ok(body) => body,
        Err(Ok(err)) => {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                sanitize_run_error(&err),
            ))
        }
        Err(Err(place)) => {
            return Err(CliError::new(
                ErrorKind::Internal,
                format!("tool failed unexpectedly ({place})"),
            ))
        }
    };
    Ok(Envelope::new(
        Command::McpCall,
        McpCall {
            tool: tool.name,
            result,
        },
    ))
}
