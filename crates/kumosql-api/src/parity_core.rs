//! Offline API parity batch A: SQL utilities, in-memory evaluation, fact propagation,
//! contract admission, FD simplification, tie determinism, pipeline diagnostics, and
//! warehouse column lineage.
//!
//! Nothing here connects to a warehouse, spawns a subprocess, writes a file, or leaks
//! raw SQL literals, identifiers, table values, or full machine paths in error messages.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use kumosql_contracts::{CarryReason, ContractSet, ProverBridge, Support};
use kumosql_duckdb::{translate_sql, SqlxBindings};
use kumosql_eval::datetime::{parse_date, parse_datetime, parse_time, parse_timestamp, zone};
use kumosql_eval::numeric::{BigNumeric, Numeric};
use kumosql_eval::{evaluate, Database, EvalFailure, EvalOptions, EvalType, Table, Value};
use kumosql_facts::propagation::{Propagator, SkippedStep, StepReport};
use kumosql_facts::{
    AdmissionContext, FactGraph, FactId, PolicyKind, Relation, Scope, SelectionPolicy, Status,
    Timestamp,
};
use kumosql_pipeline::actions::{read_gaps, ActionUnknown};
use kumosql_pipeline::boundary::reports::ReportDependencies;
use kumosql_pipeline::coverage::{Coverage, Thresholds};
use kumosql_pipeline::fact_propagation::propagate_pipeline;
use kumosql_pipeline::graph::{build_query_graph, GraphEdge, GraphNode, GraphOptions};
use kumosql_pipeline::impact::{
    assess_change, assess_change_with_reports, ChangeImpact, ChangeKind, ImpactOptions, Severity,
    UnknownReader,
};
use kumosql_pipeline::lineage_table::{
    build_lineage_table, ChainOutput, HistoryWindow, LineageTable, LineageTableInputs,
    LineageTableOptions, RowView, TableFilter, DEFAULT_DETAIL_JOB_IDS,
};
use kumosql_pipeline::project_checks::{summarize_findings, CheckSummary, Finding};
use kumosql_pipeline::schema_change::{
    assess_schema_change, diff_pipelines, PipelineDiff, SchemaChange, SchemaChangeReport,
};
use kumosql_pipeline::{
    apply_markdown_docs, column_docs::DocsReport, job_sql, InputResolution, Pipeline,
    PipelineError, ReportOptions, RootSet, SchemaField, SchemaFile, WarehouseSchema,
};
use kumosql_prover::fd_rewrite::{
    simplify_sql, AppliedRewrite, Declined, Representative, RewriteKind, SimplifyOptions,
};
use kumosql_prover::schema::{ProverSchema, TableFactsSpec, TableSchema};
use kumosql_prover::tie_determinism::{check_tie_determinism_with, TieFacts, TieFinding};
use kumosql_prover::UnknownReasonCode;
use kumosql_sql::ast::TableName;
use kumosql_sql::formatting::ComplexityMetrics;
use kumosql_sql::parser::parse_statements_strict;
use kumosql_sql::scripts::{analyse_script, split_script, Disposition};
use kumosql_sql::sqlx::{
    defuse_comment_templates, is_table_reference, literal_table_reference, RefTarget,
    SqlxSectionKind, TableReference,
};
use kumosql_sql::validation::{validate_readonly_query_with_max, MAX_READONLY_QUERY_CHARS};
use kumosql_sql::{
    has_sqlx_placeholder, looks_like_sqlx, mask_sqlx, parse_sqlx_config, parse_statements,
    split_sqlx_sections, to_sql_compact, tokenize, Ident, ObjectName, Statement, TableFactor,
};
use kumosql_types::partition_pruning::{self, Partitioning};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as JsonValue};

use crate::project_scan::load_project_and_views;
use crate::{
    display_name, load_project_with, load_schema, require_dir, require_file, CliError, Command,
    Envelope, ErrorKind,
};

/// Maximum JSON input payload accepted by `eval`, `simplify-fd`, `ties`, `translate-duckdb`, and
/// `coverage` thresholds (8 MiB).
pub const MAX_PARITY_JSON_BYTES: usize = 8 * 1024 * 1024;

// ================================================================================ shared enums

/// What the caller vouches for in a contract manifest, and the snapshot the question is about. A
/// manifest cannot vouch for itself: what it says about enforcement and passed checks is only a
/// claim until the caller names the contract here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ContractEvidence {
    /// A check recorded on another snapshot does not count.
    pub snapshot: Option<String>,
    /// Contracts that BigQuery really enforces: a label, a `fact1:` id, or `all`.
    pub trust_enforcement: Vec<String>,
    /// Contracts whose recorded passed checks really ran, given the same way.
    pub trust_checks: Vec<String>,
}

impl ContractEvidence {
    /// Authorize the trusted claims of `set`; the policy and the moment to judge it under.
    pub(crate) fn admission(
        &self,
        set: &mut ContractSet,
        policy: AdmitPolicy,
        now: Option<i64>,
        max_age_seconds: Option<i64>,
    ) -> Result<(SelectionPolicy, AdmissionContext), CliError> {
        use kumosql_contracts::{Authorization, Target};
        let bad = |message: String| CliError::new(ErrorKind::BadArguments, message);
        let selection = policy.to_selection_policy(max_age_seconds)?;
        if policy == AdmitPolicy::Snapshot && self.snapshot.is_none() {
            return Err(bad(
                "the snapshot policy needs a snapshot: give --snapshot".into()
            ));
        }
        let target = |name: &str, flag: &str| {
            let name = name.trim();
            let mut contracts = set.contracts().iter();
            if let Some(c) = contracts.find(|c| c.fact.id().as_str() == name) {
                return Ok(Target::fact(c.fact.id()));
            }
            if name == "all" {
                return Ok(Target::all());
            }
            let mut contracts = set.contracts().iter();
            if contracts.any(|c| c.label.as_deref() == Some(name)) {
                return Ok(Target::label(name));
            }
            Err(bad(format!("{flag} names no contract of the file")))
        };
        let mut grant = Authorization::none();
        for name in &self.trust_enforcement {
            grant = grant.trust_enforcement(target(name, "--trust-enforcement")?);
        }
        for name in &self.trust_checks {
            let now = now.ok_or_else(|| {
                bad("--trust-checks needs --now: a check dated after it is not trusted".into())
            })?;
            let as_of = Timestamp::from_unix_seconds(now);
            grant = grant.trust_observations(target(name, "--trust-checks")?, as_of);
        }
        if !grant.is_none() {
            set.authorize(grant)
                .map_err(|_| bad("the trusted contracts could not be authorized".into()))?;
        }
        let mut context = admission_ctx(now);
        if let Some(snapshot) = &self.snapshot {
            context = context.on_snapshot(snapshot.as_str());
        }
        Ok((selection, context))
    }
}

/// Contract admission policy selector shared by `contracts-admit` and `facts-propagate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
#[serde(rename_all = "snake_case")]
pub enum AdmitPolicy {
    Strict,
    #[default]
    Analysis,
    Contractual,
    /// Also enabled pipeline assertions, assumed to pass: admitted as conditional premises, never
    /// as verified. A declaration alone, a disabled assertion and a failed check are excluded.
    #[cfg_attr(feature = "cli", value(name = "active_assertions"))]
    ActiveAssertions,
    /// Only facts that a trusted check verified on the snapshot that `--snapshot` names.
    Snapshot,
    Exploratory,
}

impl AdmitPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            AdmitPolicy::Strict => "strict",
            AdmitPolicy::Analysis => "analysis",
            AdmitPolicy::Contractual => "contractual",
            AdmitPolicy::ActiveAssertions => "active_assertions",
            AdmitPolicy::Snapshot => "snapshot",
            AdmitPolicy::Exploratory => "exploratory",
        }
    }

    pub fn parse(text: &str) -> Result<Self, CliError> {
        match text.trim() {
            "strict" => Ok(AdmitPolicy::Strict),
            "analysis" => Ok(AdmitPolicy::Analysis),
            "contractual" => Ok(AdmitPolicy::Contractual),
            "active_assertions" => Ok(AdmitPolicy::ActiveAssertions),
            "snapshot" => Ok(AdmitPolicy::Snapshot),
            "exploratory" => Ok(AdmitPolicy::Exploratory),
            _ => Err(CliError::new(
                ErrorKind::BadArguments,
                "expected policy to be strict, analysis, contractual, active_assertions, snapshot, or exploratory",
            )),
        }
    }

    pub(crate) fn to_selection_policy(
        self,
        max_age_seconds: Option<i64>,
    ) -> Result<SelectionPolicy, CliError> {
        let mut policy = match self {
            AdmitPolicy::Strict => SelectionPolicy::strict(),
            AdmitPolicy::Analysis => SelectionPolicy::analysis(),
            AdmitPolicy::Contractual => SelectionPolicy::contractual(),
            AdmitPolicy::ActiveAssertions => SelectionPolicy::active_assertions(),
            AdmitPolicy::Snapshot => SelectionPolicy::snapshot(),
            AdmitPolicy::Exploratory => SelectionPolicy::exploratory(),
        };
        if let Some(seconds) = max_age_seconds {
            if seconds < 0 {
                return Err(CliError::new(
                    ErrorKind::BadArguments,
                    "max_age_seconds must be non-negative",
                ));
            }
            policy = policy.with_max_observation_age(seconds);
        }
        Ok(policy)
    }
}

/// Representative aggregate choice for `simplify-fd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
#[serde(rename_all = "snake_case")]
pub enum RepresentativeKind {
    #[default]
    Auto,
    Max,
    AnyValue,
}

impl RepresentativeKind {
    pub fn parse(text: &str) -> Result<Self, CliError> {
        match text.trim() {
            "auto" => Ok(RepresentativeKind::Auto),
            "max" => Ok(RepresentativeKind::Max),
            "any_value" | "any-value" => Ok(RepresentativeKind::AnyValue),
            _ => Err(CliError::new(
                ErrorKind::BadArguments,
                "expected representative to be auto, max, or any_value",
            )),
        }
    }

    fn to_prover(self) -> Representative {
        match self {
            RepresentativeKind::Auto => Representative::Auto,
            RepresentativeKind::Max => Representative::Max,
            RepresentativeKind::AnyValue => Representative::AnyValue,
        }
    }
}

/// Impact change kind accepted by `impact`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
#[serde(rename_all = "snake_case")]
pub enum ImpactKind {
    DropColumn,
    RenameColumn,
    ChangeExpression,
    DropTable,
}

impl ImpactKind {
    pub fn parse(text: &str) -> Result<Self, CliError> {
        match text.trim() {
            "drop_column" | "drop-column" => Ok(ImpactKind::DropColumn),
            "rename_column" | "rename-column" => Ok(ImpactKind::RenameColumn),
            "change_expression" | "change-expression" => Ok(ImpactKind::ChangeExpression),
            "drop_table" | "drop-table" => Ok(ImpactKind::DropTable),
            _ => Err(CliError::new(
                ErrorKind::BadArguments,
                "expected impact kind to be drop_column, rename_column, change_expression, or drop_table",
            )),
        }
    }

    fn to_pipeline(self) -> ChangeKind {
        match self {
            ImpactKind::DropColumn => ChangeKind::DropColumn,
            ImpactKind::RenameColumn => ChangeKind::RenameColumn,
            ImpactKind::ChangeExpression => ChangeKind::ChangeExpression,
            ImpactKind::DropTable => ChangeKind::DropTable,
        }
    }
}

/// Row view mode for `warehouse-lineage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
#[serde(rename_all = "snake_case")]
pub enum WarehouseRowView {
    #[default]
    PerWriter,
    Union,
    Both,
}

impl WarehouseRowView {
    pub fn parse(text: &str) -> Result<Self, CliError> {
        match text.trim() {
            "per_writer" | "per-writer" => Ok(WarehouseRowView::PerWriter),
            "union" => Ok(WarehouseRowView::Union),
            "both" => Ok(WarehouseRowView::Both),
            _ => Err(CliError::new(
                ErrorKind::BadArguments,
                "expected rows to be per_writer, union, or both",
            )),
        }
    }

    fn to_pipeline(self) -> RowView {
        match self {
            WarehouseRowView::PerWriter => RowView::PerWriter,
            WarehouseRowView::Union => RowView::Union,
            WarehouseRowView::Both => RowView::Both,
        }
    }
}

/// How `warehouse-lineage` writes the chains of its column rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
#[serde(rename_all = "snake_case")]
pub enum WarehouseChains {
    /// Each row carries its own `chain` (the default).
    #[default]
    Inline,
    /// Each distinct step once in the top-level `chain_steps`; a row lists `chain_refs`.
    Shared,
    /// No chains (`sources` and `ends` are still given).
    Omit,
}

impl WarehouseChains {
    pub fn parse(text: &str) -> Result<Self, CliError> {
        match ChainOutput::from_code(text) {
            Some(ChainOutput::Inline) => Ok(WarehouseChains::Inline),
            Some(ChainOutput::Shared) => Ok(WarehouseChains::Shared),
            Some(ChainOutput::Omit) => Ok(WarehouseChains::Omit),
            None => Err(CliError::new(
                ErrorKind::BadArguments,
                "expected chains to be inline, shared, or omit",
            )),
        }
    }

    fn to_pipeline(self) -> ChainOutput {
        match self {
            WarehouseChains::Inline => ChainOutput::Inline,
            WarehouseChains::Shared => ChainOutput::Shared,
            WarehouseChains::Omit => ChainOutput::Omit,
        }
    }
}

/// The form of the `warehouse-lineage` output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
#[serde(rename_all = "snake_case")]
pub enum WarehouseFormat {
    /// One `kumosql/warehouse-lineage/v1` document (the default).
    #[default]
    Json,
    /// JSON lines: one `kumosql/warehouse-lineage-records/v1` record per line (a header, the
    /// inputs, the summary, then one line per table, column row and shared chain step).
    Jsonl,
}

impl WarehouseFormat {
    pub fn parse(text: &str) -> Result<Self, CliError> {
        match text.trim() {
            "json" => Ok(WarehouseFormat::Json),
            "jsonl" => Ok(WarehouseFormat::Jsonl),
            _ => Err(CliError::new(
                ErrorKind::BadArguments,
                "expected format to be json or jsonl",
            )),
        }
    }
}

/// How the output of `warehouse-lineage` is sized and written. The default is the full
/// `kumosql/warehouse-lineage/v1` document with inline chains and ten job ids in a table's
/// detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WarehouseOutputOptions {
    pub format: WarehouseFormat,
    pub chains: WarehouseChains,
    /// Leave out the detail that grows with the graph rather than the targets (see
    /// [`LineageTableOptions::compact`]).
    pub compact: bool,
    /// How many job ids a table's detail lists before "and K more"
    /// ([`DEFAULT_DETAIL_JOB_IDS`] when `None`).
    pub detail_job_ids: Option<usize>,
}

/// The schema of one record of the JSON-lines form of `warehouse-lineage`
/// (`kumosql/warehouse-lineage-records/v1`).
pub const WAREHOUSE_LINEAGE_RECORDS_SCHEMA: &str =
    include_str!("../schemas/v1/records/warehouse-lineage-records.schema.json");

/// The `schema` of the header record of the JSON-lines form of `warehouse-lineage`.
pub const WAREHOUSE_LINEAGE_RECORDS_SCHEMA_ID: &str = "kumosql/warehouse-lineage-records/v1";

/// Source for bounded JSON payloads (inline text or a local file path).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum JsonInput {
    File(PathBuf),
    Text(String),
}

/// Read bounded UTF-8 JSON text from a reader without quoting input contents on error.
pub fn read_bounded_json(reader: impl Read, role: &str) -> Result<String, CliError> {
    crate::input::read_bounded_utf8(
        reader,
        MAX_PARITY_JSON_BYTES as u64,
        ErrorKind::NotReadable,
        || format!("cannot read {role} as UTF-8"),
        || format!("{role} exceeds the {MAX_PARITY_JSON_BYTES}-byte limit"),
    )
}

fn load_json_input(input: &JsonInput, role: &str) -> Result<String, CliError> {
    match input {
        JsonInput::Text(text) => {
            if text.len() > MAX_PARITY_JSON_BYTES {
                return Err(CliError::new(
                    ErrorKind::BadInput,
                    format!("{role} exceeds the {MAX_PARITY_JSON_BYTES}-byte limit"),
                ));
            }
            Ok(text.clone())
        }
        JsonInput::File(path) => {
            require_file(path, role)?;
            let file = kumosql_pipeline::fs_paths::open_file(path).map_err(|_| {
                CliError::new(
                    ErrorKind::NotReadable,
                    format!("the {role} {} could not be read", display_name(path)),
                )
            })?;
            read_bounded_json(file, role)
        }
    }
}

// ================================================================================ 1. sql-complexity

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SqlComplexityOutput {
    pub score: f64,
    pub band: &'static str,
    pub metrics: ComplexityMetrics,
}

/// Structural complexity score and breakdown for SQL or SQLX.
pub fn sql_complexity(sql: &str) -> Result<Envelope<SqlComplexityOutput>, CliError> {
    let result = kumosql_sql::complexity(sql).map_err(|_| {
        let expected = "expected parseable SQL or SQLX for complexity analysis";
        let message = match crate::sql::syntax_error(sql) {
            Some(place) => format!("{expected}: {place}"),
            None => expected.to_string(),
        };
        CliError::new(ErrorKind::BadInput, message)
    })?;
    Ok(Envelope::new(
        Command::SqlComplexity,
        SqlComplexityOutput {
            score: result.score,
            band: result.band.label(),
            metrics: result.metrics,
        },
    ))
}

// ================================================================================ 2. sql-validate

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SqlValidateOutput {
    pub valid: bool,
    pub max_chars: usize,
    pub reasons: Vec<String>,
}

/// Guard against pathological multi-megabyte SQLX headers while allowing realistic config blocks.
const MAX_SQLX_SOURCE_CHARS: usize = 1_000_000;

fn validate_sqlx_query_body(body: &str, max_chars: usize) -> Result<(), &'static str> {
    if has_sqlx_placeholder(body) {
        return Err("query contains dynamic SQLX interpolation; supply compiled SQL");
    }
    let active = defuse_comment_templates(body);
    for (start, _) in active.match_indices("${") {
        let rest = &active[start..];
        let Some(end) = rest.find('}') else {
            return Err("query contains dynamic SQLX interpolation; supply compiled SQL");
        };
        let call = &rest[..=end];
        if !is_table_reference(call) || call.contains(['`', '\r', '\n']) {
            return Err("query contains dynamic SQLX interpolation; supply compiled SQL");
        }
    }
    let masked = mask_sqlx(body)
        .map_err(|_| "query contains dynamic SQLX interpolation; supply compiled SQL")?;
    if masked.masked.chars().count() > max_chars {
        return Err("query exceeds the character limit");
    }
    let mut expected_tokens: BTreeMap<String, usize> = BTreeMap::new();
    for (idx, r) in masked.restorations.iter().enumerate() {
        if !is_table_reference(&r.original) || r.original.contains(['`', '\r', '\n']) {
            return Err("query contains dynamic SQLX interpolation; supply compiled SQL");
        }
        expected_tokens.insert(r.token.clone(), idx);
    }
    let mut stmts = parse_statements(&masked.masked).map_err(|_| NOT_STRICT)?;
    if stmts.len() != 1 {
        return Err("expected exactly one statement");
    }
    if !expected_tokens.is_empty() {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        stmts[0].visit_tables_mut(&mut |factor, _| {
            let TableFactor::Table { name, .. } = factor else {
                return;
            };
            let [id] = name.0.as_slice() else {
                return;
            };
            if !id.quoted {
                if let Some(&idx) = expected_tokens.get(&id.value) {
                    seen.insert(id.value.clone());
                    *name = ObjectName(vec![Ident::new(format!("kumo_sqlx_ref_{idx}"))]);
                }
            }
        });
        if seen.len() != expected_tokens.len() {
            return Err("query contains dynamic SQLX interpolation; supply compiled SQL");
        }
    }
    let concrete = to_sql_compact(&stmts[0]);
    if has_sqlx_placeholder(&concrete) || concrete.contains("${") {
        return Err("query contains dynamic SQLX interpolation; supply compiled SQL");
    }
    match parse_statements_strict(&concrete) {
        Err(_) => Err(NOT_STRICT),
        Ok(checked) if checked.len() != 1 => Err("expected exactly one statement"),
        Ok(checked) => match &checked[0] {
            Statement::Query(query) => {
                if !kumosql_sql::validation::is_query_shaped(query)
                    || checked[0].contains_dml_or_ddl()
                {
                    Err("query contains DML, DDL, or non-query branches")
                } else {
                    Ok(())
                }
            }
            _ => Err("statement is not a read-only SELECT query"),
        },
    }
}

fn validate_sqlx_ops_readonly(body: &str) -> bool {
    if has_sqlx_placeholder(body) {
        return false;
    }
    let has_active_template = defuse_comment_templates(body).contains("${");
    if !has_active_template && matches!(tokenize(body), Ok(tokens) if tokens.is_empty()) {
        return true;
    }
    let Ok(masked) = mask_sqlx(body) else {
        return false;
    };
    let mut expected_tokens: BTreeMap<String, usize> = BTreeMap::new();
    for (idx, r) in masked.restorations.iter().enumerate() {
        if !is_table_reference(&r.original) || r.original.contains(['`', '\r', '\n']) {
            return false;
        }
        expected_tokens.insert(r.token.clone(), idx);
    }
    let Ok(mut stmts) = parse_statements(&masked.masked) else {
        return false;
    };
    for stmt in &mut stmts {
        if !expected_tokens.is_empty() {
            stmt.visit_tables_mut(&mut |factor, _| {
                let TableFactor::Table { name, .. } = factor else {
                    return;
                };
                let [id] = name.0.as_slice() else {
                    return;
                };
                if !id.quoted {
                    if let Some(&idx) = expected_tokens.get(&id.value) {
                        *name = ObjectName(vec![Ident::new(format!("kumo_sqlx_ref_{idx}"))]);
                    }
                }
            });
        }
        let concrete = to_sql_compact(stmt);
        if has_sqlx_placeholder(&concrete) || concrete.contains("${") {
            return false;
        }
        let Ok(checked) = parse_statements_strict(&concrete) else {
            return false;
        };
        if !checked.iter().all(
            |s| matches!(s, Statement::Query(q) if kumosql_sql::validation::is_query_shaped(q) && !s.contains_dml_or_ddl()),
        ) {
            return false;
        }
    }
    true
}

const NOT_STRICT: &str = "query could not be parsed strictly";

/// The reason for SQL that does not parse, with the place when it is known.
fn not_strict(place: Option<String>) -> String {
    match place {
        Some(place) => format!("{NOT_STRICT}: {place}"),
        None => NOT_STRICT.to_string(),
    }
}

fn sqlx_validate_reasons(sql: &str, max_chars: usize) -> Vec<String> {
    let mut reasons = Vec::new();
    let src = sql.strip_prefix('\u{feff}').unwrap_or(sql);
    if src.chars().count() > MAX_SQLX_SOURCE_CHARS {
        reasons.push("query exceeds the character limit".to_string());
        return reasons;
    }
    let sections = match split_sqlx_sections(src) {
        Ok(sections) => sections,
        Err(_) => {
            reasons.push("SQLX sections could not be parsed".to_string());
            return reasons;
        }
    };
    let mut saw_config = false;
    let mut body: Option<&str> = None;
    for section in &sections {
        match section.kind {
            SqlxSectionKind::Config => {
                if saw_config {
                    reasons.push("expected at most one SQLX config block".to_string());
                    continue;
                }
                saw_config = true;
                match parse_sqlx_config(&section.text) {
                    Ok(config) => {
                        if config.computed.iter().any(|k| k == "type")
                            || !matches!(
                                config.effective_type(),
                                "table" | "view" | "incremental" | "assertion"
                            )
                        {
                            reasons.push("SQLX config type is not a read-only query".to_string());
                        }
                    }
                    Err(_) => reasons.push("SQLX config block could not be parsed".to_string()),
                }
            }
            SqlxSectionKind::Js => {}
            SqlxSectionKind::PreOperations | SqlxSectionKind::PostOperations => {
                if !validate_sqlx_ops_readonly(section.body()) {
                    reasons.push(
                        "SQLX pre_operations/post_operations block is not read-only".to_string(),
                    );
                }
            }
            SqlxSectionKind::Input(_) => {
                reasons
                    .push("SQLX input block is not supported in read-only validation".to_string());
            }
            SqlxSectionKind::Sql => {
                let is_empty = matches!(tokenize(&section.text), Ok(tokens) if tokens.is_empty())
                    && !defuse_comment_templates(&section.text).contains("${");
                if is_empty {
                    continue;
                }
                if body.is_some() {
                    reasons.push("expected exactly one SQL body section".to_string());
                } else {
                    body = Some(section.text.as_str());
                }
            }
        }
    }
    if !reasons.is_empty() {
        return reasons;
    }
    let Some(body) = body else {
        reasons.push("query is empty".to_string());
        return reasons;
    };
    if body.chars().count() > max_chars {
        reasons.push(format!("query exceeds the {max_chars}-character limit"));
        return reasons;
    }
    if let Err(reason) = validate_sqlx_query_body(body, max_chars) {
        if reason == "query exceeds the character limit" {
            reasons.push(format!("query exceeds the {max_chars}-character limit"));
        } else if reason == NOT_STRICT {
            reasons.push(not_strict(crate::sql::syntax_error(sql)));
        } else {
            reasons.push(reason.to_string());
        }
    }
    reasons
}

/// Validate that `sql` (plain GoogleSQL or static SQLX) is a single read-only SELECT statement
/// within `max_chars`.
pub fn sql_validate(
    sql: &str,
    max_chars: Option<usize>,
) -> Result<Envelope<SqlValidateOutput>, CliError> {
    let max_chars = max_chars.unwrap_or(MAX_READONLY_QUERY_CHARS);
    if max_chars == 0 {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "max_chars must be positive",
        ));
    }
    let src = sql.strip_prefix('\u{feff}').unwrap_or(sql);
    if looks_like_sqlx(src) {
        let reasons = sqlx_validate_reasons(src, max_chars);
        return Ok(Envelope::new(
            Command::SqlValidate,
            SqlValidateOutput {
                valid: reasons.is_empty(),
                max_chars,
                reasons,
            },
        ));
    }
    if validate_readonly_query_with_max(sql, max_chars).is_ok() {
        return Ok(Envelope::new(
            Command::SqlValidate,
            SqlValidateOutput {
                valid: true,
                max_chars,
                reasons: Vec::new(),
            },
        ));
    }
    let mut reasons = Vec::new();
    if sql.trim().is_empty() {
        reasons.push("query is empty".to_string());
    }
    if sql.chars().count() > max_chars {
        reasons.push(format!("query exceeds the {max_chars}-character limit"));
    }
    if reasons.is_empty() {
        match parse_statements_strict(sql) {
            Err(e) => reasons.push(not_strict(crate::sql::error_place(&e))),
            Ok(stmts) if stmts.len() != 1 => {
                reasons.push("expected exactly one statement".to_string());
            }
            Ok(stmts) => match &stmts[0] {
                Statement::Query(query) => {
                    if !kumosql_sql::validation::is_query_shaped(query)
                        || stmts[0].contains_dml_or_ddl()
                    {
                        reasons.push("query contains DML, DDL, or non-query branches".to_string());
                    } else {
                        reasons.push(
                            "the query must be exactly one read-only SELECT statement".to_string(),
                        );
                    }
                }
                _ => reasons.push("statement is not a read-only SELECT query".to_string()),
            },
        }
    }
    Ok(Envelope::new(
        Command::SqlValidate,
        SqlValidateOutput {
            valid: false,
            max_chars,
            reasons,
        },
    ))
}

// ================================================================================ 3. sql-script

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScriptStmtOutput {
    pub index: usize,
    pub line: usize,
    pub kind: String,
    pub disposition: Disposition,
    pub reason: String,
    pub conditional: bool,
    pub nested: String,
    pub traced: bool,
    pub definition: bool,
    pub complete: bool,
    pub degraded: bool,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SqlScriptOutput {
    pub leaf_statements: usize,
    pub counts: BTreeMap<String, usize>,
    pub by_kind: BTreeMap<String, BTreeMap<String, usize>>,
    pub unknown_count: usize,
    pub writes_count: usize,
    pub temp_tables_count: usize,
    pub untraced_temp_tables_count: usize,
    pub variable_dependencies_count: usize,
    pub statements: Vec<ScriptStmtOutput>,
    /// The tables by name, when they were asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tables: Option<ScriptTables>,
}

/// The tables a script names. A table named by `ref()` has the name in the call, and the table of
/// the model itself is `self()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScriptTables {
    /// Every table read, temporary ones left out.
    pub reads: Vec<String>,
    pub writes: Vec<ScriptTableWrite>,
    /// The temporary tables the script makes.
    pub temporary: Vec<String>,
}

/// One statement that writes a table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScriptTableWrite {
    pub table: String,
    /// The kind of statement, as in `statements`.
    pub kind: String,
    /// Whether it runs only on a condition.
    pub conditional: bool,
    /// The tables its rows come from, through temporary tables and variables.
    pub sources: Vec<String>,
}

fn disposition_label(disposition: Disposition) -> &'static str {
    match disposition {
        Disposition::Kept => "kept",
        Disposition::Ignored => "ignored",
        Disposition::Unknown => "unknown",
    }
}

/// The interpolations of a script: what stands for each in the SQL, and how it is shown.
type Placeholders = Vec<(String, String)>;

fn push_masked_preserving_leading_lines(
    out: &mut String,
    text: &str,
    placeholders: &mut Placeholders,
) {
    let lead_len = text.len() - text.trim_start().len();
    for _ in 0..text[..lead_len].matches('\n').count() {
        out.push('\n');
    }
    match mask_sqlx(text) {
        Ok(masked) => {
            // each section numbers its own from 0
            let mut section = masked.masked;
            for item in &masked.restorations {
                let name = format!("__sqlx_script_{}__", placeholders.len());
                section = section.replace(&item.token, &name);
                let shown = match literal_table_reference(&item.original) {
                    Some(TableReference::SelfRef) => "self()".to_string(),
                    Some(TableReference::Target(target)) => [target.database, target.schema]
                        .into_iter()
                        .flatten()
                        .chain([target.name])
                        .collect::<Vec<_>>()
                        .join("."),
                    None => item.original.clone(),
                };
                placeholders.push((name, shown));
            }
            out.push_str(&section);
        }
        Err(_) => out.push_str(text.trim_start()),
    }
}

fn prepare_sqlx_for_script<'a>(
    sql: &'a str,
    placeholders: &mut Placeholders,
) -> std::borrow::Cow<'a, str> {
    let src = sql.strip_prefix('\u{feff}').unwrap_or(sql);
    if !looks_like_sqlx(src) {
        return std::borrow::Cow::Borrowed(sql);
    }
    let Ok(sections) = split_sqlx_sections(src) else {
        return std::borrow::Cow::Borrowed(sql);
    };
    let mut out = String::with_capacity(src.len());
    let mut need_sep = false;
    let last_non_ws = |s: &str| s.chars().rev().find(|c| !c.is_whitespace());
    for section in sections {
        match section.kind {
            SqlxSectionKind::Config | SqlxSectionKind::Js | SqlxSectionKind::Input(_) => {
                for _ in 0..section.text.matches('\n').count() {
                    out.push('\n');
                }
            }
            SqlxSectionKind::PreOperations | SqlxSectionKind::PostOperations => {
                let body = section.body();
                if body.trim().is_empty() {
                    for _ in 0..section.text.matches('\n').count() {
                        out.push('\n');
                    }
                    continue;
                }
                if !out.trim().is_empty() && last_non_ws(&out) != Some(';') {
                    out.push_str("\n;\n");
                }
                push_masked_preserving_leading_lines(&mut out, body, placeholders);
                need_sep = true;
            }
            SqlxSectionKind::Sql => {
                if section.text.trim().is_empty() {
                    for _ in 0..section.text.matches('\n').count() {
                        out.push('\n');
                    }
                    continue;
                }
                if need_sep && last_non_ws(&out) != Some(';') {
                    out.push_str("\n;\n");
                }
                push_masked_preserving_leading_lines(&mut out, &section.text, placeholders);
                need_sep = false;
            }
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Split and classify GoogleSQL or SQLX script statements without echoing raw SQL text. Table
/// names are printed only with `tables`.
pub fn sql_script(sql: &str, tables: bool) -> Result<Envelope<SqlScriptOutput>, CliError> {
    let mut placeholders = Placeholders::new();
    let prepared = prepare_sqlx_for_script(sql, &mut placeholders);
    let leaf_statements = split_script(&prepared).len();
    let analysis = analyse_script(&prepared);
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    counts.insert("kept".to_string(), 0);
    counts.insert("ignored".to_string(), 0);
    counts.insert("unknown".to_string(), 0);
    for (disposition, count) in analysis.counts() {
        counts.insert(disposition_label(disposition).to_string(), count);
    }
    let mut by_kind: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    for s in analysis.statements.iter().filter(|s| s.nested.is_empty()) {
        *by_kind
            .entry(disposition_label(s.disposition).to_string())
            .or_default()
            .entry(s.kind.clone())
            .or_insert(0) += 1;
    }
    for s in analysis
        .unknown()
        .into_iter()
        .filter(|s| !s.nested.is_empty())
    {
        *by_kind
            .entry("unknown".to_string())
            .or_default()
            .entry(s.kind.clone())
            .or_insert(0) += 1;
    }
    let statements = analysis
        .statements
        .iter()
        .map(|s| ScriptStmtOutput {
            index: s.index,
            line: s.line,
            kind: s.kind.clone(),
            disposition: s.disposition,
            reason: s.reason.clone(),
            conditional: s.conditional,
            nested: s.nested.clone(),
            traced: s.traced,
            definition: s.definition,
            complete: s.complete,
            degraded: s.degraded,
            error: s.error.clone(),
        })
        .collect();
    let tables = tables.then(|| {
        let shown = |name: String| {
            placeholders
                .iter()
                .filter(|_| name.contains("__sqlx_script_"))
                .fold(name.clone(), |name, (token, text)| {
                    name.replace(token, text)
                })
        };
        let names = |tables: &[TableName]| -> Vec<String> {
            let names: BTreeSet<String> = tables.iter().map(|t| shown(t.dotted())).collect();
            names.into_iter().collect()
        };
        ScriptTables {
            reads: names(&analysis.all_reads()),
            writes: analysis
                .writes
                .iter()
                .map(|write| ScriptTableWrite {
                    table: shown(write.table.dotted()),
                    kind: write.kind.clone(),
                    conditional: write.conditional,
                    sources: names(&write.sources),
                })
                .collect(),
            temporary: analysis.temp_names.iter().cloned().collect(),
        }
    });
    Ok(Envelope::new(
        Command::SqlScript,
        SqlScriptOutput {
            leaf_statements,
            counts,
            by_kind,
            unknown_count: analysis.unknown().len(),
            writes_count: analysis.writes.len(),
            temp_tables_count: analysis.temp_names.len(),
            untraced_temp_tables_count: analysis.opaque_temps.len(),
            variable_dependencies_count: analysis.variable_reads.len(),
            statements,
            tables,
        },
    ))
}

// ================================================================================ 4. translate-duckdb

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DuckDbBindingsSpec {
    #[serde(default)]
    relations: BTreeMap<String, String>,
    #[serde(default)]
    self_table: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TranslateDuckdbOutput {
    pub dialect: &'static str,
    pub supported: bool,
    pub sql: Option<String>,
    pub unsupported_reason: Option<String>,
}

fn parse_ref_target(key: &str) -> Result<RefTarget, CliError> {
    let parts: Vec<&str> = key
        .split('.')
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect();
    match parts.as_slice() {
        [name] => Ok(RefTarget {
            database: None,
            schema: None,
            name: (*name).to_string(),
        }),
        [schema, name] => Ok(RefTarget {
            database: None,
            schema: Some((*schema).to_string()),
            name: (*name).to_string(),
        }),
        [database, schema, name] => Ok(RefTarget {
            database: Some((*database).to_string()),
            schema: Some((*schema).to_string()),
            name: (*name).to_string(),
        }),
        _ => Err(CliError::new(
            ErrorKind::BadArguments,
            "SQLX relation keys must have 1 to 3 dot-separated identifier parts",
        )),
    }
}

fn sanitize_duckdb_reason(reason: &str) -> String {
    kumosql_duckdb::sanitize_reason(reason)
}

/// Pure offline AST translation from GoogleSQL / static SQLX to DuckDB SQL. Never runs DuckDB.
pub fn translate_duckdb(
    sql: &str,
    bindings: Option<&JsonInput>,
) -> Result<Envelope<TranslateDuckdbOutput>, CliError> {
    let translated = match bindings {
        None => translate_sql(sql),
        Some(input) => {
            let text = load_json_input(input, "bindings JSON")?;
            let spec: DuckDbBindingsSpec = serde_json::from_str(&text).map_err(|_| {
                CliError::new(
                    ErrorKind::BadInput,
                    "expected bindings JSON object with optional relations map and self_table",
                )
            })?;
            let mut bound = SqlxBindings {
                relations: HashMap::new(),
                self_table: spec.self_table,
            };
            for (k, v) in spec.relations {
                bound.relations.insert(parse_ref_target(&k)?, v);
            }
            bound.translate(sql)
        }
    };
    let output = match translated {
        Ok(duck_sql) => TranslateDuckdbOutput {
            dialect: "duckdb",
            supported: true,
            sql: Some(duck_sql),
            unsupported_reason: None,
        },
        Err(reason) => TranslateDuckdbOutput {
            dialect: "duckdb",
            supported: false,
            sql: None,
            unsupported_reason: Some(match crate::sql::syntax_error(sql) {
                Some(_) => crate::sql::unparsed(sql).message,
                None => sanitize_duckdb_reason(&reason),
            }),
        },
    };
    Ok(Envelope::new(Command::TranslateDuckdb, output))
}

// ================================================================================ 5. eval

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct EvalColumnSpec {
    name: String,
    #[serde(rename = "type")]
    data_type: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct EvalTableSpec {
    columns: Vec<EvalColumnSpec>,
    #[serde(default)]
    rows: Vec<Vec<JsonValue>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct EvalParamSpec {
    #[serde(rename = "type")]
    data_type: String,
    value: JsonValue,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct EvalSpec {
    #[serde(default)]
    tables: BTreeMap<String, EvalTableSpec>,
    #[serde(default)]
    params: BTreeMap<String, EvalParamSpec>,
    #[serde(default)]
    time_zone: Option<String>,
    #[serde(default)]
    now_micros: Option<i64>,
    #[serde(default)]
    max_recursion: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EvalColumnOutput {
    pub name: Option<String>,
    #[serde(rename = "type")]
    pub data_type: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EvalOutput {
    pub columns: Vec<EvalColumnOutput>,
    pub rows: Vec<Vec<JsonValue>>,
    pub ordered: bool,
    pub deterministic: bool,
    pub inexact: bool,
    pub value_table: bool,
    pub reasons: Vec<String>,
}

fn bad_eval_data() -> CliError {
    CliError::new(
        ErrorKind::BadInput,
        "table or parameter data does not match its declared GoogleSQL type",
    )
}

fn base64_encode(bytes: &[u8]) -> String {
    const ALPHA: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHA[((n >> 18) & 63) as usize] as char);
        out.push(ALPHA[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            ALPHA[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHA[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for (idx, chunk) in bytes.chunks(4).enumerate() {
        let last = idx == bytes.len() / 4 - 1;
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        match (chunk[2], chunk[3]) {
            (b'=', b'=') if last => out.push((a << 2) | (b >> 4)),
            (c, b'=') if last => {
                let c = val(c)?;
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
            }
            (c, d) => {
                let c = val(c)?;
                let d = val(d)?;
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
                out.push((c << 6) | d);
            }
        }
    }
    Some(out)
}

fn json_to_eval_value(v: &JsonValue, ty: &EvalType, tz: &str) -> Result<Value, CliError> {
    if v.is_null() {
        return Ok(Value::Null);
    }
    let default_zone = zone(tz)
        .map_err(|_| CliError::new(ErrorKind::BadArguments, "invalid time_zone for eval"))?;
    match ty {
        EvalType::Bool => v.as_bool().map(Value::Bool).ok_or_else(bad_eval_data),
        EvalType::Int64 => v
            .as_i64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
            .map(Value::Int64)
            .ok_or_else(bad_eval_data),
        EvalType::Float64 => match v {
            JsonValue::Number(n) => n.as_f64().map(Value::Float64).ok_or_else(bad_eval_data),
            JsonValue::String(s) => match s.as_str() {
                "NaN" => Ok(Value::Float64(f64::NAN)),
                "Infinity" => Ok(Value::Float64(f64::INFINITY)),
                "-Infinity" => Ok(Value::Float64(f64::NEG_INFINITY)),
                _ => s
                    .parse::<f64>()
                    .map(Value::Float64)
                    .map_err(|_| bad_eval_data()),
            },
            _ => Err(bad_eval_data()),
        },
        EvalType::Numeric => {
            let text = match v {
                JsonValue::String(s) => s.clone(),
                JsonValue::Number(n) => n.to_string(),
                _ => return Err(bad_eval_data()),
            };
            Numeric::from_str(&text)
                .map(Value::Numeric)
                .map_err(|_| bad_eval_data())
        }
        EvalType::BigNumeric => {
            let text = match v {
                JsonValue::String(s) => s.clone(),
                JsonValue::Number(n) => n.to_string(),
                _ => return Err(bad_eval_data()),
            };
            BigNumeric::from_str(&text)
                .map(Value::BigNumeric)
                .map_err(|_| bad_eval_data())
        }
        EvalType::String => v
            .as_str()
            .map(|s| Value::String(s.to_string()))
            .ok_or_else(bad_eval_data),
        EvalType::Bytes => v
            .as_str()
            .and_then(base64_decode)
            .map(Value::Bytes)
            .ok_or_else(bad_eval_data),
        EvalType::Date => v
            .as_str()
            .ok_or_else(bad_eval_data)
            .and_then(|s| parse_date(s).map(Value::Date).map_err(|_| bad_eval_data())),
        EvalType::Datetime => v.as_str().ok_or_else(bad_eval_data).and_then(|s| {
            parse_datetime(s)
                .map(Value::Datetime)
                .map_err(|_| bad_eval_data())
        }),
        EvalType::Time => v
            .as_str()
            .ok_or_else(bad_eval_data)
            .and_then(|s| parse_time(s).map(Value::Time).map_err(|_| bad_eval_data())),
        EvalType::Timestamp => v.as_str().ok_or_else(bad_eval_data).and_then(|s| {
            parse_timestamp(s, default_zone)
                .map(Value::Timestamp)
                .map_err(|_| bad_eval_data())
        }),
        EvalType::Json => Ok(Value::Json(v.clone())),
        EvalType::Array(elem_ty) => {
            let items = v.as_array().ok_or_else(bad_eval_data)?;
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(json_to_eval_value(item, elem_ty, tz)?);
            }
            Ok(Value::Array(out))
        }
        EvalType::Struct(fields) => match v {
            JsonValue::Object(map) => {
                let mut out = Vec::with_capacity(fields.len());
                for (name_opt, fty) in fields {
                    let name = name_opt.as_deref().ok_or_else(bad_eval_data)?;
                    let fv = map.get(name).unwrap_or(&JsonValue::Null);
                    out.push((name_opt.clone(), json_to_eval_value(fv, fty, tz)?));
                }
                Ok(Value::Struct(out))
            }
            JsonValue::Array(items) if items.len() == fields.len() => {
                let mut out = Vec::with_capacity(fields.len());
                for (item, (name_opt, fty)) in items.iter().zip(fields) {
                    out.push((name_opt.clone(), json_to_eval_value(item, fty, tz)?));
                }
                Ok(Value::Struct(out))
            }
            _ => Err(bad_eval_data()),
        },
        EvalType::Interval | EvalType::Other(_) => Err(CliError::new(
            ErrorKind::BadInput,
            "unsupported input column or parameter type for offline eval",
        )),
    }
}

fn eval_value_to_json(v: &Value) -> JsonValue {
    match v {
        Value::Null => JsonValue::Null,
        Value::Bool(b) => JsonValue::Bool(*b),
        Value::Int64(i) => JsonValue::from(*i),
        Value::Float64(f) => {
            if f.is_nan() {
                JsonValue::String("NaN".to_string())
            } else if f.is_infinite() {
                JsonValue::String(if f.is_sign_positive() {
                    "Infinity".to_string()
                } else {
                    "-Infinity".to_string()
                })
            } else {
                serde_json::Number::from_f64(*f).map_or(JsonValue::Null, JsonValue::Number)
            }
        }
        Value::Numeric(n) => JsonValue::String(n.to_string()),
        Value::BigNumeric(n) => JsonValue::String(n.to_string()),
        Value::String(s) => JsonValue::String(s.clone()),
        Value::Bytes(b) => JsonValue::String(base64_encode(b)),
        Value::Date(_)
        | Value::Datetime(_)
        | Value::Time(_)
        | Value::Timestamp(_)
        | Value::Interval(_) => JsonValue::String(v.to_string()),
        Value::Json(j) => j.clone(),
        Value::Array(items) => JsonValue::Array(items.iter().map(eval_value_to_json).collect()),
        Value::Struct(fields) => {
            if fields.iter().all(|(n, _)| n.is_some()) {
                let mut map = Map::new();
                for (n, fv) in fields {
                    if let Some(name) = n {
                        map.insert(name.clone(), eval_value_to_json(fv));
                    }
                }
                JsonValue::Object(map)
            } else {
                JsonValue::Array(
                    fields
                        .iter()
                        .map(|(_, fv)| eval_value_to_json(fv))
                        .collect(),
                )
            }
        }
    }
}

/// Evaluate GoogleSQL (or static SQLX) over in-memory JSON table rows using `kumosql-eval`.
pub fn eval_sql(
    sql: &str,
    tables: Option<&JsonInput>,
    time_zone: Option<&str>,
    now_micros: Option<i64>,
) -> Result<Envelope<EvalOutput>, CliError> {
    eval_sql_with(sql, tables, &EvalFiles::default(), time_zone, now_micros)
}

/// The files `eval` reads beside its tables JSON.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct EvalFiles {
    /// `NAME=FILE`: data files (CSV, TSV, JSON or JSON lines), each the rows of one table. The
    /// types are those of the values.
    pub tables: Vec<String>,
    /// Files with `CREATE TABLE FUNCTION` statements that the query calls.
    pub table_functions: Vec<PathBuf>,
}

/// Add the rows and the table functions of `files` to `db`.
fn add_eval_files(db: &mut Database, files: &EvalFiles) -> Result<(), CliError> {
    for (name, table) in crate::local_data::read_rows(&files.tables)? {
        if db.names().any(|known| known.eq_ignore_ascii_case(&name)) {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "--table names a table that the tables JSON holds too",
            ));
        }
        db.add(&name, table);
    }
    for path in &files.table_functions {
        require_file(path, "--table-function file")?;
        let limit = kumosql_pipeline::schema_file::MAX_BYTES;
        let text = crate::input::read_text_file(
            path,
            "--table-function file",
            limit,
            ErrorKind::BadInput,
        )?;
        let mut found = false;
        for statement in split_script(&text) {
            let words = statement.text.to_ascii_uppercase();
            if !words.contains("TABLE FUNCTION") {
                continue;
            }
            db.add_table_function_sql(&statement.text).map_err(|e| {
                CliError::new(
                    ErrorKind::BadInput,
                    format!(
                        "a table function of {} cannot be used: {}",
                        display_name(path),
                        crate::eval_reasons::safe_reason(&e, &statement.text)
                    ),
                )
            })?;
            found = true;
        }
        if !found {
            return Err(CliError::new(
                ErrorKind::BadInput,
                format!(
                    "the --table-function file {} has no CREATE TABLE FUNCTION statement",
                    display_name(path)
                ),
            ));
        }
    }
    Ok(())
}

/// [`eval_sql`], with rows and table functions that are read from files.
pub fn eval_sql_with(
    sql: &str,
    tables: Option<&JsonInput>,
    files: &EvalFiles,
    time_zone: Option<&str>,
    now_micros: Option<i64>,
) -> Result<Envelope<EvalOutput>, CliError> {
    let spec: EvalSpec = match tables {
        None => EvalSpec::default(),
        Some(input) => {
            let text = load_json_input(input, "tables JSON")?;
            // A saved `sample-data` report holds the document under `data`.
            let read = |text: &str| {
                let mut doc: JsonValue = serde_json::from_str(text)?;
                if doc["schema"] == Command::SampleData.schema_id() {
                    doc = doc["data"].take();
                }
                serde_json::from_value(doc)
            };
            read(&text).map_err(|_: serde_json::Error| {
                CliError::new(
                    ErrorKind::BadInput,
                    "expected tables JSON object with tables/params/time_zone/now_micros/max_recursion",
                )
            })?
        }
    };
    let tz = time_zone
        .or(spec.time_zone.as_deref())
        .unwrap_or("UTC")
        .to_string();
    zone(&tz).map_err(|_| CliError::new(ErrorKind::BadArguments, "invalid time_zone for eval"))?;
    let mut db = Database::new();
    for (number, (name, table_spec)) in (1..).zip(spec.tables) {
        let mut columns = Vec::with_capacity(table_spec.columns.len());
        for col in table_spec.columns {
            let ty = EvalType::parse(&col.data_type).ok_or_else(|| {
                CliError::new(
                    ErrorKind::BadInput,
                    "unknown GoogleSQL column type in tables JSON",
                )
            })?;
            columns.push((col.name, ty));
        }
        let mut rows = Vec::with_capacity(table_spec.rows.len());
        for (line, raw_row) in (1..).zip(table_spec.rows) {
            if raw_row.len() != columns.len() {
                return Err(CliError::new(
                    ErrorKind::BadInput,
                    format!(
                        "table row length does not match declared column count: row {line} of table {number} by name"
                    ),
                ));
            }
            let mut row = Vec::with_capacity(columns.len());
            for (position, (cell, (_, ty))) in (1..).zip(raw_row.iter().zip(&columns)) {
                let value = json_to_eval_value(cell, ty, &tz).map_err(|e| {
                    CliError::new(
                        e.kind,
                        format!(
                            "{}: column {position} in row {line} of table {number} by name",
                            e.message
                        ),
                    )
                })?;
                row.push(value);
            }
            rows.push(row);
        }
        let table = Table::new(columns, rows);
        table.validate().map_err(|_| bad_eval_data())?;
        db.add(&name, table);
    }
    add_eval_files(&mut db, files)?;
    let defaults = EvalOptions::default();
    let mut options = EvalOptions {
        time_zone: tz.clone(),
        now_micros: now_micros.or(spec.now_micros),
        max_recursion: spec.max_recursion.unwrap_or(500),
        params: defaults.params,
    };
    for (param_name, param_spec) in spec.params {
        let ty = EvalType::parse(&param_spec.data_type).ok_or_else(|| {
            CliError::new(
                ErrorKind::BadInput,
                "unknown GoogleSQL parameter type in tables JSON",
            )
        })?;
        let val = json_to_eval_value(&param_spec.value, &ty, &tz)?;
        options = options.with_param(&param_name, ty, val);
    }
    let result = evaluate(sql, &db, &options).map_err(|err| match err {
        EvalFailure::Unsupported(_) if crate::sql::syntax_error(sql).is_some() => {
            crate::sql::unparsed(sql)
        }
        failure => CliError::new(
            ErrorKind::BadInput,
            crate::eval_reasons::safe_reason(&failure, sql),
        ),
    })?;
    Ok(Envelope::new(
        Command::Eval,
        EvalOutput {
            columns: result
                .columns
                .into_iter()
                .map(|(name, ty)| EvalColumnOutput {
                    name,
                    data_type: ty.to_string(),
                })
                .collect(),
            rows: result
                .rows
                .iter()
                .map(|row| row.iter().map(eval_value_to_json).collect())
                .collect(),
            ordered: result.ordered,
            deterministic: result.deterministic,
            inexact: result.inexact,
            value_table: result.value_table,
            reasons: result.reasons,
        },
    ))
}

// ================================================================================ 6. facts-propagate

pub(crate) fn admission_ctx(now: Option<i64>) -> AdmissionContext {
    let ctx = AdmissionContext::new();
    match now {
        Some(secs) => ctx.at(Timestamp::from_unix_seconds(secs)),
        None => ctx,
    }
}

pub(crate) fn excluded_contract_lines(set: &ContractSet, bridge: &ProverBridge) -> Vec<String> {
    bridge
        .excluded()
        .iter()
        .map(|fact| {
            let codes: Vec<_> = fact.reasons.iter().map(|r| r.code.as_str()).collect();
            let contract = crate::unused_contracts::stated(set.graph(), &fact.fact);
            format!("{} ({}): {contract}", fact.fact, codes.join(", "))
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FactsPropagateOutput {
    pub policy: &'static str,
    /// What each fact id of the report states: the facts assumed and those derived from them.
    pub facts: BTreeMap<String, String>,
    pub assumed_facts: Vec<String>,
    pub excluded_contracts: Vec<String>,
    /// With `without`: the facts that no longer hold when those contracts are dropped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lost: Option<Vec<String>>,
    pub plan_fingerprint: Option<String>,
    pub steps: Vec<StepReport>,
    pub skipped: Vec<SkippedStep>,
    pub notes: BTreeMap<String, Vec<String>>,
    pub unread: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// files.
    pub resolution: InputResolution,
}

/// Propagate admitted contract facts through a Dataform project pipeline.
pub fn facts_propagate(
    project_dir: &Path,
    contracts: Option<&Path>,
    policy: AdmitPolicy,
    now: Option<i64>,
    max_age_seconds: Option<i64>,
    schema: Option<&Path>,
) -> Result<Envelope<FactsPropagateOutput>, CliError> {
    facts_propagate_with_schema(
        project_dir,
        None,
        contracts,
        policy,
        now,
        max_age_seconds,
        &ContractEvidence::default(),
        &[],
        load_schema(schema)?.as_ref(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn facts_propagate_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    contracts: Option<&Path>,
    policy: AdmitPolicy,
    now: Option<i64>,
    max_age_seconds: Option<i64>,
    evidence: &ContractEvidence,
    without: &[String],
    schema: Option<&SchemaFile>,
) -> Result<Envelope<FactsPropagateOutput>, CliError> {
    let pipeline = load_project_with(project_dir, schema, compiled)?;
    let mut set = contracts
        .map(crate::proofs::load_contracts)
        .transpose()?
        .unwrap_or_default();
    let (sel_policy, context) = evidence.admission(&mut set, policy, now, max_age_seconds)?;
    let bridge = ProverBridge::from_contracts(&set, sel_policy, &context);
    let mut graph = FactGraph::new();
    let mut assumed_facts = BTreeSet::new();
    let mut excluded_contracts = excluded_contract_lines(&set, &bridge);
    if sel_policy.kind == PolicyKind::Exploratory {
        for c in bridge.converted() {
            excluded_contracts.push(format!("{} (exploratory_policy)", c.fact));
        }
        for c in bridge.carried() {
            excluded_contracts.push(format!("{} (exploratory_policy)", c.id));
        }
    } else {
        for c in bridge.converted() {
            if let Some(fact) = set.graph().fact(&c.fact) {
                let _ = graph.assume(fact.clone());
                assumed_facts.insert(c.fact.to_string());
            }
        }
        for c in bridge.carried() {
            if let Some(fact) = set.graph().fact(&c.id) {
                let _ = graph.assume(fact.clone());
                assumed_facts.insert(c.id.to_string());
            }
        }
    }
    excluded_contracts.sort();
    let (plan, report) = propagate_pipeline(&pipeline, &mut graph, &Propagator::new());
    let lost = match without {
        [] => None,
        names => Some(lost_facts(&set, &graph, names)?),
    };
    Ok(Envelope::new(
        Command::FactsPropagate,
        FactsPropagateOutput {
            policy: policy.as_str(),
            facts: graph
                .ids()
                .map(|id| (id.to_string(), crate::unused_contracts::stated(&graph, id)))
                .collect(),
            assumed_facts: assumed_facts.into_iter().collect(),
            excluded_contracts,
            lost,
            plan_fingerprint: report.plan_fingerprint,
            steps: report.steps,
            skipped: report.skipped,
            notes: plan.notes,
            unread: read_gaps(&pipeline),
            resolution: pipeline.input_resolution(),
        },
    ))
}

/// The facts of `graph` that need one of the contracts `names` names (a label or a fact id).
fn lost_facts(
    set: &ContractSet,
    graph: &FactGraph,
    names: &[String],
) -> Result<Vec<String>, CliError> {
    let mut dropped: Vec<FactId> = Vec::new();
    for name in names {
        let named = |c: &&kumosql_contracts::Contract| {
            c.label.as_deref() == Some(name.trim()) || c.fact.id().as_str() == name.trim()
        };
        let mut contracts = set.contracts().iter().filter(named).peekable();
        if contracts.peek().is_none() {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "--without names no contract of the file",
            ));
        }
        // a contract that was not admitted supports nothing
        dropped.extend(
            contracts
                .map(|c| c.fact.id())
                .filter(|id| graph.is_given(id)),
        );
    }
    let lost = graph
        .lost_without(&dropped)
        .map_err(|_| CliError::internal("the facts could not be compared"))?;
    Ok(lost.iter().map(ToString::to_string).collect())
}

// ================================================================================ 7. contracts-admit

fn support_label(support: Support) -> &'static str {
    match support {
        Support::Enforced => "enforced",
        Support::Verified => "verified",
        Support::Contract => "contract",
        Support::Derived => "derived",
    }
}

fn carry_reason_label(reason: CarryReason) -> &'static str {
    match reason {
        CarryReason::Scoped => "scoped",
        CarryReason::SqlMatchingUnique => "sql_matching_unique",
        CarryReason::FunctionalDependency => "functional_dependency",
        CarryReason::RowPredicate => "row_predicate",
        CarryReason::ColumnAgreement => "column_agreement",
        CarryReason::Custom => "custom",
        CarryReason::Other => "other",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConvertedFactOutput {
    pub fact: String,
    /// What the contract states: the kind, the table and the columns.
    pub contract: String,
    pub support: &'static str,
    pub authorized: bool,
    pub labels: Vec<String>,
    /// With `--data require_check_sql`: the read-only check of a unique key or NOT NULL fact that
    /// is not authorized (`{sql, expect}`), to run before relying on it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_sql: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CarriedFactOutput {
    pub fact: String,
    pub contract: String,
    pub support: &'static str,
    pub authorized: bool,
    pub reason: &'static str,
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExcludedFactOutput {
    pub fact: String,
    pub contract: String,
    pub labels: Vec<String>,
    pub status: Status,
    pub reason_codes: Vec<&'static str>,
    /// The reasons in words.
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ContractsAdmitOutput {
    pub policy: &'static str,
    pub now: Option<i64>,
    pub max_age_seconds: Option<i64>,
    /// The snapshot the contracts were judged on, when one was given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    pub converted: Vec<ConvertedFactOutput>,
    pub carried: Vec<CarriedFactOutput>,
    pub excluded: Vec<ExcludedFactOutput>,
    pub claims: Vec<String>,
    /// Facts that cannot all hold for a table known to have rows.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<ContractConflictOutput>,
    /// Facts that hold only while a table has no rows.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub only_when_empty: Vec<ContractConflictOutput>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<kumosql_analysis::baseline::GateResult>,
}

/// Facts of a manifest that contradict each other.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContractConflictOutput {
    pub facts: Vec<String>,
    pub labels: Vec<String>,
    /// The table, with the filter that both facts share.
    pub scope: String,
    /// The columns and facts involved, never a value.
    pub detail: String,
}

/// Admit a JSON/YAML contract manifest (or saved facts report) under the chosen policy.
pub fn contracts_admit(
    contracts: &Path,
    policy: AdmitPolicy,
    now: Option<i64>,
    max_age_seconds: Option<i64>,
    schema: Option<&Path>,
) -> Result<Envelope<ContractsAdmitOutput>, CliError> {
    contracts_admit_with(contracts, policy, now, max_age_seconds, schema, None)
}

/// [`contracts_admit`] with a data rule: `require_check_sql` gives the read-only check of every
/// converted unique key and NOT NULL fact that is not authorized.
pub fn contracts_admit_with(
    contracts: &Path,
    policy: AdmitPolicy,
    now: Option<i64>,
    max_age_seconds: Option<i64>,
    schema: Option<&Path>,
    data: Option<&str>,
) -> Result<Envelope<ContractsAdmitOutput>, CliError> {
    load_schema(schema)?;
    let check_sql = contracts_admit_data(data)?;
    contracts_admit_loaded(
        crate::proofs::load_contracts(contracts)?,
        policy,
        now,
        max_age_seconds,
        check_sql,
        &[],
        &ContractEvidence::default(),
    )
}

/// `--data` of `contracts-admit`: only `require_check_sql` changes the output.
pub(crate) fn contracts_admit_data(data: Option<&str>) -> Result<bool, CliError> {
    match data.map(str::trim) {
        None | Some("refuse") => Ok(false),
        Some("require_check_sql") => Ok(true),
        Some(_) => Err(CliError::new(
            ErrorKind::BadArguments,
            "contracts-admit takes --data refuse or require_check_sql",
        )),
    }
}

pub(crate) fn contracts_admit_loaded(
    mut set: ContractSet,
    policy: AdmitPolicy,
    now: Option<i64>,
    max_age_seconds: Option<i64>,
    check_sql: bool,
    nonempty: &[String],
    evidence: &ContractEvidence,
) -> Result<Envelope<ContractsAdmitOutput>, CliError> {
    use kumosql_contracts::ProverFact;
    let (sel_policy, mut ctx) = evidence.admission(&mut set, policy, now, max_age_seconds)?;
    for table in nonempty {
        ctx = ctx.with_nonempty(Scope::all(Relation::new(table)));
    }
    let bridge = ProverBridge::from_contracts(&set, sel_policy, &ctx);
    let converted = bridge
        .converted()
        .iter()
        .map(|f| ConvertedFactOutput {
            fact: f.fact.to_string(),
            contract: crate::unused_contracts::stated(set.graph(), &f.fact),
            support: support_label(f.support),
            authorized: f.authorized,
            labels: f.labels.clone(),
            check_sql: if check_sql && !f.authorized {
                match &f.target {
                    ProverFact::UniqueKey { table, columns } => {
                        kumosql_refactor::assumed_facts::fact_check_sql(table, true, columns)
                    }
                    ProverFact::NotNull { table, column } => {
                        kumosql_refactor::assumed_facts::fact_check_sql(
                            table,
                            false,
                            std::slice::from_ref(column),
                        )
                    }
                    _ => None,
                }
            } else {
                None
            },
        })
        .collect();
    let carried = bridge
        .carried()
        .iter()
        .map(|f| CarriedFactOutput {
            fact: f.id.to_string(),
            contract: crate::unused_contracts::stated(set.graph(), &f.id),
            support: support_label(f.support),
            authorized: f.authorized,
            reason: carry_reason_label(f.reason),
            labels: f.labels.clone(),
        })
        .collect();
    let excluded = bridge
        .excluded()
        .iter()
        .map(|f| ExcludedFactOutput {
            fact: f.fact.to_string(),
            contract: crate::unused_contracts::stated(set.graph(), &f.fact),
            labels: crate::unused_contracts::labels(&set, &f.fact),
            reasons: crate::UnusedContract::new(&set, f).reasons,
            status: f.status,
            reason_codes: {
                let mut codes = Vec::new();
                for r in &f.reasons {
                    let code = r.code.as_str();
                    if !codes.contains(&code) {
                        codes.push(code);
                    }
                }
                codes
            },
        })
        .collect();
    let claims = set.claims().iter().map(|c| c.summary()).collect();
    let clash = |facts: &[FactId], scope: &Scope, detail: &str| ContractConflictOutput {
        facts: facts.iter().map(ToString::to_string).collect(),
        labels: set
            .contracts()
            .iter()
            .filter(|c| facts.contains(&c.fact.id()))
            .filter_map(|c| c.label.clone())
            .collect(),
        scope: scope.to_string(),
        detail: detail.to_string(),
    };
    let consistency = &bridge.admission().consistency;
    let conflicts = consistency
        .conflicts
        .iter()
        .map(|c| clash(&c.facts, &c.scope, &c.detail))
        .collect();
    let only_when_empty = consistency
        .vacuities
        .iter()
        .map(|v| clash(&v.facts, &v.scope, &v.detail))
        .collect();
    Ok(Envelope::new(
        Command::ContractsAdmit,
        ContractsAdmitOutput {
            policy: policy.as_str(),
            now,
            max_age_seconds: sel_policy.max_observation_age_seconds,
            snapshot: evidence.snapshot.clone(),
            converted,
            carried,
            excluded,
            claims,
            conflicts,
            only_when_empty,
            gates: Vec::new(),
        },
    ))
}

// ================================================================================ 8. simplify-fd & 9. ties

pub(crate) fn parse_table_facts(
    input: Option<&JsonInput>,
) -> Result<BTreeMap<String, TableFactsSpec>, CliError> {
    let Some(input) = input else {
        return Ok(BTreeMap::new());
    };
    let text = load_json_input(input, "table facts JSON")?;
    let invalid = |_| {
        CliError::new(
            ErrorKind::BadInput,
            "expected JSON object mapping table names to {unique_keys, not_null, not_nan, functional_dependencies}, or a saved fd-contracts report",
        )
    };
    let mut value: serde_json::Value = serde_json::from_str(&text).map_err(invalid)?;
    if value["schema"] == Command::FdContracts.schema_id() {
        // what the entity contracts of the report state
        value = value["table_facts"].take();
    }
    serde_json::from_value(value).map_err(invalid)
}

pub(crate) fn build_prover_schema(
    schema: Option<&SchemaFile>,
    facts: &BTreeMap<String, TableFactsSpec>,
) -> ProverSchema {
    let mut out = ProverSchema::new();
    let mut tables = crate::sql::tables_from_schema(schema);
    for (name, spec) in facts {
        let entry = tables
            .entry(name.clone())
            .or_insert_with(|| TableSchema::new(Vec::<String>::new()));
        for key in &spec.unique_keys {
            entry.unique_keys.push(key.clone());
        }
        for col in &spec.not_null {
            let lower = col.to_lowercase();
            if !entry.not_null.contains(&lower) {
                entry.not_null.push(lower);
            }
        }
        for col in &spec.not_nan {
            let lower = col.to_lowercase();
            if !entry.not_nan.contains(&lower) {
                entry.not_nan.push(lower);
            }
        }
        for fd in &spec.functional_dependencies {
            entry.functional_dependencies.push(fd.clone());
        }
    }
    for (name, table) in tables {
        out.add_table(&name, table);
    }
    out
}

fn rewrite_kind_label(kind: RewriteKind) -> &'static str {
    match kind {
        RewriteKind::GroupByDependentsRemoved => "group_by_dependents_removed",
        RewriteKind::PartitionByDependentsRemoved => "partition_by_dependents_removed",
        RewriteKind::DistinctToGroupBy => "distinct_to_group_by",
        RewriteKind::DistinctRemovedByKey => "distinct_removed_by_key",
        RewriteKind::AggregateOverDetermined => "aggregate_over_determined",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AppliedRewriteOutput {
    pub kind: &'static str,
    pub location: String,
    pub detail: String,
    pub premises: Vec<String>,
}

impl From<AppliedRewrite> for AppliedRewriteOutput {
    fn from(r: AppliedRewrite) -> Self {
        Self {
            kind: rewrite_kind_label(r.kind),
            location: r.location,
            detail: r.detail,
            premises: r.premises,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeclinedOutput {
    pub location: String,
    pub reason: String,
    /// The typed reason (`missing_schema`, `unsupported_syntax`, ...) when the decline has one:
    /// a wildcard that is not expanded names what its columns lack. Absent for the other declines.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<&'static str>,
}

impl From<Declined> for DeclinedOutput {
    fn from(d: Declined) -> Self {
        Self {
            location: d.location,
            reason: d.reason,
            code: d.code.map(UnknownReasonCode::as_str),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SimplifyFdOutput {
    pub sql: String,
    pub changed: bool,
    pub applied: Vec<AppliedRewriteOutput>,
    pub declined: Vec<DeclinedOutput>,
    pub assumptions: Vec<String>,
}

/// Functional-dependency-driven query simplification (`kumosql_prover::fd_rewrite`). `contracts`
/// is a contract manifest or a saved facts report whose facts count beside `fds`.
pub fn simplify_fd(
    sql: &str,
    fds: Option<&JsonInput>,
    contracts: Option<&Path>,
    representative: RepresentativeKind,
    distinct: bool,
    partition_by: bool,
    schema: Option<&Path>,
) -> Result<Envelope<SimplifyFdOutput>, CliError> {
    simplify_fd_with_schema(
        sql,
        fds,
        contracts,
        representative,
        distinct,
        partition_by,
        load_schema(schema)?.as_ref(),
    )
}

pub(crate) fn simplify_fd_with_schema(
    sql: &str,
    fds: Option<&JsonInput>,
    contracts: Option<&Path>,
    representative: RepresentativeKind,
    distinct: bool,
    partition_by: bool,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<SimplifyFdOutput>, CliError> {
    let facts = parse_table_facts(fds)?;
    let mut prover_schema = build_prover_schema(schema, &facts);
    crate::proof_project::add_tables(&mut prover_schema, schema)?;
    if let Some(path) = contracts {
        crate::proofs::apply_contracts(&crate::proofs::load_contracts(path)?, &mut prover_schema);
    }
    align_prover_schema_to_sql(&mut prover_schema, sql);
    let defaults = SimplifyOptions::default();
    let opts = SimplifyOptions {
        representative: representative.to_prover(),
        distinct,
        partition_by,
        expand_wildcards: true,
        canonical_aggregates: defaults.canonical_aggregates,
        comparison_only: defaults.comparison_only,
    };
    let result = simplify_sql(sql, &prover_schema, &opts).map_err(|_| crate::sql::unparsed(sql))?;
    Ok(Envelope::new(
        Command::SimplifyFd,
        SimplifyFdOutput {
            changed: result.changed(),
            sql: result.sql(),
            applied: result.applied.into_iter().map(Into::into).collect(),
            declined: result.declined.into_iter().map(Into::into).collect(),
            assumptions: result.assumptions,
        },
    ))
}

/// Align schema/facts table keys to the exact case written in `sql` when there is a unique
/// case-insensitive match and neither the query nor the schema contains distinct tables that
/// differ only by case. This lets lowercase `facts` / `SchemaFile` outputs compose seamlessly
/// with `simplify-fd` on uppercase/mixed-case SQL without weakening case-sensitive lookup.
fn align_prover_schema_to_sql(schema: &mut ProverSchema, sql: &str) {
    align_prover_schema_to_sqls(schema, &[sql]);
}

/// Align schema/facts table keys to the exact case written in `sqls` when there is a unique
/// case-insensitive match and neither the queries nor the schema contain distinct tables that
/// differ only by case. This lets lowercase `facts` / `SchemaFile` outputs compose seamlessly
/// with `simplify-fd` and `prove` on uppercase/mixed-case SQL without weakening case-sensitive lookup.
pub(crate) fn align_prover_schema_to_sqls(schema: &mut ProverSchema, sqls: &[&str]) {
    if schema.tables.is_empty() {
        return;
    }
    let mut referenced: Vec<String> = Vec::new();
    let mut ref_lower_counts: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for sql in sqls {
        let parse_src = kumosql_sql::mask_sqlx(sql)
            .map(|m| m.masked)
            .unwrap_or_else(|_| (*sql).to_string());
        for table in tables_named(&parse_src) {
            let key = kumosql_prover::schema::normalize_table_key(&table.dotted());
            if key.is_empty() {
                continue;
            }
            ref_lower_counts
                .entry(key.to_lowercase())
                .or_default()
                .insert(key.clone());
            if !referenced.contains(&key) {
                referenced.push(key);
            }
        }
    }
    let mut schema_lower_counts: BTreeMap<String, usize> = BTreeMap::new();
    for key in schema.tables.keys() {
        *schema_lower_counts.entry(key.to_lowercase()).or_default() += 1;
    }
    let mut additions: Vec<(String, TableSchema)> = Vec::new();
    // a table written as `${ref(...)}` is matched later, by its own rules
    let mut described = referenced.is_empty() || sqls.iter().any(|sql| sql.contains("${"));
    for wanted in referenced {
        if schema.resolve_key(&wanted).is_some() {
            described = true;
            continue;
        }
        let wanted_lower = wanted.to_lowercase();
        if ref_lower_counts
            .get(&wanted_lower)
            .is_some_and(|variants| variants.len() > 1)
        {
            continue;
        }
        // Exact case-insensitive match first, then unique case-insensitive dotted suffix match.
        let mut exact_ci = schema
            .tables
            .iter()
            .filter(|(k, _)| k.to_lowercase() == wanted_lower);
        let matched = match (exact_ci.next(), exact_ci.next()) {
            (Some((k, t)), None)
                if schema_lower_counts.get(&k.to_lowercase()).copied() == Some(1) =>
            {
                Some(t.clone())
            }
            (Some(_), Some(_)) => None,
            (None, _) => {
                let suffix = format!(".{wanted_lower}");
                let mut suffix_ci = schema
                    .tables
                    .iter()
                    .filter(|(k, _)| k.to_lowercase().ends_with(&suffix));
                match (suffix_ci.next(), suffix_ci.next()) {
                    (Some((k, t)), None)
                        if schema_lower_counts.get(&k.to_lowercase()).copied() == Some(1) =>
                    {
                        Some(t.clone())
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        if let Some(table) = matched {
            additions.push((wanted, table));
        }
    }
    if !described && additions.is_empty() {
        // Every table of the schema is another one: it says nothing about these queries. A schema
        // without their tables would keep the prover from trying rows for them.
        schema.tables.clear();
        return;
    }
    for (name, table) in additions {
        schema.add_table(&name, table);
    }
}

/// The tables a query reads, or the statements of a script read or write. Empty for text that does
/// not parse.
pub(crate) fn tables_named(sql: &str) -> Vec<kumosql_sql::TableName> {
    if let Ok(query) = kumosql_sql::parse_query(sql) {
        return query.referenced_tables();
    }
    let statements = kumosql_sql::parse_statements(sql).unwrap_or_default();
    statements
        .iter()
        .flat_map(|s| s.referenced_tables().into_iter().chain(s.target_table()))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TiesOutput {
    pub deterministic: bool,
    pub findings: Vec<TieFinding>,
    pub sites_checked: usize,
    pub judged_assuming: Vec<String>,
    pub unsupported: Option<String>,
}

/// Tie-determinism inspection (`kumosql_prover::tie_determinism`). `contracts` is a contract
/// manifest or a saved facts report whose facts count beside `facts_input`.
pub fn ties(
    sql: &str,
    facts_input: Option<&JsonInput>,
    contracts: Option<&Path>,
    schema: Option<&Path>,
) -> Result<Envelope<TiesOutput>, CliError> {
    ties_with_schema(sql, facts_input, contracts, load_schema(schema)?.as_ref())
}

/// The column types of `schema` and the keys, `NOT NULL` columns and dependencies of a table facts
/// input, of contracts and of the project of this run ([`crate::ProofProject`]), for the tie
/// analysis.
pub(crate) fn tie_facts(
    facts_input: Option<&JsonInput>,
    contracts: Option<&Path>,
    schema: Option<&SchemaFile>,
) -> Result<TieFacts, CliError> {
    let parsed_facts = parse_table_facts(facts_input)?;
    let mut facts = TieFacts::default();
    if let Some(catalog) = schema {
        for (table, fields) in &catalog.tables {
            let types = fields
                .iter()
                .filter_map(|f| {
                    let t = f.field_type.as_ref()?;
                    let t = if f.is_repeated() {
                        format!("ARRAY<{t}>")
                    } else {
                        t.clone()
                    };
                    Some((f.name.clone(), t))
                })
                .collect::<HashMap<_, _>>();
            facts.types.insert(table.clone(), types);
        }
    }
    for (table, spec) in parsed_facts {
        if !spec.unique_keys.is_empty() {
            facts.unique_keys.insert(table.clone(), spec.unique_keys);
        }
        if !spec.not_null.is_empty() {
            facts.not_null.insert(table.clone(), spec.not_null);
        }
        if !spec.functional_dependencies.is_empty() {
            facts
                .functional_dependencies
                .insert(table, spec.functional_dependencies);
        }
    }
    let mut more = ProverSchema::new();
    crate::proof_project::add_tables(&mut more, schema)?;
    if let Some(path) = contracts {
        crate::proofs::apply_contracts(&crate::proofs::load_contracts(path)?, &mut more);
    }
    let TieFacts {
        unique_keys,
        types,
        not_null,
        functional_dependencies,
    } = more.tie_facts();
    for (table, columns) in types {
        let known = facts.types.entry(table).or_default();
        for (column, ty) in columns {
            known.entry(column).or_insert(ty);
        }
    }
    for (table, keys) in unique_keys {
        facts.unique_keys.entry(table).or_default().extend(keys);
    }
    for (table, columns) in not_null {
        facts.not_null.entry(table).or_default().extend(columns);
    }
    for (table, fds) in functional_dependencies {
        let known = facts.functional_dependencies.entry(table).or_default();
        known.extend(fds);
    }
    Ok(facts)
}

pub(crate) fn ties_with_schema(
    sql: &str,
    facts_input: Option<&JsonInput>,
    contracts: Option<&Path>,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<TiesOutput>, CliError> {
    let facts = tie_facts(facts_input, contracts, schema)?;
    let report = check_tie_determinism_with(sql, &facts);
    let unsupported = report.unsupported.as_deref().map(|msg| {
        if msg.starts_with("parse error:") {
            crate::sql::unparsed(sql).message
        } else {
            match msg {
                "pipe syntax" => "the tie analysis does not read pipe syntax",
                "named windows" => "the tie analysis does not read named windows (WINDOW w AS ...)",
                m if m.starts_with("dynamic SQLX") => {
                    "a SQLX expression can stand for any SQL, so ties cannot be judged: compile the SQLX first"
                }
                _ => "unsupported SQL or SQLX construct for tie analysis",
            }
            .to_string()
        }
    });
    let deterministic = unsupported.is_none() && report.findings.is_empty();
    Ok(Envelope::new(
        Command::Ties,
        TiesOutput {
            deterministic,
            findings: report.findings,
            sites_checked: report.sites_checked,
            judged_assuming: report.judged_assuming,
            unsupported,
        },
    ))
}

// ================================================================================ 10. pipeline-graph

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PipelineGraphOutput {
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    pub order: Vec<String>,
    pub layers: Vec<Vec<String>>,
    pub roots: Vec<String>,
    pub leaves: Vec<String>,
    pub cycles: Vec<Vec<String>>,
    /// Each cycle with its edges, their origins and a class; absent when there is none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycle_details: Option<kumosql_pipeline::cycles::CycleReport>,
    pub datasets: BTreeMap<String, Vec<String>>,
    /// What the job history of `--jobs` added; absent without it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observations: Option<GraphObservations>,
    pub unread: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// files.
    pub resolution: InputResolution,
}

/// How the job history of `pipeline-graph --jobs` was read into the graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GraphObservations {
    /// Reads in the history, with a script's jobs reduced to the tables they read and wrote.
    pub reads: usize,
    /// Reads that add no edge: the job wrote no table, or its row names no table it read.
    pub unattributed: usize,
    /// References and destinations that are not in the project, with the first of them. They are
    /// nodes of the graph with `resolved: false` when an edge names them.
    pub unresolved: usize,
    pub unresolved_samples: Vec<JsonValue>,
    /// Rows whose creation time could not be read, so they say nothing about when.
    pub invalid_timestamps: usize,
    /// The first reads that add no edge, each with its reason: `missing_destination` or
    /// `no_references`.
    pub unattributed_samples: Vec<JsonValue>,
    /// With `--jobs-where`: reads left out because they do not match.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filtered: Option<usize>,
}

/// The fields and values of `--jobs-where FIELD=VALUE`, which a job must all have.
fn observation_scope(specs: &[String]) -> Result<Option<BTreeMap<String, JsonValue>>, CliError> {
    let mut scope = BTreeMap::new();
    for spec in specs {
        let (field, value) = spec
            .split_once('=')
            .filter(|(field, _)| !field.trim().is_empty())
            .ok_or_else(|| {
                CliError::new(ErrorKind::BadArguments, "--jobs-where expects FIELD=VALUE")
            })?;
        let value = JsonValue::String(value.to_string());
        if scope.insert(field.trim().to_string(), value).is_some() {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "--jobs-where names one field twice",
            ));
        }
    }
    Ok((!scope.is_empty()).then_some(scope))
}

/// Dataform project DAG nodes, edges, topological layers, roots, leaves, and cycles.
pub fn pipeline_graph(
    project_dir: &Path,
    schema: Option<&Path>,
) -> Result<Envelope<PipelineGraphOutput>, CliError> {
    pipeline_graph_with_schema(project_dir, None, &[], &[], load_schema(schema)?.as_ref())
}

pub(crate) fn pipeline_graph_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    jobs: &[PathBuf],
    jobs_where: &[String],
    schema: Option<&SchemaFile>,
) -> Result<Envelope<PipelineGraphOutput>, CliError> {
    if !jobs_where.is_empty() && jobs.is_empty() {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "--jobs-where needs --jobs",
        ));
    }
    let scope = observation_scope(jobs_where)?;
    let mut reads = crate::job_history::job_reads(jobs)?;
    crate::job_history::forget_result_tables(&mut reads);
    if let Some(scope) = &scope {
        for field in scope
            .keys()
            .filter(|field| !matches!(field.as_str(), "job_id" | "destination"))
        {
            if !reads.iter().any(|read| read.attributes.contains_key(field)) {
                return Err(CliError::new(
                    ErrorKind::BadInput,
                    "--jobs-where names a field that no job of the history has",
                ));
            }
        }
        for read in &mut reads {
            // an export writes numbers and booleans as such, a flag is text
            for value in read.attributes.values_mut() {
                if matches!(value, JsonValue::Bool(_) | JsonValue::Number(_)) {
                    *value = JsonValue::String(value.to_string());
                }
            }
        }
    }
    let pipeline = load_project_with(project_dir, schema, compiled)?;
    let options = GraphOptions {
        observation_scope: scope,
    };
    let graph = build_query_graph(&pipeline, &reads, &options);
    let observations = (!jobs.is_empty()).then(|| GraphObservations {
        reads: reads.len(),
        unattributed: graph.unattributed_observation_count,
        unresolved: graph.unresolved_observation_count,
        unresolved_samples: graph.unresolved_observation_samples.clone(),
        invalid_timestamps: graph.invalid_timestamp_count,
        unattributed_samples: graph.unattributed_observation_samples.clone(),
        filtered: graph
            .observation_scope_applied
            .then_some(graph.filtered_observation_count),
    });
    let mut layer_map: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
    let mut incoming: BTreeSet<&str> = BTreeSet::new();
    let mut outgoing: BTreeSet<&str> = BTreeSet::new();
    for edge in &graph.edges {
        outgoing.insert(edge.upstream.as_str());
        incoming.insert(edge.downstream.as_str());
    }
    let mut roots = BTreeSet::new();
    let mut leaves = BTreeSet::new();
    for node in &graph.nodes {
        layer_map
            .entry(node.depth)
            .or_default()
            .insert(node.id.clone());
        if !incoming.contains(node.id.as_str()) {
            roots.insert(node.id.clone());
        }
        if !outgoing.contains(node.id.as_str()) {
            leaves.insert(node.id.clone());
        }
    }
    let layers = layer_map
        .into_values()
        .map(|s| s.into_iter().collect())
        .collect();
    Ok(Envelope::new(
        Command::PipelineGraph,
        PipelineGraphOutput {
            nodes: graph.nodes,
            edges: graph.edges,
            order: graph.order,
            layers,
            roots: roots.into_iter().collect(),
            leaves: leaves.into_iter().collect(),
            cycles: graph.cycles,
            cycle_details: Some(pipeline.cycle_report()).filter(|r| !r.is_empty()),
            datasets: graph.datasets,
            observations,
            unread: read_gaps(&pipeline),
            resolution: pipeline.input_resolution(),
        },
    ))
}

// ================================================================================ 11. impact

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImpactOutput {
    #[serde(flatten)]
    pub impact: ChangeImpact,
    /// Jobs of the history (`--jobs`) that read the target or an affected model and wrote no table,
    /// by table. `observed` lists the tables that jobs built.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub queried: Vec<crate::job_history::QueriedTable>,
    pub unread: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// files.
    pub resolution: InputResolution,
    /// Readers outside the project (from `--usage`) that the change reaches: the target's own
    /// readers (by column when the change is to one), then the readers of every affected model.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub external_consumers: Vec<serde_json::Value>,
    /// Readers in `--usage` of tables the project does not have: no change reaches them here.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unmatched_external_consumers: Vec<serde_json::Value>,
    /// With `--jobs`: as for [`crate::CompiledLineageOutput::jobs_read`].
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub jobs_read: BTreeMap<String, usize>,
    /// For a change to a column: every column built from it, with the transform of each hop and
    /// where it came from, and every reader outside the project of those columns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column_impact: Option<crate::column_impact::ColumnImpactReport>,
}

/// The reads that report dependency files declare, together.
fn read_report_dependencies(files: &[PathBuf]) -> Result<ReportDependencies, CliError> {
    let mut all = ReportDependencies::default();
    for file in files {
        require_file(file, "report dependency file")?;
        all.extend(ReportDependencies::read_json(file).map_err(|_| {
            CliError::new(
                ErrorKind::BadInput,
                format!(
                    "{} is not a report dependency file (version 1 JSON)",
                    display_name(file)
                ),
            )
        })?);
    }
    Ok(all)
}

/// Downstream blast radius for changing a table or column in a Dataform project.
pub fn impact(
    project_dir: &Path,
    table: &str,
    column: Option<&str>,
    kind: Option<ImpactKind>,
    schema: Option<&Path>,
) -> Result<Envelope<ImpactOutput>, CliError> {
    impact_with_schema(
        project_dir,
        None,
        table,
        column,
        kind,
        load_schema(schema)?.as_ref(),
        &[],
        &crate::column_impact::ImpactView::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn impact_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    table: &str,
    column: Option<&str>,
    kind: Option<ImpactKind>,
    schema: Option<&SchemaFile>,
    usage: &[PathBuf],
    view: &crate::column_impact::ImpactView,
) -> Result<Envelope<ImpactOutput>, CliError> {
    if view.summary && view.format == crate::lineage::RecordFormat::Ndjson {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "--summary prints one document of counts; it cannot be combined with --format ndjson",
        ));
    }
    if view.format == crate::lineage::RecordFormat::Ndjson && column.is_none() {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "--format ndjson lists the edges of a column: name one with --column or --target",
        ));
    }
    if column.is_none() && (view.summary || view.depth.is_some()) {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "--summary and --depth are about a column: name one with --column or --target",
        ));
    }
    let resolved_kind = kind.unwrap_or(if column.is_some() {
        ImpactKind::DropColumn
    } else {
        ImpactKind::DropTable
    });
    let change_kind = resolved_kind.to_pipeline();
    if change_kind.needs_column() && column.is_none_or(|c| c.trim().is_empty()) {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "this change kind requires a column name",
        ));
    }
    let mut pipeline = load_project_with(project_dir, schema, compiled)?;
    let mut reads = Vec::new();
    let mut jobs_read = BTreeMap::new();
    if view.jobs.is_empty() && !view.procedures.is_empty() {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "--procedures needs --jobs",
        ));
    }
    if !view.jobs.is_empty() {
        (pipeline, reads, jobs_read) =
            crate::lineage::attach_recorded_jobs(&pipeline, &view.jobs, &view.procedures)?;
        crate::job_history::forget_result_tables(&mut reads);
    }
    crate::project_scan::add_views(&mut pipeline)?;
    crate::project_scan::add_known_lineage(&mut pipeline)?;
    let reports = read_report_dependencies(&view.reports)?;
    let assess = |scope: Option<BTreeSet<String>>| {
        let options = ImpactOptions { scope, owned: None };
        assess_change_with_reports(
            &pipeline,
            change_kind,
            table,
            column,
            &reads,
            &options,
            &reports,
        )
        .map_err(|error| {
            CliError::new(
                ErrorKind::BadArguments,
                match error {
                    PipelineError::AmbiguousReportTable { .. } => {
                        "several tables of the project and of --reports match the target: name it \
                         as project.dataset.table"
                    }
                    _ => "impact could not be assessed for the requested target and change kind",
                },
            )
        })
    };
    let scope =
        crate::parity_analysis::selected_models(&pipeline, &view.select, &view.tags, &view.folders);
    let result = assess(scope.clone())?;
    // Readers outside the project are reached through every affected model, listed or not.
    let affected = |impact: &ChangeImpact| -> Vec<String> {
        impact.affected.iter().map(|m| m.model.clone()).collect()
    };
    let reached = match scope {
        Some(_) => affected(&assess(None)?),
        None => affected(&result),
    };
    let queried = {
        let target = pipeline.resolve(table).unwrap_or_else(|| table.to_string());
        let tables = reached.iter().cloned().chain([target]).collect();
        crate::job_history::queried_tables(&pipeline, &reads, &tables)
    };
    let usage = crate::load_usage_opt(usage)?;
    let column_impact = column.and_then(|column| {
        // a target the project does not know has no columns to follow; the report says so already
        let found = kumosql_pipeline::targeted::column_impact(&pipeline, table, column, view.depth);
        found
            .ok()
            .map(|found| crate::column_impact::report(&found, usage.as_ref(), view.summary))
    });
    let mut unmatched_external_consumers = Vec::new();
    let external_consumers = match usage {
        None => Vec::new(),
        Some(usage) => {
            let tag = |entries: Vec<serde_json::Value>, why: &str| {
                entries
                    .into_iter()
                    .map(|mut e| {
                        e["reason"] = serde_json::json!(why);
                        e
                    })
                    .collect::<Vec<_>>()
            };
            // a column change reaches the readers of that column; the readers of what is built on
            // the table are listed at table level, columns are not carried through
            let changed: Option<BTreeSet<String>> = column
                .filter(|_| change_kind.needs_column())
                .map(|c| BTreeSet::from([c.trim().to_lowercase()]));
            let mut all = tag(
                usage.affected(table, changed.as_ref()),
                change_kind.as_str(),
            );
            for model in &reached {
                all.extend(tag(usage.affected(model, None), "downstream_of_target"));
            }
            unmatched_external_consumers = tag(
                usage.unmatched(|name| {
                    pipeline.resolve(name).is_some() || all.iter().any(|e| e["table"] == name)
                }),
                "table_not_in_project",
            );
            all
        }
    };
    Ok(Envelope::new(
        Command::Impact,
        ImpactOutput {
            impact: result,
            queried,
            unread: read_gaps(&pipeline),
            resolution: pipeline.input_resolution(),
            external_consumers,
            unmatched_external_consumers,
            jobs_read,
            column_impact,
        },
    ))
}

// ================================================================================ 12. schema-change

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkippedSchemaChange {
    pub table: String,
    pub change: SchemaChange,
    pub reason: &'static str,
}

/// A model that a change of a table or a nested field reaches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SnapshotReader {
    pub model: String,
    pub severity: Severity,
    /// 1 for a model that reads the table itself.
    pub distance: usize,
}

/// A table that only one of the two snapshots lists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SnapshotTable {
    pub table: String,
    /// `removed`: only the earlier snapshot lists it. `added`: only the later one does.
    pub change: &'static str,
    /// The models that a removed table takes down, the closest first.
    pub readers: Vec<SnapshotReader>,
    /// Models whose use of the table cannot be read.
    pub unknown: Vec<UnknownReader>,
}

/// A change inside a record column.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NestedFieldChange {
    pub table: String,
    /// The path of the field: `payload.customer.id`.
    pub field: String,
    /// `removed`, `added` or `retyped`.
    pub change: &'static str,
    /// The new type of a retyped field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// The models that read a removed or retyped field, the closest first.
    pub readers: Vec<SnapshotReader>,
    pub unknown: Vec<UnknownReader>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SchemaChangeOutput {
    pub diff: PipelineDiff,
    pub effects: Vec<SchemaChangeReport>,
    /// Tables that only one snapshot lists.
    pub tables: Vec<SnapshotTable>,
    /// Fields of record columns that differ.
    pub nested_fields: Vec<NestedFieldChange>,
    pub skipped: Vec<SkippedSchemaChange>,
    pub unread: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// files.
    pub resolution: InputResolution,
}

/// The type of a field, with `ARRAY<...>` for a repeated one. `None` when the file gives none.
fn whole_type(field: &SchemaField) -> Option<String> {
    let name = field.field_type.as_ref()?.trim();
    let name = match name.to_ascii_uppercase().as_str() {
        "INTEGER" => "INT64",
        "FLOAT" => "FLOAT64",
        "BOOLEAN" => "BOOL",
        "RECORD" => "STRUCT",
        _ => name,
    };
    let array = name.to_ascii_uppercase().starts_with("ARRAY");
    Some(if field.is_repeated() && !array {
        format!("ARRAY<{name}>")
    } else {
        name.to_string()
    })
}

/// The new type of a field whose type is known in both snapshots and differs.
fn new_type(before: &SchemaField, after: &SchemaField) -> Option<String> {
    let (old, new) = (whole_type(before)?, whole_type(after)?);
    // a bare STRUCT leaves its fields out, so it does not differ from one that lists them
    let bare = |short: &str, long: &str| {
        let short = short.trim_end_matches('>').to_ascii_uppercase();
        short.ends_with("STRUCT") && long.to_ascii_uppercase().starts_with(&short)
    };
    let same = old.eq_ignore_ascii_case(&new) || bare(&old, &new) || bare(&new, &old);
    (!same).then_some(new)
}

fn named<'f>(fields: &'f [SchemaField], name: &str) -> Option<&'f SchemaField> {
    fields.iter().find(|f| f.name.eq_ignore_ascii_case(name))
}

/// `--rename TABLE.OLD=NEW`, by table and by old column, both in lower case.
type ColumnRenames = BTreeMap<String, BTreeMap<String, String>>;

/// Read the renames. Each one names a table of both snapshots, a column that only the earlier one
/// has and a column that only the later one has.
fn column_renames(
    specs: &[String],
    before: &SchemaFile,
    after: &SchemaFile,
) -> Result<ColumnRenames, CliError> {
    let bad = |message: &str| CliError::new(ErrorKind::BadArguments, message);
    let mut out = ColumnRenames::new();
    for spec in specs {
        let text = spec.replace('`', "");
        let parts = text.split_once('=').and_then(|(left, to)| {
            let (table, column) = left.trim().rsplit_once('.')?;
            Some((table.trim(), column.trim(), to.trim()))
        });
        let (table, old, new) = parts
            .filter(|(table, old, new)| !table.is_empty() && !old.is_empty() && !new.is_empty())
            .ok_or_else(|| bad("--rename takes TABLE.OLD=NEW"))?;
        let ending = format!(".{}", table.to_lowercase());
        let mut keys = before.tables.keys().filter(|key| {
            let key = key.to_lowercase();
            key == ending[1..] || key.ends_with(&ending)
        });
        let (Some(key), None) = (keys.next(), keys.next()) else {
            return Err(bad(
                "--rename names no single table of the --before snapshot",
            ));
        };
        let after_fields = after
            .tables
            .get(key)
            .ok_or_else(|| bad("--rename names a table that the --after snapshot does not list"))?;
        let fields = &before.tables[key];
        if named(fields, old).is_none() || named(after_fields, old).is_some() {
            return Err(bad(
                "the old column of --rename must be in the --before snapshot and not in --after",
            ));
        }
        let Some(target) = named(after_fields, new).filter(|_| named(fields, new).is_none()) else {
            return Err(bad(
                "the new column of --rename must be in the --after snapshot and not in --before",
            ));
        };
        let of_table = out.entry(key.clone()).or_default();
        if of_table.values().any(|to| to.eq_ignore_ascii_case(new))
            || of_table
                .insert(old.to_lowercase(), target.name.clone())
                .is_some()
        {
            return Err(bad("two --rename options are about the same column"));
        }
    }
    Ok(out)
}

/// The changes of the columns of the tables that both snapshots list.
fn column_changes(
    before: &SchemaFile,
    after: &SchemaFile,
    renames: &ColumnRenames,
) -> Vec<(String, SchemaChange)> {
    let none = BTreeMap::new();
    let mut changes = Vec::new();
    for (table, old) in &before.tables {
        let Some(new) = after.tables.get(table) else {
            continue;
        };
        let renamed = renames.get(table).unwrap_or(&none);
        let mut push = |change| changes.push((table.clone(), change));
        let sorted = |fields: &[SchemaField]| -> BTreeMap<String, SchemaField> {
            let by_name = |f: &SchemaField| (f.name.to_lowercase(), f.clone());
            fields.iter().map(by_name).collect()
        };
        let (old, new) = (sorted(old), sorted(new));
        for column in old.keys().filter(|column| !new.contains_key(*column)) {
            push(match renamed.get(column) {
                Some(to) => SchemaChange::RenameColumn {
                    column: column.clone(),
                    to: to.clone(),
                },
                None => SchemaChange::DropColumn {
                    column: column.clone(),
                },
            });
        }
        let is_target = |column: &str| renamed.values().any(|to| to.eq_ignore_ascii_case(column));
        for column in new.keys() {
            if !old.contains_key(column) && !is_target(column) {
                push(SchemaChange::AddColumn {
                    column: column.clone(),
                });
            }
        }
        for (column, field) in &old {
            let now = match renamed.get(column) {
                Some(to) => new.get(&to.to_lowercase()),
                None => new.get(column),
            };
            if let Some(to) = now.and_then(|now| new_type(field, now)) {
                push(SchemaChange::RetypeColumn {
                    column: column.clone(),
                    to,
                });
            }
        }
    }
    changes
}

/// A change of one field inside a record: its path, what happened, and its new type.
type FieldChange = (String, &'static str, Option<String>);

/// Collect the changes below a record. Nothing is said of a record whose fields one snapshot does
/// not list.
fn nested_changes(
    path: &str,
    before: &[SchemaField],
    after: &[SchemaField],
    out: &mut Vec<FieldChange>,
) {
    if before.is_empty() || after.is_empty() {
        return;
    }
    let at = |field: &SchemaField| format!("{path}.{}", field.name.to_lowercase());
    for old in before {
        match named(after, &old.name) {
            None => out.push((at(old), "removed", None)),
            Some(new) => {
                if let Some(to) = new_type(old, new) {
                    out.push((at(old), "retyped", Some(to)));
                }
                nested_changes(&at(old), &old.fields, &new.fields, out);
            }
        }
    }
    for new in after.iter().filter(|f| named(before, &f.name).is_none()) {
        out.push((at(new), "added", None));
    }
}

/// The models a change reaches, the closest first, and those whose use of it cannot be read.
fn snapshot_readers(
    pipeline: &Pipeline,
    kind: ChangeKind,
    table: &str,
    column: Option<&str>,
) -> (Vec<SnapshotReader>, Vec<UnknownReader>) {
    let Ok(impact) = assess_change(pipeline, kind, table, column, &[]) else {
        return (Vec::new(), Vec::new());
    };
    let mut readers: Vec<SnapshotReader> = impact
        .affected
        .into_iter()
        .map(|a| SnapshotReader {
            model: a.model,
            severity: a.severity,
            distance: a.distance,
        })
        .collect();
    readers.sort_by(|a, b| (a.distance, &a.model).cmp(&(b.distance, &b.model)));
    (readers, impact.unknown)
}

fn table_changes(
    pipeline: &Pipeline,
    before: &SchemaFile,
    after: &SchemaFile,
) -> Vec<SnapshotTable> {
    let removed = before
        .tables
        .keys()
        .filter(|t| !after.tables.contains_key(*t));
    let added = after
        .tables
        .keys()
        .filter(|t| !before.tables.contains_key(*t));
    let mut out: Vec<SnapshotTable> = removed
        .map(|table| {
            let (readers, unknown) = snapshot_readers(pipeline, ChangeKind::DropTable, table, None);
            SnapshotTable {
                table: table.clone(),
                change: "removed",
                readers,
                unknown,
            }
        })
        .collect();
    out.extend(added.map(|table| SnapshotTable {
        table: table.clone(),
        change: "added",
        readers: Vec::new(),
        unknown: Vec::new(),
    }));
    out
}

fn nested_field_changes(
    pipeline: &Pipeline,
    before: &SchemaFile,
    after: &SchemaFile,
) -> Vec<NestedFieldChange> {
    let mut out = Vec::new();
    for (table, fields) in &before.tables {
        let Some(now) = after.tables.get(table) else {
            continue;
        };
        let mut changes = Vec::new();
        for field in fields {
            if let Some(new) = named(now, &field.name) {
                let path = field.name.to_lowercase();
                nested_changes(&path, &field.fields, &new.fields, &mut changes);
            }
        }
        for (field, change, to) in changes {
            let kind = match change {
                "removed" => Some(ChangeKind::DropColumn),
                "retyped" => Some(ChangeKind::ChangeExpression),
                _ => None,
            };
            let (readers, unknown) = kind.map_or_else(Default::default, |kind| {
                snapshot_readers(pipeline, kind, table, Some(&field))
            });
            out.push(NestedFieldChange {
                table: table.clone(),
                field,
                change,
                to,
                readers,
                unknown,
            });
        }
    }
    out
}

/// Compare two schema snapshots against a Dataform project: pipeline diff plus downstream effects.
pub fn schema_change(
    project_dir: &Path,
    before_schema: &Path,
    after_schema: &Path,
) -> Result<Envelope<SchemaChangeOutput>, CliError> {
    schema_change_with(project_dir, None, before_schema, after_schema, &[])
}

/// [`schema_change`] of a project with its compiled graph, and with the columns that were renamed
/// (`TABLE.OLD=NEW`). A rename that is not given is a dropped column and an added one.
pub fn schema_change_with(
    project_dir: &Path,
    compiled: Option<&Path>,
    before_schema: &Path,
    after_schema: &Path,
    renames: &[String],
) -> Result<Envelope<SchemaChangeOutput>, CliError> {
    let before = load_schema(Some(before_schema))?.ok_or_else(|| {
        CliError::new(ErrorKind::BadArguments, "a before schema file is required")
    })?;
    let after = load_schema(Some(after_schema))?.ok_or_else(|| {
        CliError::new(ErrorKind::BadArguments, "an after schema file is required")
    })?;
    let renames = column_renames(renames, &before, &after)?;
    let mut before_pipeline = load_project_and_views(project_dir, Some(&before), compiled)?;
    let mut after_pipeline = load_project_and_views(project_dir, Some(&after), compiled)?;
    crate::project_scan::add_known_lineage(&mut before_pipeline)?;
    crate::project_scan::add_known_lineage(&mut after_pipeline)?;
    let diff = diff_pipelines(&before_pipeline, &after_pipeline);
    let mut effects = Vec::new();
    let mut skipped = Vec::new();
    for (table, change) in column_changes(&before, &after, &renames) {
        match assess_schema_change(&before_pipeline, &table, &change) {
            Ok(report) => effects.push(report),
            Err(_) => skipped.push(SkippedSchemaChange {
                table,
                change,
                reason: "table columns unavailable for downstream schema-change assessment",
            }),
        }
    }
    Ok(Envelope::new(
        Command::SchemaChange,
        SchemaChangeOutput {
            diff,
            effects,
            tables: table_changes(&before_pipeline, &before, &after),
            nested_fields: nested_field_changes(&before_pipeline, &before, &after),
            skipped,
            unread: read_gaps(&before_pipeline),
            resolution: before_pipeline.input_resolution(),
        },
    ))
}

// ================================================================================ 13. project-checks

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProjectChecksOutput {
    pub findings: Vec<Finding>,
    pub summary: Vec<CheckSummary>,
    pub unread: Vec<ActionUnknown>,
    /// What the checks could not decide, with the reason.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub not_checked: Vec<(String, String)>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// files.
    pub resolution: InputResolution,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<kumosql_analysis::baseline::GateResult>,
}

/// What [`project_checks`] reads beside the project, and its gate.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectCheckOptions {
    /// The checks use the column attributes, assumed grains, docs, Malloy folders and saved
    /// profiles.
    pub inputs: crate::McpCallInputs,
    /// Fail when a finding is listed.
    pub fail_on_findings: bool,
}

const LOADER: (&str, &str, &str) = (
    "loader_diagnostics",
    "the loader could not read a file, a reference or a query in full",
    "Open the file it names. What the loader cannot read is left out of every report that needs it.",
);

/// The lint of declared time zones and scales over the project's models: check, meaning, fix.
const LINT: [(&str, &str, &str); 3] = [
    (
        "zones",
        "a model compares two columns whose declared time zones differ",
        "Convert one side to the other's zone, or correct the declaration.",
    ),
    (
        "scale",
        "a model scales a column that is declared on a 0-100 scale by 100 again",
        "Remove the factor, or correct the declaration.",
    ),
    (
        TIME_ZONE_DEFAULT,
        "a model takes a date in the default time zone, UTC (only listed when asked for)",
        "Pass the time zone.",
    ),
];
const TIME_ZONE_DEFAULT: &str = "time_zone_default";

/// The static rules of `kumosql check` over the query of every model, only when asked for.
const QUERY_RULES: (&str, &str, &str) = (
    "query_rules",
    "a model's query breaks a static rule of `kumosql check` (only listed when asked for)",
    "Give the model's file to `kumosql check - --project DIR`: it prints the fix of each finding.",
);

/// Every name that `project-checks --check` takes.
pub fn project_check_names() -> Vec<&'static str> {
    let lint = LINT.iter().map(|(name, _, _)| *name);
    let mut names: Vec<_> = kumosql_pipeline::project_checks::CHECKS
        .iter()
        .map(|(name, _, _)| *name)
        .chain(lint)
        .collect();
    names.extend([QUERY_RULES.0, LOADER.0]);
    names
}

/// What the static rules of `kumosql check` find in the query of each model, and what they could
/// not decide. The partition rules are left to the partition checks, which know more about a run.
fn rule_findings(project: &kumosql_mcp::Project) -> (Vec<Finding>, Vec<(String, String)>) {
    let pipeline = &project.pipeline;
    let (mut found, mut gaps) = (Vec::new(), Vec::new());
    for (key, model) in &pipeline.models {
        let Some(query) = pipeline.model_query(key) else {
            continue;
        };
        let short = kumosql_pipeline::project_checks::short(key);
        let sql = kumosql_sql::printer::query_to_sql(query);
        let Ok(draft) = kumosql_mcp::tools::check_query::Draft::parse(project, &sql) else {
            gaps.push((
                format!("static rules on {short}"),
                "the query could not be read on its own".into(),
            ));
            continue;
        };
        let report = draft.static_report(project);
        for finding in report.findings {
            if finding.check.starts_with("partition_") {
                continue;
            }
            found.push(Finding {
                check: QUERY_RULES.0.into(),
                line: format!("{short}: {} ({})", finding.what, finding.check),
                table: key.clone(),
                related: Vec::new(),
                join_key: None,
                file: model.path.clone(),
            });
        }
        gaps.extend(
            report
                .gaps
                .into_iter()
                .map(|(what, why)| (format!("{short}: {what}"), why)),
        );
    }
    (found, gaps)
}

/// Findings of [`LINT`] in the queries of the project's models. The default time zone is a habit
/// in many projects, so it is only looked for when `wanted` names it.
fn lint_findings(pipeline: &Pipeline, wanted: Option<&str>) -> Vec<Finding> {
    let declared = |attribute: &str| {
        pipeline
            .column_docs
            .values()
            .flat_map(|columns| columns.values())
            .any(|attributes| attributes.contains_key(attribute))
    };
    let runs = |check: &str| match check {
        TIME_ZONE_DEFAULT => wanted == Some(check),
        _ => {
            wanted.is_none_or(|w| w == check)
                && declared(if check == "zones" {
                    "timezone"
                } else {
                    "scale"
                })
        }
    };
    if !LINT.iter().any(|(check, _, _)| runs(check)) {
        return Vec::new();
    }
    let mut found = Vec::new();
    for (key, model) in &pipeline.models {
        let Some(query) = pipeline.model_query(key) else {
            continue;
        };
        let sql = kumosql_sql::printer::query_to_sql(query);
        for lint in kumosql_pipeline::lint_query(pipeline, &sql).findings {
            if runs(&lint.rule) {
                found.push(Finding {
                    line: format!(
                        "{}: {} ({})",
                        kumosql_pipeline::project_checks::short(key),
                        lint.message,
                        kumosql_core::clip_ellipsis(&lint.at, 80)
                    ),
                    check: lint.rule,
                    table: key.clone(),
                    related: Vec::new(),
                    join_key: None,
                    file: model.path.clone(),
                });
            }
        }
    }
    found
}

/// What the loader and the lineage could not read, as findings.
fn loader_findings(pipeline: &Pipeline, project_dir: &Path) -> Vec<Finding> {
    pipeline
        .all_diagnostics()
        .into_iter()
        // reading a table that the project does not build is not a fault
        .filter(|d| d.code != "external_tables")
        .map(|d| {
            let model = pipeline.models.get(&d.model);
            // what was not read as an action is named by its file
            let is_file = model.is_none()
                && d.model.contains(['/', '.'])
                && project_dir.join(&d.model).exists();
            let subject = match model {
                Some(_) => kumosql_pipeline::project_checks::short(&d.model),
                None => d.model.clone(),
            };
            Finding {
                check: LOADER.0.into(),
                line: format!("{subject}: {} ({})", d.message, d.code),
                related: Vec::new(),
                join_key: None,
                file: match model {
                    Some(model) => model.path.clone(),
                    None => is_file.then(|| d.model.clone()),
                },
                table: if is_file { String::new() } else { d.model },
            }
        })
        .collect()
}

/// The engine names its MCP tools in a fix; here the commands that do the same.
fn fix_with_commands(fix: &str) -> String {
    fix.replace(
        "find_existing term=NAME shows",
        "`kumosql definition-conflicts` shows",
    )
    .replace("check_query on", "`kumosql check` on")
}

/// The summary row of a check that is not one of the engine's.
fn own_summary(
    (check, what, fix): (&str, &str, &str),
    findings: &[Finding],
    examples: usize,
) -> Option<CheckSummary> {
    let about: Vec<&Finding> = findings.iter().filter(|f| f.check == check).collect();
    (!about.is_empty()).then(|| CheckSummary {
        check: check.into(),
        count: about.len(),
        what: what.into(),
        examples: about
            .iter()
            .take(examples)
            .map(|f| kumosql_core::clip_ellipsis(&f.line, 150))
            .collect(),
        fix: fix.into(),
    })
}

/// Static repository checks for a Dataform project.
pub fn project_checks(
    project_dir: &Path,
    check: Option<&str>,
    schema: Option<&Path>,
) -> Result<Envelope<ProjectChecksOutput>, CliError> {
    let loaded = load_schema(schema)?;
    let layout = crate::schema_layout(schema, None);
    let options = ProjectCheckOptions::default();
    project_checks_with_schema(project_dir, check, loaded.as_ref(), &layout, &options)
}

/// `options.inputs.compiled` is the compiled graph of the project.
pub(crate) fn project_checks_with_schema(
    project_dir: &Path,
    check: Option<&str>,
    schema: Option<&SchemaFile>,
    layout: &BTreeMap<String, Partitioning>,
    options: &ProjectCheckOptions,
) -> Result<Envelope<ProjectChecksOutput>, CliError> {
    let names = project_check_names();
    if check.is_some_and(|c| !names.contains(&c)) {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            format!("unknown check: use one of {}", names.join(", ")),
        ));
    }
    let project = crate::local::call_project(
        project_dir,
        schema,
        &crate::SemanticPaths::default(),
        &options.inputs,
    )?;
    let pipeline = &project.pipeline;
    let ratios = kumosql_mcp::context::ratio_context(&project);
    // the schema file's partitioning by table key: it knows tables no config describes
    let snapshot: BTreeMap<String, &Partitioning> = layout
        .iter()
        .filter_map(|(table, found)| Some((pipeline.resolve(table)?, found)))
        .collect();
    let facts = kumosql_pipeline::project_checks::ProjectFacts {
        schema,
        partitioning: (!snapshot.is_empty()).then(|| -> Box<dyn Fn(&str) -> _> {
            Box::new(|key: &str| {
                partition_pruning::combine(
                    snapshot.get(key).map(|found| (*found).clone()),
                    false,
                    kumosql_pipeline::project_checks::config_partitioning(pipeline, key),
                    None,
                )
            })
        }),
        ratio_context: Some(&ratios),
        ..Default::default()
    };
    let mut all = kumosql_pipeline::project_checks::findings_with(pipeline, &facts);
    let mut not_checked = Vec::new();
    if check.is_none_or(|c| c == "definition_conflicts") {
        let report = kumosql_mcp::context::definition_report(&project);
        all.extend(kumosql_pipeline::project_checks::conflict_findings(&report));
        not_checked.extend(report.unknown.iter().cloned());
        let uncompared = report.counts()["unchecked"].as_u64().unwrap_or(0);
        if uncompared > 0 {
            not_checked.push((
                format!("definition conflicts of {uncompared} column name(s) in several tables"),
                "the meaning of at least one of the columns is unknown".into(),
            ));
        }
    }
    all.extend(lint_findings(pipeline, check));
    if check == Some(QUERY_RULES.0) {
        let (found, gaps) = rule_findings(&project);
        all.extend(found);
        not_checked.extend(gaps);
    }
    all.extend(loader_findings(pipeline, project_dir));
    for finding in &mut all {
        if finding.file.is_none() {
            finding.file = pipeline
                .models
                .get(&finding.table)
                .and_then(|m| m.path.clone());
        }
    }
    if let Some(wanted) = check {
        all.retain(|f| f.check == wanted);
    }
    let mut summary = summarize_findings(&all, check);
    for row in &mut summary {
        row.fix = fix_with_commands(&row.fix);
    }
    let examples = if check.is_some() { 20 } else { 3 };
    summary.extend(
        LINT.into_iter()
            .chain([QUERY_RULES, LOADER])
            .filter_map(|row| own_summary(row, &all, examples)),
    );
    let gates = options
        .fail_on_findings
        .then(|| crate::gates::count_gate("findings", all.len(), "finding(s) in the project"))
        .into_iter()
        .collect();
    Ok(Envelope::new(
        Command::ProjectChecks,
        ProjectChecksOutput {
            findings: all,
            summary,
            unread: read_gaps(pipeline),
            not_checked,
            resolution: pipeline.input_resolution(),
            gates,
        },
    ))
}

// ================================================================================ 14. column-docs

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ColumnDocEntry {
    pub column: String,
    pub attributes: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TableColumnDocs {
    pub table: String,
    pub columns_total: usize,
    pub columns_documented: usize,
    pub coverage_ratio: Option<f64>,
    pub columns: Vec<ColumnDocEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ColumnDocsOutput {
    pub columns_total: usize,
    pub columns_documented: usize,
    pub coverage_ratio: Option<f64>,
    pub tables: Vec<TableColumnDocs>,
    /// With [`ColumnDocsInputs::docs`]: what the Markdown pages gave.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docs: Option<DocsReport>,
    /// Entries of [`ColumnDocsInputs::column_attributes`] that name no table or column of the
    /// project, with the reason.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unmatched_attributes: Vec<String>,
    pub unread: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// files.
    pub resolution: InputResolution,
}

/// Column facts written outside the project's own config.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ColumnDocsInputs {
    /// Folders of Markdown pages with column tables. A declared description is kept over theirs.
    pub docs: Vec<PathBuf>,
    /// A JSON or YAML file of column attributes, which replace the declared ones.
    pub column_attributes: Option<PathBuf>,
}

/// Merge a file of column attributes (`--column-attributes`) into the declared ones, and say which
/// entries name no table or column of the project.
pub(crate) fn apply_column_attributes(
    pipeline: &mut Pipeline,
    path: &Path,
) -> Result<Vec<String>, CliError> {
    let declared = kumosql_pipeline::column_docs::read_attributes_file(path).map_err(|_| {
        CliError::new(
            ErrorKind::BadInput,
            format!(
                "--column-attributes {} must be a JSON or YAML object of table.column names, each with text for some of: {}",
                display_name(path),
                kumosql_pipeline::column_docs::ATTRIBUTES.join(", ")
            ),
        )
    })?;
    Ok(kumosql_pipeline::apply_attributes(pipeline, &declared))
}

/// Extract column documentation and coverage metrics from a Dataform project.
pub fn column_docs(
    project_dir: &Path,
    table: Option<&str>,
    schema: Option<&Path>,
) -> Result<Envelope<ColumnDocsOutput>, CliError> {
    let inputs = ColumnDocsInputs::default();
    column_docs_with_schema(
        project_dir,
        None,
        table,
        &inputs,
        load_schema(schema)?.as_ref(),
    )
}

pub(crate) fn column_docs_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    table: Option<&str>,
    inputs: &ColumnDocsInputs,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<ColumnDocsOutput>, CliError> {
    let mut pipeline = load_project_with(project_dir, schema, compiled)?;
    let unmatched_attributes = match &inputs.column_attributes {
        Some(path) => apply_column_attributes(&mut pipeline, path)?,
        None => Vec::new(),
    };
    let mut pages = Vec::new();
    for folder in &inputs.docs {
        require_dir(folder, "--docs folder")?;
        pages.extend(kumosql_pipeline::column_docs::markdown_files(folder, ".md"));
    }
    let docs = (!inputs.docs.is_empty()).then(|| apply_markdown_docs(&mut pipeline, &pages));
    let selected_key = table
        .and_then(|t| pipeline.resolve(t))
        .map(|s| s.to_string());
    if table.is_some() && selected_key.is_none() {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "the requested table was not found in the project",
        ));
    }
    let mut keys: BTreeSet<String> = pipeline.models.keys().cloned().collect();
    keys.extend(pipeline.column_docs.keys().cloned());
    if let Some(ref wanted) = selected_key {
        keys.retain(|k| k == wanted);
    }
    let mut total_all = 0usize;
    let mut doc_all = 0usize;
    let mut tables = Vec::new();
    for key in keys {
        let mut cols: BTreeSet<String> = pipeline.output_columns(&key).into_iter().collect();
        let doc_map = pipeline.column_docs.get(&key);
        if let Some(docs) = doc_map {
            cols.extend(docs.keys().cloned());
        }
        let mut entries = Vec::new();
        let mut documented = 0usize;
        for col in cols {
            let attributes: BTreeMap<String, String> = doc_map
                .and_then(|d| {
                    d.iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(&col))
                        .map(|(_, attrs)| {
                            attrs
                                .iter()
                                .map(|(ak, av)| (ak.clone(), av.clone()))
                                .collect()
                        })
                })
                .unwrap_or_default();
            if !attributes.is_empty() {
                documented += 1;
            }
            entries.push(ColumnDocEntry {
                column: col,
                attributes,
            });
        }
        let table_total = entries.len();
        total_all += table_total;
        doc_all += documented;
        let ratio = (table_total > 0).then(|| documented as f64 / table_total as f64);
        tables.push(TableColumnDocs {
            table: key,
            columns_total: table_total,
            columns_documented: documented,
            coverage_ratio: ratio,
            columns: entries,
        });
    }
    let coverage_ratio = (total_all > 0).then(|| doc_all as f64 / total_all as f64);
    let mut unread = read_gaps(&pipeline);
    for (table, docs) in &pipeline.column_doc_unread {
        if selected_key.as_ref().is_some_and(|wanted| wanted != table) {
            continue;
        }
        unread.extend(docs.iter().map(|doc| {
            let what = if doc.column.is_empty() {
                "the columns block".to_string()
            } else {
                format!("column `{}` {}", doc.column, doc.attribute)
            };
            ActionUnknown {
                file: doc.file.clone(),
                code: "column_doc_unread".into(),
                reason: format!("{table}: {what} was not read: {}", doc.reason),
            }
        }));
    }
    Ok(Envelope::new(
        Command::ColumnDocs,
        ColumnDocsOutput {
            columns_total: total_all,
            columns_documented: doc_all,
            coverage_ratio,
            tables,
            docs,
            unmatched_attributes,
            unread,
            resolution: pipeline.input_resolution(),
        },
    ))
}

// ================================================================================ 15. coverage

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CoverageOutput {
    #[serde(flatten)]
    pub coverage: Coverage,
    /// Where each gap of `gaps_by_code` is.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gap_details: Vec<crate::lineage::GapDetail>,
    /// Impact reports to review, when a sample was asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub impact_sample: Option<Vec<SampledImpact>>,
    pub unread: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// files.
    pub resolution: InputResolution,
}

/// One impact report to review: whether a change to `asset` can reach each table of `impacted`,
/// and which tables are missing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SampledImpact {
    /// The key of the reviewer's counts in [`CoverageEvidence::verdicts`].
    pub sample_id: String,
    pub asset: String,
    /// The tables that read `asset` directly.
    pub impacted: Vec<String>,
}

/// How many impact reports to sample for a review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImpactSampleArgs {
    pub size: usize,
    /// The same seed picks the same reports.
    pub seed: String,
}

/// The most impact reports of one sample.
pub const MAX_IMPACT_SAMPLE: usize = 1000;

/// Pipeline coverage metrics and optional release-gate evaluation.
pub fn coverage(
    project_dir: &Path,
    thresholds: Option<&JsonInput>,
    schema: Option<&Path>,
) -> Result<Envelope<CoverageOutput>, CliError> {
    coverage_with_schema(
        project_dir,
        None,
        thresholds,
        &CoverageEvidence::default(),
        load_schema(schema)?.as_ref(),
    )
}

/// What is known of a project beside its SQL, for [`coverage`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CoverageEvidence {
    /// Job history exports: their reads are counted beside the edges read from the SQL.
    pub jobs: Vec<PathBuf>,
    /// A reviewer's counts per sampled impact report,
    /// `{id: {correct, false_positive, missed}}`, scored as precision, recall and accuracy.
    pub verdicts: Option<JsonInput>,
    /// List a sample of the impact reports, for the review that `verdicts` holds.
    pub sample: Option<ImpactSampleArgs>,
}

pub(crate) fn coverage_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    thresholds: Option<&JsonInput>,
    evidence: &CoverageEvidence,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<CoverageOutput>, CliError> {
    let parsed_thresholds = match thresholds {
        None => None,
        Some(input) => {
            let text = load_json_input(input, "thresholds JSON")?;
            let val: JsonValue = serde_json::from_str(&text).map_err(|_| {
                CliError::new(
                    ErrorKind::BadInput,
                    "expected thresholds JSON object with optional coverage ratio bounds",
                )
            })?;
            Some(Thresholds::from_json(&val).map_err(|_| {
                CliError::new(
                    ErrorKind::BadInput,
                    "invalid coverage thresholds (ratios must be between 0 and 1, unknown fields forbidden)",
                )
            })?)
        }
    };
    let invalid = || {
        CliError::new(
            ErrorKind::BadInput,
            "expected a verdicts JSON object: {id: {correct, false_positive, missed}} with counts of 0 or more",
        )
    };
    let verdicts = match &evidence.verdicts {
        None => BTreeMap::new(),
        Some(input) => {
            let text = load_json_input(input, "verdicts JSON")?;
            let value: JsonValue = serde_json::from_str(&text).map_err(|_| invalid())?;
            // the reader takes a missing count as 0, so a file of another kind would score nothing
            let counts = |v: &JsonValue| {
                v.as_object().is_some_and(|v| {
                    !v.is_empty()
                        && v.keys()
                            .all(|k| matches!(k.as_str(), "correct" | "false_positive" | "missed"))
                })
            };
            if !value.as_object().is_some_and(|v| v.values().all(counts)) {
                return Err(invalid());
            }
            kumosql_pipeline::coverage::verdicts_from_json(&value).map_err(|_| invalid())?
        }
    };
    if let Some(sample) = &evidence.sample {
        if sample.size == 0 || sample.size > MAX_IMPACT_SAMPLE {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                format!("--sample must be from 1 to {MAX_IMPACT_SAMPLE}"),
            ));
        }
    }
    let observed_reads = crate::job_history::job_reads(&evidence.jobs)?;
    let pipeline = load_project_with(project_dir, schema, compiled)?;
    let report = pipeline.report(&ReportOptions {
        observed_reads,
        verdicts,
        thresholds: parsed_thresholds,
    });
    let coverage: Coverage = serde_json::from_value(report["coverage"].clone())
        .map_err(|_| CliError::internal("could not build coverage report"))?;
    let gaps: Vec<kumosql_pipeline::Gap> =
        serde_json::from_value(report["completeness"]["gaps"].clone())
            .map_err(|_| CliError::internal("could not build coverage report"))?;
    let gap_details = gaps.iter().map(crate::lineage::GapDetail::from).collect();
    let impact_sample = evidence.sample.as_ref().map(|wanted| {
        kumosql_pipeline::coverage::sample_impact_reports(&report, wanted.size, &wanted.seed)
            .into_iter()
            .map(|row| SampledImpact {
                sample_id: row.sample_id,
                asset: row.asset,
                impacted: row.impacted,
            })
            .collect()
    });
    Ok(Envelope::new(
        Command::Coverage,
        CoverageOutput {
            coverage,
            gap_details,
            impact_sample,
            unread: read_gaps(&pipeline),
            resolution: pipeline.input_resolution(),
        },
    ))
}

// ================================================================================ 16. warehouse-lineage

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WarehouseLineageOutput {
    #[serde(flatten)]
    pub table: LineageTable,
    /// How many actions of the project were resolved from a compiled graph (`--compiled`) and how
    /// many from raw files; absent without a project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<InputResolution>,
    /// With `--jobs`: as for [`crate::CompiledLineageOutput::jobs_read`].
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub jobs_read: BTreeMap<String, usize>,
    /// The files written ([`WarehouseFiles`]); absent when none was asked for.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub written: Vec<WarehouseFileWritten>,
}

/// One file of [`WarehouseFiles`] that was written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WarehouseFileWritten {
    /// `columns` or `tables`.
    pub rows: &'static str,
    /// The file name, without its folder.
    pub file: String,
    pub count: usize,
}

/// Files to write the rows of a lineage table to, one row per line or element. The suffix picks
/// the format: `.csv`, `.jsonl` or `.ndjson` (JSON lines), or a JSON array for any other. An
/// existing file is replaced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WarehouseFiles {
    pub columns: Option<PathBuf>,
    pub tables: Option<PathBuf>,
}

impl WarehouseFiles {
    /// Refuse a target that cannot be written, or that is one of the `inputs`.
    fn check(&self, inputs: &[&Path]) -> Result<(), CliError> {
        let real = |path: &Path| std::fs::canonicalize(path).ok();
        let bad = |message: String| CliError::new(ErrorKind::BadArguments, message);
        for (path, flag) in [
            (&self.columns, "--columns-out"),
            (&self.tables, "--tables-out"),
        ] {
            let Some(path) = path else { continue };
            crate::proofs::check_write_target(path, flag)?;
            let target = real(path);
            if target.is_some() && inputs.iter().any(|input| real(input) == target) {
                return Err(bad(format!("the {flag} path is one of the inputs")));
            }
        }
        if let (Some(columns), Some(tables)) = (&self.columns, &self.tables) {
            if columns == tables || (real(columns).is_some() && real(columns) == real(tables)) {
                return Err(bad(
                    "--columns-out and --tables-out name the same file".to_string()
                ));
            }
        }
        Ok(())
    }

    fn write(&self, table: &LineageTable) -> Result<Vec<WarehouseFileWritten>, CliError> {
        let mut written = Vec::new();
        let failed = |flag: &str| {
            CliError::new(
                ErrorKind::NotReadable,
                format!("the {flag} file could not be written"),
            )
        };
        if let Some(path) = &self.columns {
            table
                .write_columns_file(path)
                .map_err(|_| failed("--columns-out"))?;
            written.push(WarehouseFileWritten {
                rows: "columns",
                file: display_name(path),
                count: table.columns.len(),
            });
        }
        if let Some(path) = &self.tables {
            table
                .write_tables_file(path)
                .map_err(|_| failed("--tables-out"))?;
            written.push(WarehouseFileWritten {
                rows: "tables",
                file: display_name(path),
                count: table.tables.len(),
            });
        }
        Ok(written)
    }
}

/// Build a warehouse column-lineage table from local BigQuery job-history exports (JSON/JSONL/CSV)
/// and optional Dataform project and schema snapshots.
#[allow(clippy::too_many_arguments)]
pub fn warehouse_lineage(
    jobs: &[PathBuf],
    project: Option<&Path>,
    columns: Option<&Path>,
    roots: &[String],
    targets: &[String],
    rows: WarehouseRowView,
    window_start: Option<&str>,
    window_end: Option<&str>,
    schema: Option<&Path>,
) -> Result<Envelope<WarehouseLineageOutput>, CliError> {
    warehouse_lineage_with_schema(
        jobs,
        project,
        None,
        columns,
        roots,
        targets,
        rows,
        window_start,
        window_end,
        load_schema(schema)?.as_ref(),
        &WarehouseOutputOptions::default(),
        &[],
    )
}

/// [`warehouse_lineage`] with the output options (chains, compact output, job ids in a detail).
/// The `format` of `output` is not used here: it only selects how
/// [`warehouse_lineage_records`] writes the same table.
#[allow(clippy::too_many_arguments)]
pub fn warehouse_lineage_with(
    jobs: &[PathBuf],
    project: Option<&Path>,
    columns: Option<&Path>,
    roots: &[String],
    targets: &[String],
    rows: WarehouseRowView,
    window_start: Option<&str>,
    window_end: Option<&str>,
    schema: Option<&Path>,
    output: &WarehouseOutputOptions,
) -> Result<Envelope<WarehouseLineageOutput>, CliError> {
    warehouse_lineage_with_schema(
        jobs,
        project,
        None,
        columns,
        roots,
        targets,
        rows,
        window_start,
        window_end,
        load_schema(schema)?.as_ref(),
        output,
        &[],
    )
}

/// The table [`warehouse_lineage_with`] builds, as JSON lines: a `header` record
/// (`kumosql/warehouse-lineage-records/v1`), `inputs`, `summary`, then one line per table, per
/// column row and per shared chain step (see [`LineageTable::write_records`]).
#[allow(clippy::too_many_arguments)]
pub fn warehouse_lineage_records(
    jobs: &[PathBuf],
    project: Option<&Path>,
    columns: Option<&Path>,
    roots: &[String],
    targets: &[String],
    rows: WarehouseRowView,
    window_start: Option<&str>,
    window_end: Option<&str>,
    schema: Option<&Path>,
    output: &WarehouseOutputOptions,
) -> Result<String, CliError> {
    let document = warehouse_lineage_with(
        jobs,
        project,
        columns,
        roots,
        targets,
        rows,
        window_start,
        window_end,
        schema,
        output,
    )?;
    records_text(&document.report.table)
}

fn records_text(table: &LineageTable) -> Result<String, CliError> {
    let mut text = Vec::new();
    table
        .write_records(
            &mut text,
            Some((WAREHOUSE_LINEAGE_RECORDS_SCHEMA_ID, crate::VERSION)),
        )
        .map_err(|_| CliError::internal("could not write the lineage records"))?;
    String::from_utf8(text).map_err(|_| CliError::internal("could not write the lineage records"))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn warehouse_lineage_with_schema(
    jobs: &[PathBuf],
    project: Option<&Path>,
    compiled: Option<&Path>,
    columns: Option<&Path>,
    roots: &[String],
    targets: &[String],
    rows: WarehouseRowView,
    window_start: Option<&str>,
    window_end: Option<&str>,
    schema: Option<&SchemaFile>,
    output: &WarehouseOutputOptions,
    procedures: &[PathBuf],
) -> Result<Envelope<WarehouseLineageOutput>, CliError> {
    if jobs.is_empty() && project.is_none() {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "give at least one --jobs export or --project folder",
        ));
    }
    let window_start = crate::parity_analysis::window_bound(window_start, "--window-start")?;
    let window_end = crate::parity_analysis::window_bound(window_end, "--window-end")?;
    if let (Some(start), Some(end)) = (&window_start, &window_end) {
        if start >= end {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "--window-start must be before --window-end",
            ));
        }
    }
    let mut inputs = LineageTableInputs::new()
        .with_procedures(crate::script_lineage::load_procedures(procedures)?)
        .with_views(crate::project_scan::load_views()?);
    let mut jobs_read = BTreeMap::new();
    let mut add_jobs = |set: &job_sql::JobSet| {
        for (what, count) in crate::lineage::jobs_read(std::slice::from_ref(set)) {
            *jobs_read.entry(what).or_default() += count;
        }
    };
    for path in jobs {
        // a job history is rarely YAML
        let manifest = ["yaml", "yml"].iter().any(|suffix| {
            path.extension()
                .is_some_and(|found| found.eq_ignore_ascii_case(suffix))
        });
        if path.is_dir() || manifest {
            if !manifest {
                require_dir(path, "jobs folder")?;
            } else {
                require_file(path, "job manifest")?;
            }
            let loaded = job_sql::load_job_sql(path).map_err(|err| {
                let why = err.without_values().map_or_else(
                    || format!("the jobs input {} could not be read", display_name(path)),
                    |why| format!("--jobs: {why}"),
                );
                CliError::new(ErrorKind::BadInput, why)
            })?;
            add_jobs(&loaded);
            inputs = inputs.with_job_history(loaded);
        } else {
            require_file(path, "job history file")?;
            let loaded = job_sql::read_job_history(path).map_err(|err| {
                let name = display_name(path);
                let detail = err.to_string();
                let prefix = format!("job history {name} ");
                let reason = detail
                    .strip_prefix(&prefix)
                    .unwrap_or(&detail)
                    .lines()
                    .next()
                    .unwrap_or("unreadable format")
                    .chars()
                    .take(160)
                    .collect::<String>();
                CliError::new(
                    ErrorKind::BadInput,
                    format!("the job history file {name} could not be read: {reason}"),
                )
            })?;
            // Permissive JSON wrappers (e.g. `{"jobs": [{"job_id": "j1", "tables": [...]}]}`)
            // parse with zero SQL scripts and zero destination-bearing unread rows.
            if loaded.scripts.is_empty()
                && loaded.unread.is_empty()
                && loaded.summary.get("no_query_text").is_some_and(|n| *n > 0)
            {
                let name = display_name(path);
                let count = loaded.summary["no_query_text"];
                return Err(CliError::new(
                    ErrorKind::BadInput,
                    format!(
                        "the job history file {name} contained {count} row(s) with no recognizable SQL query text field (`query`) or destination table"
                    ),
                ));
            }
            add_jobs(&loaded);
            inputs = inputs.with_job_history(loaded);
        }
    }
    let mut resolution = None;
    if let Some(project_dir) = project {
        let pipeline = load_project_with(project_dir, schema, compiled)?;
        resolution = Some(pipeline.input_resolution());
        inputs = inputs.with_project(pipeline);
    } else {
        let mut pipeline = Pipeline::default();
        crate::project_scan::add_functions(&mut pipeline)?;
        if !pipeline.function_definitions.is_empty() {
            inputs = inputs.with_project(pipeline);
        }
    }
    if let Some(columns_path) = columns {
        require_file(columns_path, "columns snapshot file")?;
        inputs = inputs.read_warehouse_schema(columns_path).map_err(|_| {
            CliError::new(
                ErrorKind::BadSchemaFile,
                format!(
                    "the columns snapshot {} could not be read as INFORMATION_SCHEMA.COLUMNS",
                    display_name(columns_path)
                ),
            )
        })?;
    } else if let Some(schema_file) = schema {
        let ws = WarehouseSchema::from_source_schema(schema_file.to_source_schema())
            .with_source("schema");
        inputs = inputs.with_warehouse_schema(ws);
    }
    let mut window = HistoryWindow::unbounded();
    if let Some(start) = &window_start {
        window = window.with_start(start);
    }
    if let Some(end) = &window_end {
        window = window.with_end(end);
    }
    let options = LineageTableOptions::new()
        .with_roots(RootSet::from_patterns(roots))
        .with_targets(if targets.is_empty() {
            TableFilter::all()
        } else {
            TableFilter::matching(targets)
        })
        .with_window(window)
        .with_rows(rows.to_pipeline())
        .with_chains(output.chains.to_pipeline())
        .with_compact(output.compact)
        .with_detail_job_ids(output.detail_job_ids.unwrap_or(DEFAULT_DETAIL_JOB_IDS));
    inputs = inputs.with_options(options);
    let mut table = build_lineage_table(&inputs);
    // a pattern may match nothing, but a name is meant to be there
    for target in targets.iter().filter(|target| !target.contains('*')) {
        let wanted = TableFilter::matching([target]);
        if !table.tables.iter().any(|row| wanted.matches(&row.table)) {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "a --target matches no table of the jobs or the project",
            ));
        }
    }
    // Keep reports portable across machines by replacing full paths with file names only.
    table.inputs.job_sources = table
        .inputs
        .job_sources
        .into_iter()
        .map(|s| display_name(Path::new(&s)))
        .collect();
    if let Some(source) = table.inputs.snapshot_source.take() {
        table.inputs.snapshot_source = Some(display_name(Path::new(&source)));
    }
    Ok(Envelope::new(
        Command::WarehouseLineage,
        WarehouseLineageOutput {
            table,
            resolution,
            jobs_read,
            written: Vec::new(),
        },
    ))
}

// ================================================================================ request dispatch

/// Offline request variants added in parity batch A.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParityCoreRequest {
    SqlComplexity {
        sql: String,
    },
    SqlValidate {
        sql: String,
        max_chars: Option<usize>,
    },
    SqlScript {
        sql: String,
        /// List the tables read and written by name.
        tables: bool,
    },
    TranslateDuckdb {
        sql: String,
        bindings: Option<JsonInput>,
    },
    Eval {
        sql: String,
        tables: Option<JsonInput>,
        time_zone: Option<String>,
        now_micros: Option<i64>,
        /// Rows and table functions that are read from files.
        files: EvalFiles,
    },
    FactsPropagate {
        project_dir: PathBuf,
        /// Compiled Dataform graph (`dataform compile --json`) of the project.
        compiled: Option<PathBuf>,
        contracts: Option<PathBuf>,
        policy: AdmitPolicy,
        now: Option<i64>,
        max_age_seconds: Option<i64>,
        evidence: ContractEvidence,
        /// List the facts that are lost without these contracts (a label or a fact id).
        without: Vec<String>,
        schema: Option<PathBuf>,
    },
    ContractsAdmit {
        contracts: PathBuf,
        policy: AdmitPolicy,
        now: Option<i64>,
        max_age_seconds: Option<i64>,
        evidence: ContractEvidence,
        /// `require_check_sql`: give the check SQL of each converted fact not authorized.
        data: Option<String>,
        /// Tables known to have rows.
        nonempty: Vec<String>,
        /// Fail the `conflicts` gate when facts contradict each other.
        fail_on_conflicts: bool,
        schema: Option<PathBuf>,
    },
    SimplifyFd {
        sql: String,
        fds: Option<JsonInput>,
        /// A contract manifest or a saved facts report.
        contracts: Option<PathBuf>,
        representative: RepresentativeKind,
        distinct: bool,
        partition_by: bool,
        schema: Option<PathBuf>,
    },
    Ties {
        sql: String,
        facts: Option<JsonInput>,
        /// A contract manifest or a saved facts report.
        contracts: Option<PathBuf>,
        schema: Option<PathBuf>,
    },
    PipelineGraph {
        project_dir: PathBuf,
        /// Compiled Dataform graph (`dataform compile --json`) of the project.
        compiled: Option<PathBuf>,
        /// Job history exports whose recorded reads are edges too.
        jobs: Vec<PathBuf>,
        /// Only the jobs with each `FIELD=VALUE` (`user_email=etl@x.com`).
        jobs_where: Vec<String>,
        schema: Option<PathBuf>,
    },
    Impact {
        project_dir: PathBuf,
        /// Compiled Dataform graph (`dataform compile --json`) of the project.
        compiled: Option<PathBuf>,
        table: String,
        column: Option<String>,
        kind: Option<ImpactKind>,
        schema: Option<PathBuf>,
        /// Usage exports of readers outside the project.
        usage: Vec<PathBuf>,
        /// Job history, report dependencies, the models to list, and the shape of the column report.
        view: crate::column_impact::ImpactView,
    },
    SchemaChange {
        project_dir: PathBuf,
        /// Compiled Dataform graph (`dataform compile --json`) of the project.
        compiled: Option<PathBuf>,
        before: PathBuf,
        after: PathBuf,
        /// Columns that were renamed, each `TABLE.OLD=NEW`.
        renames: Vec<String>,
    },
    ProjectChecks {
        project_dir: PathBuf,
        check: Option<String>,
        schema: Option<PathBuf>,
        /// Among them the compiled graph (`dataform compile --json`) of the project.
        options: Box<ProjectCheckOptions>,
    },
    ColumnDocs {
        project_dir: PathBuf,
        /// Compiled Dataform graph (`dataform compile --json`) of the project.
        compiled: Option<PathBuf>,
        table: Option<String>,
        inputs: ColumnDocsInputs,
        schema: Option<PathBuf>,
    },
    Coverage {
        project_dir: PathBuf,
        /// Compiled Dataform graph (`dataform compile --json`) of the project.
        compiled: Option<PathBuf>,
        thresholds: Option<JsonInput>,
        evidence: CoverageEvidence,
        schema: Option<PathBuf>,
    },
    WarehouseLineage {
        jobs: Vec<PathBuf>,
        project: Option<PathBuf>,
        /// Compiled Dataform graph (`dataform compile --json`) of the project.
        compiled: Option<PathBuf>,
        columns: Option<PathBuf>,
        roots: Vec<String>,
        targets: Vec<String>,
        rows: WarehouseRowView,
        window_start: Option<String>,
        window_end: Option<String>,
        schema: Option<PathBuf>,
        output: WarehouseOutputOptions,
        /// Stored procedures the jobs call and define nowhere (see
        /// [`crate::LineageView::procedures`]).
        procedures: Vec<PathBuf>,
        /// Files to write the rows to.
        files: WarehouseFiles,
    },
}

impl ParityCoreRequest {
    pub(crate) fn schema_path(&self) -> (Option<&Path>, bool) {
        match self {
            ParityCoreRequest::FactsPropagate { schema, .. }
            | ParityCoreRequest::ContractsAdmit { schema, .. }
            | ParityCoreRequest::SimplifyFd { schema, .. }
            | ParityCoreRequest::Ties { schema, .. }
            | ParityCoreRequest::PipelineGraph { schema, .. }
            | ParityCoreRequest::Impact { schema, .. }
            | ParityCoreRequest::ProjectChecks { schema, .. }
            | ParityCoreRequest::ColumnDocs { schema, .. }
            | ParityCoreRequest::Coverage { schema, .. }
            | ParityCoreRequest::WarehouseLineage { schema, .. } => (schema.as_deref(), true),
            ParityCoreRequest::SqlComplexity { .. }
            | ParityCoreRequest::SqlValidate { .. }
            | ParityCoreRequest::SqlScript { .. }
            | ParityCoreRequest::TranslateDuckdb { .. }
            | ParityCoreRequest::Eval { .. }
            | ParityCoreRequest::SchemaChange { .. } => (None, false),
        }
    }

    pub(crate) fn run(
        &self,
        schema: Option<&SchemaFile>,
        schema_text: Option<&str>,
        pretty: bool,
    ) -> crate::Output {
        use crate::Output;
        match self {
            ParityCoreRequest::SqlComplexity { sql } => {
                Output::document(sql_complexity(sql), pretty)
            }
            ParityCoreRequest::SqlValidate { sql, max_chars } => {
                Output::document(sql_validate(sql, *max_chars), pretty)
            }
            ParityCoreRequest::SqlScript { sql, tables } => {
                Output::document(sql_script(sql, *tables), pretty)
            }
            ParityCoreRequest::TranslateDuckdb { sql, bindings } => {
                Output::document(translate_duckdb(sql, bindings.as_ref()), pretty)
            }
            ParityCoreRequest::Eval {
                sql,
                tables,
                time_zone,
                now_micros,
                files,
            } => Output::document(
                eval_sql_with(
                    sql,
                    tables.as_ref(),
                    files,
                    time_zone.as_deref(),
                    *now_micros,
                ),
                pretty,
            ),
            ParityCoreRequest::FactsPropagate {
                project_dir,
                compiled,
                contracts,
                policy,
                now,
                max_age_seconds,
                evidence,
                without,
                ..
            } => Output::document(
                facts_propagate_with_schema(
                    project_dir,
                    compiled.as_deref(),
                    contracts.as_deref(),
                    *policy,
                    *now,
                    *max_age_seconds,
                    evidence,
                    without,
                    schema,
                ),
                pretty,
            ),
            ParityCoreRequest::ContractsAdmit {
                contracts,
                policy,
                now,
                max_age_seconds,
                data,
                nonempty,
                fail_on_conflicts,
                evidence,
                ..
            } => crate::gates::gated(
                contracts_admit_data(data.as_deref()).and_then(|check_sql| {
                    let set = crate::proofs::load_contracts(contracts)?;
                    let mut admitted = contracts_admit_loaded(
                        set,
                        *policy,
                        *now,
                        *max_age_seconds,
                        check_sql,
                        nonempty,
                        evidence,
                    )?;
                    if *fail_on_conflicts {
                        admitted.report.gates = vec![crate::gates::count_gate(
                            "conflicts",
                            admitted.report.conflicts.len(),
                            "contradiction(s) between contracts",
                        )];
                    }
                    Ok(admitted)
                }),
                |report| &report.gates,
                pretty,
            ),
            ParityCoreRequest::SimplifyFd {
                sql,
                fds,
                contracts,
                representative,
                distinct,
                partition_by,
                ..
            } => Output::document(
                simplify_fd_with_schema(
                    sql,
                    fds.as_ref(),
                    contracts.as_deref(),
                    *representative,
                    *distinct,
                    *partition_by,
                    schema,
                ),
                pretty,
            ),
            ParityCoreRequest::Ties {
                sql,
                facts,
                contracts,
                ..
            } => Output::document(
                ties_with_schema(sql, facts.as_ref(), contracts.as_deref(), schema),
                pretty,
            ),
            ParityCoreRequest::PipelineGraph {
                project_dir,
                compiled,
                jobs,
                jobs_where,
                ..
            } => Output::document(
                pipeline_graph_with_schema(
                    project_dir,
                    compiled.as_deref(),
                    jobs,
                    jobs_where,
                    schema,
                ),
                pretty,
            ),
            ParityCoreRequest::Impact {
                project_dir,
                compiled,
                table,
                column,
                kind,
                usage,
                view,
                ..
            } => {
                let result = impact_with_schema(
                    project_dir,
                    compiled.as_deref(),
                    table,
                    column.as_deref(),
                    *kind,
                    schema,
                    usage,
                    view,
                );
                match (result, view.format) {
                    (Ok(doc), crate::lineage::RecordFormat::Ndjson) => Output {
                        stdout: doc
                            .report
                            .column_impact
                            .as_ref()
                            .map(|found| crate::column_impact::records(found, &doc.report.impact))
                            .unwrap_or_default(),
                        stderr: None,
                        exit_code: crate::EXIT_OK,
                    },
                    (result, _) => Output::document(result, pretty),
                }
            }
            ParityCoreRequest::SchemaChange {
                project_dir,
                compiled,
                before,
                after,
                renames,
            } => Output::document(
                schema_change_with(project_dir, compiled.as_deref(), before, after, renames),
                pretty,
            ),
            ParityCoreRequest::ProjectChecks {
                project_dir,
                check,
                options,
                ..
            } => crate::gates::gated(
                project_checks_with_schema(
                    project_dir,
                    check.as_deref(),
                    schema,
                    &crate::schema_layout(self.schema_path().0, schema_text),
                    options,
                ),
                |r| &r.gates,
                pretty,
            ),
            ParityCoreRequest::ColumnDocs {
                project_dir,
                compiled,
                table,
                inputs,
                ..
            } => Output::document(
                column_docs_with_schema(
                    project_dir,
                    compiled.as_deref(),
                    table.as_deref(),
                    inputs,
                    schema,
                ),
                pretty,
            ),
            ParityCoreRequest::Coverage {
                project_dir,
                compiled,
                thresholds,
                evidence,
                ..
            } => Output::document(
                coverage_with_schema(
                    project_dir,
                    compiled.as_deref(),
                    thresholds.as_ref(),
                    evidence,
                    schema,
                ),
                pretty,
            ),
            ParityCoreRequest::WarehouseLineage {
                jobs,
                project,
                compiled,
                columns,
                roots,
                targets,
                rows,
                window_start,
                window_end,
                output,
                procedures,
                files,
                schema: schema_file,
            } => {
                let single = [project, compiled, columns, schema_file];
                let inputs: Vec<&Path> = jobs
                    .iter()
                    .chain(procedures)
                    .chain(single.into_iter().flatten())
                    .map(PathBuf::as_path)
                    .collect();
                if let Err(e) = files.check(&inputs) {
                    return Output::error(&e, pretty);
                }
                let document = warehouse_lineage_with_schema(
                    jobs,
                    project.as_deref(),
                    compiled.as_deref(),
                    columns.as_deref(),
                    roots,
                    targets,
                    *rows,
                    window_start.as_deref(),
                    window_end.as_deref(),
                    schema,
                    output,
                    procedures,
                )
                .and_then(|mut document| {
                    document.report.written = files.write(&document.report.table)?;
                    Ok(document)
                });
                match (output.format, document) {
                    (WarehouseFormat::Jsonl, Ok(document)) => {
                        match records_text(&document.report.table) {
                            Ok(stdout) => Output {
                                stdout,
                                stderr: None,
                                exit_code: crate::EXIT_OK,
                            },
                            Err(e) => Output::error(&e, pretty),
                        }
                    }
                    (_, document) => Output::document(document, pretty),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simplify_fd_matches_lowercase_facts_to_uppercase_sql_tables() {
        let fds = JsonInput::Text(
            r#"{"raw_sales.orders": {"unique_keys": [["id"]], "not_null": ["id"]}}"#.into(),
        );
        let schema = SchemaFile::parse_ddl("CREATE TABLE raw_sales.orders (id INT64, amt INT64);")
            .expect("schema");
        let env = simplify_fd_with_schema(
            "SELECT DISTINCT id, amt FROM RAW_SALES.ORDERS",
            Some(&fds),
            None,
            RepresentativeKind::Auto,
            true,
            true,
            Some(&schema),
        )
        .expect("simplify_fd");
        assert!(
            env.report.changed,
            "expected DISTINCT dropped using lowercase facts on uppercase SQL: {:?}",
            env.report
        );
        assert!(
            !env.report.sql.to_ascii_uppercase().contains("DISTINCT"),
            "got sql: {}",
            env.report.sql
        );
    }
}
