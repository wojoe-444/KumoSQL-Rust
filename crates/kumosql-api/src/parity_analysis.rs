//! Offline CLI and Python adapters for `kumosql-analysis` and `kumosql-refactor`.
//!
//! Every operation runs locally with no network access, no subprocess execution, and no file
//! writes. Mutating refactors (`consolidate`, `shared-models`, `minimize`, `reduce`) are strictly
//! dry-run and return proposals or diffs in JSON (`"applied": false`). Generated warehouse SQL
//! (`reconcile-sql`, `fingerprint-sql`, `key-check-sql`) is validated read-only and never run
//! (`"executed": false`).
//!
//! Errors name files by basename or fields by schema name and never echo literal SQL or input
//! values.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use kumosql_analysis::duplicates::{duplicate_selects, near_duplicate_selects};
use kumosql_analysis::fingerprint::{
    diff_rows_sql, plan_output_comparison, Location, Locator, PlanOptions, TableComparison,
};
use kumosql_analysis::incremental::{
    check_incremental, incremental_model_from_pipeline, infer_sources, is_event_time_type,
    same_table, scan_pipeline_with, stated_sources, summarise as summarise_incremental,
    IncrementalModel, SearchOptions, StatedFacts, CHANGE_KINDS, CONTRACTS,
};
use kumosql_analysis::join_sql;
use kumosql_analysis::joinorder::{
    greedy as joinorder_greedy, optimize as joinorder_optimize, parse_join_query, try_to_sql,
    Estimator, FactorEstimator, Plan as JoinPlan, Statistics,
};
use kumosql_analysis::key_check::{plan_key_check_inputs, KeyCheckOptions};
use kumosql_analysis::metrics::{
    baseline_keys, evaluate_gate, AcknowledgementRequest, DivergenceKey, GateReport,
    MetricConsistencyOptions, MetricConsistencyReport, PairProof, ProofStatus,
    FAIL_ON_NEW_DIVERGENCE,
};
use kumosql_analysis::metrics::{
    cluster_metrics, lower_malloy_model_measures, metric_candidate_inputs, MalloyMetric,
    MetricCandidateInput, MetricCandidateOptions, MetricCandidates, MetricId, MetricSelection,
    DEFAULT_PAIR_THRESHOLD, DEFAULT_SPLIT_THRESHOLD,
};
use kumosql_analysis::metrics::{
    diff_metrics_with, metric_definitions, model_metric_definitions,
    union_branch_metric_definitions, ColumnRef, MetricDefinition, MetricDefinitionOptions,
    MetricDiff, MetricDiffOptions,
};
use kumosql_analysis::model_reuse::{rewrite_over_model, ReuseOptions};
use kumosql_analysis::overlap::{find_overlaps, OverlapOptions, OverlapTarget};
use kumosql_analysis::reconcile::{
    plan_reconcile_inputs, Column as ReconcileColumn, InputSpec, ReconcileOptions, SchemaExecutor,
};
use kumosql_analysis::rollups::{find_rollups, GrainMapping, RollupOptions};
use kumosql_analysis::source_grain::{self, GrainClaim};
use kumosql_analysis::table_profile::{profile_pipeline, profile_sql, DeclaredGrains};
use kumosql_analysis::table_roles::{infer_roles, RoleOptions, TableRole};
use kumosql_analysis::view_candidates::{mine_report as mine_views, select as select_views};
use kumosql_assets::bi_metrics::{
    bi_metrics, read_bi_assets, BiAssetSummary, BiField, BiMetrics, UnparsedField,
};
use kumosql_pipeline::actions::{read_gaps, ActionUnknown};
use kumosql_pipeline::job_reads::{
    compare_job_reads, read_job_reads, CompareOptions, JobLineageComparison, JobReadMapping,
    DEFAULT_EXAMPLES, MAX_EXAMPLES,
};
use kumosql_pipeline::malloy_model::{read_malloy_dir_ignoring, MalloyUnknown};
use kumosql_pipeline::{
    docs_keys, malloy as malloy_keys, HistoryWindow, InputResolution, Pipeline, RootSet, SchemaFile,
};
use kumosql_prover::VerdictReason;
use kumosql_refactor::advisor::{
    advise, load_sizes, AdviseOptions as MaterializationOptions, TableSize,
};
use kumosql_refactor::change_report::{build_change_report, ReportOptions};
use kumosql_refactor::ci_check;
use kumosql_refactor::consolidate::{consolidate_tables, ConsolidateOptions};
use kumosql_refactor::costs::jobs_from_records;
use kumosql_refactor::duplicate_drift::{
    duplicate_drift as compare_duplicates, DriftOptions, DriftReport,
};
use kumosql_refactor::incremental_fit::{
    advise_pipeline as advise_incremental_fit, report_json as incremental_fit_report_json,
    AdviseOptions as IncrementalFitOptions, CostAssumptions,
};
use kumosql_refactor::pipeline_equivalence::prover_schema;
use kumosql_refactor::project_reduction::{reduce_project, resume as state_file, ReduceOptions};
use kumosql_refactor::proof_tiers::{ProvedBy, Tier, Unlocker};
use kumosql_refactor::shared_models::{
    candidate_tiers, extract_shared_model, near_duplicate_supersets, read_project_files,
    repeated_ctes, ExtractOptions, NearDuplicateSuperset, NearSupersetOptions, RepeatedCte,
};
use kumosql_refactor::static_advice::{advise_static, StaticOptions};
use kumosql_refactor::table_minimizer::{
    effective_max_sql_bytes, minimize_tables, MinimizeOptions, Rejections, MAX_SQL_BYTES_CEILING,
};
pub use kumosql_sql::{validate_generated_readonly_query, validate_readonly_query};
use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::input::read_text_file;
use crate::project_scan::load_project_and_views;
use crate::{
    display_name, load_project_with, load_schema, require_dir, require_file, CliError, Command,
    Envelope, ErrorKind,
};

/// Maximum UTF-8 bytes accepted for inline JSON/SQL/stats payloads on these commands.
pub const MAX_PARITY_INPUT_BYTES: usize = 16 * 1024 * 1024;

/// A finite `f64` wrapped as normalized IEEE-754 bits so [`crate::Request`] keeps `Eq`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FloatArg(u64);

impl FloatArg {
    pub fn from_f64(value: f64) -> Result<Self, CliError> {
        if !value.is_finite() {
            return Err(bad_args("numeric option must be finite"));
        }
        let normalized = if value == 0.0 { 0.0 } else { value };
        Ok(Self(normalized.to_bits()))
    }

    pub fn get(self) -> f64 {
        f64::from_bits(self.0)
    }
}

pub(crate) fn bad_args(message: impl Into<String>) -> CliError {
    CliError::new(ErrorKind::BadArguments, message)
}

pub(crate) fn bad_input(message: impl Into<String>) -> CliError {
    CliError::new(ErrorKind::BadInput, message)
}

fn check_bounded_text(text: &str, role: &str) -> Result<(), CliError> {
    if text.len() > MAX_PARITY_INPUT_BYTES {
        return Err(bad_input(format!(
            "{role} exceeds the {MAX_PARITY_INPUT_BYTES}-byte limit"
        )));
    }
    Ok(())
}

fn read_parity_file(path: &Path, role: &str) -> Result<String, CliError> {
    let limit = MAX_PARITY_INPUT_BYTES as u64;
    read_text_file(path, role, limit, ErrorKind::BadInput)
}

/// Read bounded UTF-8 JSON/SQL text from a reader (used by CLI stdin).
pub fn read_parity_text(reader: impl std::io::Read, role: &str) -> Result<String, CliError> {
    crate::input::read_bounded_utf8(
        reader,
        MAX_PARITY_INPUT_BYTES as u64,
        ErrorKind::BadInput,
        || format!("expected UTF-8 text for {role}"),
        || format!("{role} exceeds the {MAX_PARITY_INPUT_BYTES}-byte limit"),
    )
}

/// `--split left:COL` or `right:COL`: the side and the column.
pub(crate) fn parse_split(
    split: Option<&str>,
    joined: bool,
) -> Result<Option<join_sql::Split>, CliError> {
    let Some(text) = split else {
        return Ok(None);
    };
    if !joined {
        return Err(bad_args("--split requires --join"));
    }
    let wrong = || bad_args("--split expects left:COL or right:COL");
    let (side, column) = text.split_once(':').ok_or_else(wrong)?;
    let (side, column) = (side.trim().to_ascii_lowercase(), column.trim());
    if !matches!(side.as_str(), "left" | "right") || column.is_empty() {
        return Err(wrong());
    }
    Ok(Some((side, column.to_string())))
}

pub(crate) fn parse_timeout(
    seconds: Option<FloatArg>,
    flag: &str,
) -> Result<Option<Duration>, CliError> {
    let Some(secs) = seconds else {
        return Ok(None);
    };
    let val = secs.get();
    if !val.is_finite() || val <= 0.0 || val > 3600.0 {
        return Err(bad_args(format!(
            "{flag} must be a positive number up to 3600"
        )));
    }
    Ok(Some(Duration::from_secs_f64(val)))
}

/// Whether `name` is a table of the project, or one that a model or the query `sql` reads.
fn knows_table(pipeline: &Pipeline, sql: Option<&str>, name: &str) -> bool {
    if pipeline.resolve(name).is_some() {
        return true;
    }
    let parts = |text: &str| -> Vec<String> {
        let text = text.replace('`', "").to_lowercase();
        text.rsplit('.').map(str::to_string).collect()
    };
    let wanted = parts(name);
    // both names end in the same parts
    let same = |table: &String| parts(table).iter().zip(&wanted).all(|(a, b)| a == b);
    let reads = |p: &Pipeline| p.table_statuses(&RootSet::default()).keys().any(same);
    reads(pipeline) || sql.is_some_and(|sql| reads(&Pipeline::from_sql_with_schema(sql, None)))
}

/// Refuse a value of `flag` about a table that nothing here has: it would change nothing.
fn require_known_table(
    pipeline: &Pipeline,
    sql: Option<&str>,
    name: &str,
    flag: &str,
) -> Result<(), CliError> {
    if knows_table(pipeline, sql, name) {
        return Ok(());
    }
    Err(bad_args(format!(
        "{flag} names a table that the input neither has nor reads"
    )))
}

fn parse_assume_grain(
    specs: &[String],
    pipeline: &Pipeline,
    sql: Option<&str>,
) -> Result<Vec<GrainClaim>, CliError> {
    let mut claims = Vec::new();
    for spec in specs {
        let Some((table, cols_text)) = spec.split_once('=') else {
            return Err(bad_args("--assume-grain expects TABLE=col1,col2"));
        };
        let table = table.trim();
        let cols: Vec<String> = cols_text
            .split(',')
            .map(|c| c.trim().trim_matches('`').to_string())
            .filter(|c| !c.is_empty())
            .collect();
        if table.is_empty() || cols.is_empty() {
            return Err(bad_args("--assume-grain expects TABLE=col1,col2"));
        }
        require_known_table(pipeline, sql, table, "--assume-grain")?;
        claims.push(source_grain::assumed(pipeline, table, cols));
    }
    Ok(claims)
}

fn parse_role_overrides(specs: &[String]) -> Result<BTreeMap<String, String>, CliError> {
    let mut declared = BTreeMap::new();
    for spec in specs {
        let Some((table, role)) = spec.split_once('=') else {
            return Err(bad_args("--role expects TABLE=dimension|fact|bridge"));
        };
        let table = table.trim();
        let role = role.trim().to_ascii_lowercase();
        if table.is_empty() || !matches!(role.as_str(), "dimension" | "fact" | "bridge") {
            return Err(bad_args("--role expects TABLE=dimension|fact|bridge"));
        }
        declared.insert(table.to_string(), role);
    }
    Ok(declared)
}

/// The table sizes of a `--sizes` file, by lower-case table name.
fn read_sizes(sizes: Option<&Path>) -> Result<BTreeMap<String, TableSize>, CliError> {
    let Some(path) = sizes else {
        return Ok(BTreeMap::new());
    };
    require_file(path, "sizes file")?;
    load_sizes(path).map_err(|why| {
        bad_input(format!(
            "the sizes file {} could not be read as table sizes: {why}",
            display_name(path)
        ))
    })
}

/// What `--role` and `--sizes` say about the tables. A table without a row count adds none.
fn role_options(
    pipeline: &Pipeline,
    roles: &[String],
    sizes: Option<&Path>,
) -> Result<RoleOptions, CliError> {
    let declared = parse_role_overrides(roles)?;
    // a role is worked out for each table of the project and for no other
    if declared.keys().any(|name| pipeline.resolve(name).is_none()) {
        return Err(bad_args("--role names a table that is not in the project"));
    }
    Ok(RoleOptions {
        row_counts: read_sizes(sizes)?
            .into_iter()
            .filter(|(_, size)| size.rows > 0.0)
            .map(|(table, size)| (table, size.rows as i64))
            .collect(),
        declared,
    })
}

/// Which models `overlap` and `rollups` compare the target with, and what the caller knows about
/// the role of a table. The default compares with every model and infers every role.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CandidateScope {
    /// `--select`: model globs (`*`, `?`) over the key, `schema.name` and the name.
    pub select: Vec<String>,
    /// `--tag`: model tags.
    pub tags: Vec<String>,
    /// `--folder`: project-relative folders.
    pub folders: Vec<String>,
    /// `--role`: `TABLE=dimension|fact|bridge`.
    pub roles: Vec<String>,
    /// `--sizes`: a table sizes file, whose row counts are a signal of a table's role.
    pub sizes: Option<PathBuf>,
}

impl CandidateScope {
    /// The models to compare with (`None`: every model).
    fn models(&self, pipeline: &Pipeline) -> Option<BTreeSet<String>> {
        selected_models(pipeline, &self.select, &self.tags, &self.folders)
    }

    /// The role of every table (`None`: the engine infers the ones it needs).
    fn roles(&self, pipeline: &Pipeline) -> Result<Option<BTreeMap<String, TableRole>>, CliError> {
        if self.roles.is_empty() && self.sizes.is_none() {
            return Ok(None);
        }
        let options = role_options(pipeline, &self.roles, self.sizes.as_deref())?;
        Ok(Some(infer_roles(pipeline, &options)))
    }
}

/// The models that `--select`, `--tag` and `--folder` name (`None`: every model).
pub(crate) fn selected_models(
    pipeline: &Pipeline,
    select: &[String],
    tags: &[String],
    folders: &[String],
) -> Option<BTreeSet<String>> {
    let selection = MetricSelection {
        models: select.to_vec(),
        tags: tags.to_vec(),
        folders: folders.to_vec(),
    };
    (!selection.is_empty()).then(|| {
        let models = pipeline.models.iter();
        models
            .filter(|(key, model)| selection.selects(key, model))
            .map(|(key, _)| key.clone())
            .collect()
    })
}

/// The table of each `col:table.column` in one side of a `--mapping`.
fn mapped_tables(side: &str) -> impl Iterator<Item = &str> {
    side.split("col:").skip(1).filter_map(|rest| {
        let end = rest.find(|c: char| !(c.is_alphanumeric() || "_-.$`".contains(c)));
        let path = &rest[..end.unwrap_or(rest.len())];
        path.rsplit_once('.').map(|(table, _)| table)
    })
}

fn parse_grain_mappings(specs: &[String]) -> Result<Vec<GrainMapping>, CliError> {
    let mut out = Vec::new();
    for spec in specs {
        let expected = || bad_args("--mapping expects CHILD=PARENT[,fixed][,complete]");
        // the words after the parent, from the right: an expression may hold commas of its own
        let mut rest = spec.as_str();
        let (mut fixed, mut complete) = (false, false);
        while let Some((before, word)) = rest.rsplit_once(',') {
            match word.trim() {
                "fixed" => fixed = true,
                "complete" => complete = true,
                _ => break,
            }
            rest = before;
        }
        let (child, parent) = rest.split_once('=').ok_or_else(expected)?;
        let (child, parent) = (child.trim(), parent.trim());
        if child.is_empty() || parent.is_empty() {
            return Err(expected());
        }
        // a profile writes every column this way, so another spelling would match nothing
        if !(child.contains("col:") && parent.contains("col:")) {
            return Err(bad_args(
                "--mapping expects columns as col:project.dataset.table.column",
            ));
        }
        out.push(GrainMapping {
            changes_over_time: fixed.then_some(false),
            complete: complete.then_some(true),
            ..GrainMapping::new(child, parent)
        });
    }
    Ok(out)
}

fn collect_project_grains(
    project_dir: &Path,
    pipeline: &Pipeline,
    assumed: &[String],
    sql: Option<&str>,
) -> Result<(BTreeMap<String, GrainClaim>, DeclaredGrains), CliError> {
    let docs = docs_keys::read_folder(project_dir);
    let malloy = malloy_keys::read_folder(project_dir);
    let mut claims = source_grain::collect(pipeline, &|s| pipeline.resolve(s), &docs, &malloy);
    claims.extend(parse_assume_grain(assumed, pipeline, sql)?);
    let best = source_grain::best(&claims);
    let declared = source_grain::declared_grains(&claims);
    Ok((best, declared))
}

fn schema_column_names(schema: Option<&SchemaFile>) -> BTreeMap<String, Vec<String>> {
    let Some(schema) = schema else {
        return BTreeMap::new();
    };
    schema
        .tables
        .iter()
        .map(|(table, fields)| {
            (
                table.clone(),
                fields.iter().map(|f| f.name.clone()).collect(),
            )
        })
        .collect()
}

/// Declared scalar column types by table, for the prover (`INT64`, `STRING`, ...). Records and
/// repeated columns, and columns whose type the file leaves out, are left untyped.
fn schema_column_types(schema: Option<&SchemaFile>) -> BTreeMap<String, BTreeMap<String, String>> {
    let Some(schema) = schema else {
        return BTreeMap::new();
    };
    schema
        .tables
        .iter()
        .map(|(table, fields)| {
            let types = fields
                .iter()
                .filter(|f| f.fields.is_empty() && f.mode.as_deref() != Some("REPEATED"))
                .filter_map(|f| {
                    let written = f.field_type.as_deref()?.trim();
                    let base: String = written
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                        .collect();
                    (!base.is_empty() && !written.contains('<'))
                        .then(|| (f.name.to_lowercase(), base.to_ascii_uppercase()))
                })
                .collect();
            (table.clone(), types)
        })
        .collect()
}

/// Add what `minimize --facts` states about the tables it reads to their specs.
fn state_source_facts(
    sources: &mut Map<String, Value>,
    tables: &[(String, String)],
    facts: Option<&crate::JsonInput>,
) -> Result<(), CliError> {
    let clean = |name: &str| name.replace('`', "").to_lowercase();
    for (table, spec) in crate::parity_core::parse_table_facts(facts)? {
        // every field is listed: a new one does not compile until it is used or refused here
        let kumosql_prover::schema::TableFactsSpec {
            unique_keys,
            not_null,
            not_nan,
            functional_dependencies,
        } = spec;
        if !not_nan.is_empty() || !functional_dependencies.is_empty() {
            return Err(bad_input(
                "--facts of minimize takes unique_keys and not_null only",
            ));
        }
        if tables.iter().any(|(name, _)| clean(name) == clean(&table)) {
            return Err(bad_input(
                "--facts of minimize is about the tables the given ones read, not about one of them",
            ));
        }
        let name = sources
            .keys()
            .find(|name| clean(name) == clean(&table))
            .cloned()
            .unwrap_or(table);
        let source = sources.entry(name).or_insert_with(|| json!({}));
        let state = kumosql_refactor::table_minimizer::state_fact;
        for key in unique_keys.iter().filter(|key| !key.is_empty()) {
            let mut key: Vec<String> = key.iter().map(|c| c.to_lowercase()).collect();
            key.sort();
            state(source, &key, true);
        }
        for column in &not_null {
            state(source, &[column.to_lowercase()], false);
        }
    }
    Ok(())
}

pub(crate) fn schema_to_sources_map(schema: Option<&SchemaFile>) -> Map<String, Value> {
    let Some(schema) = schema else {
        return Map::new();
    };
    schema
        .tables
        .iter()
        .map(|(table, fields)| {
            let cols: Map<String, Value> = fields
                .iter()
                .map(|f| {
                    (
                        f.name.clone(),
                        Value::String(f.field_type.clone().unwrap_or_default()),
                    )
                })
                .collect();
            (table.clone(), Value::Object(cols))
        })
        .collect()
}

fn classify_input_spec(spec: &str) -> Result<InputSpec<'_>, CliError> {
    let text = spec.trim();
    if text.is_empty() {
        return Err(bad_args("expected a table name or SELECT/WITH query"));
    }
    let prefix = text
        .char_indices()
        .nth(kumosql_sql::validation::MAX_READONLY_QUERY_CHARS)
        .map_or(text, |(end, _)| &text[..end]);
    let tokens = kumosql_sql::scripts::lex(prefix);
    let leading_comment = tokens.first().is_some_and(|t| t.start > 0);
    let is_query = tokens
        .iter()
        .find(|t| t.text != "(")
        .is_some_and(|t| matches!(t.up().as_str(), "SELECT" | "WITH"));
    if leading_comment || is_query {
        validate_readonly_query(text).map_err(|_| {
            bad_input("query input must be a single read-only SELECT or WITH query")
        })?;
        Ok(InputSpec::Query(text))
    } else {
        Ok(InputSpec::Table(text))
    }
}

pub(crate) fn ensure_readonly_output(sql: &str, role: &str) -> Result<(), CliError> {
    let chars = sql.chars().count();
    let max = kumosql_sql::validation::MAX_GENERATED_READONLY_QUERY_CHARS;
    if chars > max {
        return Err(bad_input(format!(
            "generated {role} would be {chars} characters, over the {max}-character limit for a generated read-only query; narrow the compared columns"
        )));
    }
    kumosql_sql::validation::validate_generated_readonly_query(sql).map_err(|_| {
        bad_input(format!(
            "generated {role} did not pass read-only validation"
        ))
    })
}

fn sanitize_reconcile_error(err: &kumosql_analysis::reconcile::ReconcileError) -> String {
    known_reconcile_error(&err.to_string()).unwrap_or_else(|| {
        "could not build reconcile SQL for the given sides and schema".to_string()
    })
}

/// What a key check error says without the column names, SQL or values its message can hold.
fn key_check_reason(message: &str) -> String {
    if let Some(known) = known_reconcile_error(message) {
        return known;
    }
    let fixed = match message {
        m if m.starts_with("--top ") || m.starts_with("--key ") => return m.to_string(),
        m if m.starts_with("--on maps the key") => return m.to_string(),
        m if m.starts_with("the table has no column") => {
            "a --key column is not in the table; the schema lists its columns"
        }
        m if m.starts_with("the --join table has no column") => {
            "a key column is not in the --join table; map it with --on KEY=COLUMN"
        }
        m if m.contains("write key_column=other_column") => "--on takes KEY=COLUMN pairs",
        m if m.contains("is not one of the --key columns") => {
            "the left side of --on is not one of the --key columns"
        }
        m if m.starts_with("--on maps ") && m.ends_with(" twice") => {
            "--on maps the same key column twice"
        }
        _ => "could not build key-check SQL for the given inputs and schema",
    };
    fixed.to_string()
}

/// What a reconciliation error says without the column names, SQL or values its message can
/// hold; `None` for a message this does not know.
pub(crate) fn known_reconcile_error(msg: &str) -> Option<String> {
    if msg.contains("-character limit for a generated read-only query")
        || msg.starts_with("the sample limit must be")
        || msg.starts_with("--float-tolerance must be")
        || msg.starts_with("--float-relative must be")
        || msg.starts_with("give at least one key column")
        || msg.starts_with("table not found in schema")
        || msg.starts_with("could not derive output columns for query")
        || msg.starts_with("could not determine explicit output columns for query")
        || msg.starts_with("a column name with a backtick")
        || msg.starts_with("a column named kumo_in clashes")
        || msg.starts_with("the comparison query is not one read-only query")
        || msg.starts_with("the column lookup is not one read-only query")
    {
        return Some(msg.to_string());
    }
    if msg.starts_with("the left side has no key column") {
        return Some("the left side does not contain the requested key column".to_string());
    }
    if msg.starts_with("the right side has no key column") {
        return Some("the right side does not contain the requested key column".to_string());
    }
    if msg.starts_with("the key column ") && msg.contains("STRUCT, array, JSON or GEOGRAPHY") {
        return Some("a key column is a STRUCT, array, JSON or GEOGRAPHY value and cannot be joined or grouped on".to_string());
    }
    if msg.starts_with("--tolerance") {
        if msg.contains("is part of the key") {
            return Some("--tolerance cannot target a key column".to_string());
        }
        if msg.contains("neither side has this column") {
            return Some("--tolerance names a column that neither side has".to_string());
        }
        if msg.contains("STRUCT or array") {
            return Some("--tolerance cannot target a STRUCT or array column".to_string());
        }
        if msg.contains("is not a number on both sides") {
            return Some(
                "--tolerance names a column that is not numeric on both sides".to_string(),
            );
        }
        if msg.contains("gives ") && msg.contains(" twice") {
            return Some("--tolerance names the same column twice".to_string());
        }
        return Some("invalid --tolerance specification (use column=ABSOLUTE, column=ABSOLUTE:RELATIVE, or column=exact)".to_string());
    }
    if msg.starts_with("--ignore") && msg.contains("it is part of the key") {
        return Some("--ignore cannot exclude a key column".to_string());
    }
    if msg.starts_with("the key ") && msg.contains("must be column or left_column=right_column") {
        return Some(
            "invalid --key specification (use column or left_column=right_column)".to_string(),
        );
    }
    if msg.starts_with("--left:") || msg.starts_with("--right:") {
        let side = if msg.starts_with("--left:") {
            "--left"
        } else {
            "--right"
        };
        return Some(format!(
            "{side} query input must be a single read-only SELECT or WITH query"
        ));
    }
    None
}

/// Whether the text is a query, or a script with one.
fn holds_query(sql: &str) -> bool {
    let query =
        |s: &kumosql_sql::ast::Statement| matches!(s, kumosql_sql::ast::Statement::Query(_));
    kumosql_sql::parse_query(sql).is_ok()
        || kumosql_sql::parse_statements(sql).is_ok_and(|all| all.iter().any(query))
}

fn check_project_sql(sql: &str) -> Result<(), CliError> {
    if sql.trim().is_empty() {
        return Err(bad_input("SQL input must not be empty"));
    }
    check_bounded_text(sql, "SQL input")?;
    let trimmed = sql.trim();
    if kumosql_sql::parse_script(trimmed).is_err() {
        let unparsed = || {
            bad_input(match crate::sql::syntax_error(sql) {
                Some(place) => format!("SQL input could not be parsed: {place}"),
                None => "SQL input could not be parsed".to_string(),
            })
        };
        let masked = kumosql_sql::mask_sqlx(trimmed).map_err(|_| unparsed())?;
        if kumosql_sql::parse_script(&masked.masked).is_err() {
            return Err(unparsed());
        }
    }
    Ok(())
}

// ================================================================================ 1. table-profile

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TableProfileOutput {
    pub profiles: BTreeMap<String, Value>,
    pub roles: BTreeMap<String, Value>,
    pub source_grains: BTreeMap<String, GrainClaim>,
    pub unread: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// files; absent for a single `--sql` query, which has no project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<InputResolution>,
}

/// Profile every model of a Dataform project or a single SQL query, with roles and source grains.
pub fn table_profile(
    project_dir: Option<&Path>,
    sql: Option<&str>,
    assume_grain: &[String],
    role_declared: &[String],
    schema: Option<&Path>,
) -> Result<Envelope<TableProfileOutput>, CliError> {
    table_profile_with_schema(
        project_dir,
        None,
        sql,
        assume_grain,
        role_declared,
        None,
        load_schema(schema)?.as_ref(),
    )
}

pub(crate) fn table_profile_with_schema(
    project_dir: Option<&Path>,
    compiled: Option<&Path>,
    sql: Option<&str>,
    assume_grain: &[String],
    role_declared: &[String],
    sizes: Option<&Path>,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<TableProfileOutput>, CliError> {
    match (project_dir, sql) {
        (Some(dir), None) => {
            let pipeline = load_project_with(dir, schema, compiled)?;
            let role_opts = role_options(&pipeline, role_declared, sizes)?;
            let (source_grains, declared) =
                collect_project_grains(dir, &pipeline, assume_grain, None)?;
            let profiles = profile_pipeline(&pipeline, &declared)
                .into_iter()
                .map(|(k, p)| (k, p.to_json()))
                .collect();
            let roles = infer_roles(&pipeline, &role_opts)
                .into_iter()
                .map(|(k, r)| (k, r.to_json()))
                .collect();
            let profiles: BTreeMap<String, Value> = pipeline.restore_masked(profiles);
            let roles: BTreeMap<String, Value> = pipeline.restore_masked(roles);
            let source_grains = pipeline.restore_masked(source_grains);
            Ok(Envelope::new(
                Command::TableProfile,
                TableProfileOutput {
                    profiles,
                    roles,
                    source_grains,
                    unread: read_gaps(&pipeline),
                    resolution: Some(pipeline.input_resolution()),
                },
            ))
        }
        (None, Some(sql_text)) => {
            // a single query has no project, so no compiled graph
            check_project_sql(sql_text)?;
            if !role_declared.is_empty() || sizes.is_some() {
                return Err(bad_args(
                    "--role and --sizes are about the tables of a project: give PROJECT_DIR",
                ));
            }
            let pipeline = Pipeline::from_sql_with_schema(sql_text, schema);
            let role_opts = RoleOptions::default();
            let claims = parse_assume_grain(assume_grain, &pipeline, Some(sql_text))?;
            let source_grains = source_grain::best(&claims);
            let declared = source_grain::declared_grains(&claims);
            let profile = profile_sql(sql_text, schema, Some(&declared));
            let mut profiles = BTreeMap::new();
            profiles.insert(profile.table.clone(), profile.to_json());
            let roles = infer_roles(&pipeline, &role_opts)
                .into_iter()
                .map(|(k, r)| (k, r.to_json()))
                .collect();
            Ok(Envelope::new(
                Command::TableProfile,
                TableProfileOutput {
                    profiles,
                    roles,
                    source_grains,
                    unread: Vec::new(),
                    resolution: None,
                },
            ))
        }
        _ => Err(bad_args("give exactly one of project_dir and sql")),
    }
}

// ================================================================================ 2. duplicates

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DuplicatesOutput {
    pub exact: Vec<Value>,
    pub near: Vec<Value>,
    pub unread: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// files.
    pub resolution: InputResolution,
}

/// Find exact canonical duplicates and near-duplicate clusters across a Dataform project.
pub fn duplicates(
    project_dir: &Path,
    min_nodes: usize,
    threshold: f64,
    schema: Option<&Path>,
) -> Result<Envelope<DuplicatesOutput>, CliError> {
    duplicates_with_schema(
        project_dir,
        None,
        min_nodes,
        FloatArg::from_f64(threshold)?,
        load_schema(schema)?.as_ref(),
    )
}

pub(crate) fn duplicates_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    min_nodes: usize,
    threshold: FloatArg,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<DuplicatesOutput>, CliError> {
    let t = threshold.get();
    if min_nodes < 1 {
        return Err(bad_args("--min-nodes must be at least 1"));
    }
    if !(0.0..=1.0).contains(&t) {
        return Err(bad_args("--threshold must be between 0 and 1"));
    }
    let pipeline = load_project_with(project_dir, schema, compiled)?;
    let exact = duplicate_selects(&pipeline, min_nodes)
        .into_iter()
        .map(|g| pipeline.restore_masked_finding(g.to_json()))
        .collect();
    let near = near_duplicate_selects(&pipeline, min_nodes, t)
        .into_iter()
        .map(|c| pipeline.restore_masked_finding(c.to_json()))
        .collect();
    Ok(Envelope::new(
        Command::Duplicates,
        DuplicatesOutput {
            exact,
            near,
            unread: read_gaps(&pipeline),
            resolution: pipeline.input_resolution(),
        },
    ))
}

// ================================================================================ 3. overlap

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OverlapOutput {
    pub summary: String,
    pub target: Value,
    pub matches: Vec<Value>,
    pub compared: usize,
    pub skipped: BTreeMap<String, usize>,
    pub candidates_in_scope: usize,
    pub unread: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// SQLX, SQL or JavaScript files.
    pub resolution: InputResolution,
}

/// `--min-coverage` as a share between 0 and 1.
fn check_min_coverage(value: Option<FloatArg>) -> Result<Option<f64>, CliError> {
    match value.map(FloatArg::get) {
        Some(v) if !(0.0..=1.0).contains(&v) => {
            Err(bad_args("--min-coverage must be between 0 and 1"))
        }
        other => Ok(other),
    }
}

/// Check overlap between a model or SQL query and models in a Dataform project.
pub fn overlap(
    project_dir: &Path,
    model: Option<&str>,
    sql: Option<&str>,
    assume_grain: &[String],
    min_coverage: Option<f64>,
    schema: Option<&Path>,
) -> Result<Envelope<OverlapOutput>, CliError> {
    overlap_with_schema(
        project_dir,
        None,
        model,
        sql,
        assume_grain,
        min_coverage.map(FloatArg::from_f64).transpose()?,
        &CandidateScope::default(),
        load_schema(schema)?.as_ref(),
    )
}

/// What `overlap` and `rollups` compare: exactly one of `--model` and `--sql`.
fn scan_target<'a>(
    model: Option<&'a str>,
    sql: Option<&'a str>,
) -> Result<OverlapTarget<'a>, CliError> {
    match (model, sql) {
        (Some(m), None) if !m.trim().is_empty() => Ok(OverlapTarget::Model(m.trim())),
        (None, Some(s)) => {
            check_project_sql(s)?;
            Ok(OverlapTarget::Sql(s))
        }
        _ => Err(bad_args("give exactly one of --model and --sql")),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn overlap_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    model: Option<&str>,
    sql: Option<&str>,
    assume_grain: &[String],
    min_coverage: Option<FloatArg>,
    scope: &CandidateScope,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<OverlapOutput>, CliError> {
    let min_coverage = check_min_coverage(min_coverage)?;
    let pipeline = load_project_with(project_dir, schema, compiled)?;
    let (_, declared) = collect_project_grains(project_dir, &pipeline, assume_grain, sql)?;
    let target = scan_target(model, sql)?;
    let (models, roles) = (scope.models(&pipeline), scope.roles(&pipeline)?);
    let result = find_overlaps(
        &pipeline,
        target,
        &OverlapOptions {
            scope: models.as_ref(),
            roles: roles.as_ref(),
            declared_grain: Some(&declared),
            target_profile: None,
            min_coverage,
        },
    )
    .map_err(|_| bad_args("the target model is not in this project"))?;
    let mut json = pipeline.restore_masked(result.to_json());
    let summary = json["summary"].as_str().unwrap_or_default().to_string();
    let target = json["target"].take();
    let matches = json["matches"].as_array().cloned().unwrap_or_default();
    Ok(Envelope::new(
        Command::Overlap,
        OverlapOutput {
            summary,
            target,
            matches,
            compared: result.compared,
            skipped: result.skipped,
            candidates_in_scope: result.candidates_in_scope,
            unread: read_gaps(&pipeline),
            resolution: pipeline.input_resolution(),
        },
    ))
}

// ================================================================================ 4. rollups

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RollupsOutput {
    pub summary: String,
    pub target: Value,
    pub rollups: Vec<Value>,
    pub compared: usize,
    pub skipped: BTreeMap<String, usize>,
    pub candidates_in_scope: usize,
    pub unread: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// SQLX, SQL or JavaScript files.
    pub resolution: InputResolution,
}

/// Find finer-grain source tables and derivability for a target model or SQL query.
pub fn rollups(
    project_dir: &Path,
    model: Option<&str>,
    sql: Option<&str>,
    mappings: &[String],
    assume_grain: &[String],
    min_coverage: Option<f64>,
    schema: Option<&Path>,
) -> Result<Envelope<RollupsOutput>, CliError> {
    rollups_with_schema(
        project_dir,
        None,
        model,
        sql,
        mappings,
        assume_grain,
        min_coverage.map(FloatArg::from_f64).transpose()?,
        &CandidateScope::default(),
        load_schema(schema)?.as_ref(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn rollups_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    model: Option<&str>,
    sql: Option<&str>,
    mappings: &[String],
    assume_grain: &[String],
    min_coverage: Option<FloatArg>,
    scope: &CandidateScope,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<RollupsOutput>, CliError> {
    let min_coverage = check_min_coverage(min_coverage)?;
    let pipeline = load_project_with(project_dir, schema, compiled)?;
    let (_, declared) = collect_project_grains(project_dir, &pipeline, assume_grain, sql)?;
    let parsed_mappings = parse_grain_mappings(mappings)?;
    for mapping in &parsed_mappings {
        for side in [&mapping.child, &mapping.parent] {
            for table in mapped_tables(side) {
                require_known_table(&pipeline, sql, table, "--mapping")?;
            }
        }
    }
    let target = scan_target(model, sql)?;
    let (models, roles) = (scope.models(&pipeline), scope.roles(&pipeline)?);
    let result = find_rollups(
        &pipeline,
        target,
        &RollupOptions {
            scope: models.as_ref(),
            roles: roles.as_ref(),
            declared_grain: Some(&declared),
            mappings: parsed_mappings,
            min_coverage,
        },
    )
    .map_err(|_| bad_args("the target model is not in this project"))?;
    let mut json = pipeline.restore_masked(result.to_json());
    let summary = json["summary"].as_str().unwrap_or_default().to_string();
    let target = json["target"].take();
    let rollups = json["rollups"].as_array().cloned().unwrap_or_default();
    Ok(Envelope::new(
        Command::Rollups,
        RollupsOutput {
            summary,
            target,
            rollups,
            compared: result.compared,
            skipped: result.skipped,
            candidates_in_scope: result.candidates_in_scope,
            unread: read_gaps(&pipeline),
            resolution: pipeline.input_resolution(),
        },
    ))
}

// ================================================================================ 5. model-reuse

/// Attempt an unconditionally proven rewrite of a query over an existing model.
pub fn model_reuse(
    query: &str,
    model: &str,
    model_name: &str,
    identity: bool,
    unique_keys: &BTreeMap<String, Vec<Vec<String>>>,
    not_null: &BTreeMap<String, Vec<String>>,
    schema: Option<&Path>,
) -> Result<Envelope<kumosql_analysis::model_reuse::ModelReuse>, CliError> {
    model_reuse_admitting(
        query,
        model,
        model_name,
        identity,
        unique_keys,
        not_null,
        schema,
        &crate::RefactorAdmission::default(),
    )
}

/// [`model_reuse`] under an admission policy (see [`crate::RefactorAdmission`]). Model reuse
/// reads no project: the assertions assumed to pass are the enabled assertion contracts of
/// `admission.contracts`, and a key or NOT NULL column given only as a flag is a declaration.
#[allow(clippy::too_many_arguments)]
pub fn model_reuse_admitting(
    query: &str,
    model: &str,
    model_name: &str,
    identity: bool,
    unique_keys: &BTreeMap<String, Vec<Vec<String>>>,
    not_null: &BTreeMap<String, Vec<String>>,
    schema: Option<&Path>,
    admission: &crate::RefactorAdmission,
) -> Result<Envelope<kumosql_analysis::model_reuse::ModelReuse>, CliError> {
    model_reuse_with_schema(
        query,
        model,
        model_name,
        identity,
        unique_keys,
        not_null,
        load_schema(schema)?.as_ref(),
        admission,
    )
}

/// Narrow the declared facts of a model reuse to those an enabled assertion contract states
/// (see [`kumosql_refactor::assumed_facts`]), adding the contract facts the flags leave out.
fn reuse_facts(
    unique_keys: &mut BTreeMap<String, Vec<Vec<String>>>,
    not_null: &mut BTreeMap<String, Vec<String>>,
    admission: &crate::refactor_admission::ResolvedAdmission,
) -> kumosql_refactor::assumed_facts::AssumedSchema {
    use kumosql_contracts::{ProverFact, Support};
    use kumosql_facts::admission::SelectionPolicy;
    use kumosql_refactor::assumed_facts::{fact_check_sql, same_table, AssumedSchema, FactOutcome};

    let lower = |v: &[String]| v.iter().map(|c| c.to_lowercase()).collect::<Vec<_>>();
    let sorted = |v: &[String]| {
        let mut v = lower(v);
        v.sort();
        v
    };
    // what the enabled assertion contracts state, by (table, key?, columns)
    let mut asserted: Vec<(String, bool, Vec<String>, Vec<String>)> = Vec::new();
    if admission.assume {
        if let Some(set) = &admission.contracts {
            let policy = SelectionPolicy::active_assertions();
            let bridge = crate::unused_contracts::admit(set, policy);
            for c in bridge.converted() {
                if c.support != Support::Contract {
                    continue;
                }
                match &c.target {
                    ProverFact::UniqueKey { table, columns } => {
                        asserted.push((table.clone(), true, columns.clone(), c.labels.clone()))
                    }
                    ProverFact::NotNull { table, column } => asserted.push((
                        table.clone(),
                        false,
                        vec![column.clone()],
                        c.labels.clone(),
                    )),
                    _ => {}
                }
            }
        }
    }
    for (table, key, columns, _) in &asserted {
        if *key {
            let keys = unique_keys.entry(table.clone()).or_default();
            if !keys.iter().any(|k| sorted(k) == sorted(columns)) {
                keys.push(columns.clone());
            }
        } else {
            let cols = not_null.entry(table.clone()).or_default();
            if !cols.iter().any(|c| c.eq_ignore_ascii_case(&columns[0])) {
                cols.push(columns[0].clone());
            }
        }
    }
    let stated = |table: &str, key: bool, columns: &[String]| -> Vec<String> {
        asserted
            .iter()
            .filter(|(t, k, c, _)| {
                *k == key && same_table(t, table) && sorted(c) == sorted(columns)
            })
            .flat_map(|(_, _, _, labels)| labels.iter().cloned())
            .collect()
    };
    let mut facts = Vec::new();
    for (table, keys) in unique_keys.iter_mut() {
        keys.retain(|key| {
            let failed = admission
                .withheld
                .iter()
                .any(|w| w.matches(table, true, key));
            facts.push(FactOutcome {
                fact: format!("{table}: key ({})", key.join(", ")),
                assertions: stated(table, true, key),
                premise: format!(
                    "({}) is unique in {table} (declared key)",
                    lower(key).join(", ")
                ),
                withheld: failed.then_some("failed_observation"),
                check_sql: None,
                check: Some((table.clone(), true, key.clone())),
            });
            !failed
        });
    }
    for (table, cols) in not_null.iter_mut() {
        cols.retain(|column| {
            let one = std::slice::from_ref(column);
            let failed = admission
                .withheld
                .iter()
                .any(|w| w.matches(table, false, one));
            facts.push(FactOutcome {
                fact: format!("{table}: not null {column}"),
                assertions: stated(table, false, one),
                premise: format!("{table}.{} is NOT NULL (declared)", column.to_lowercase()),
                withheld: failed.then_some("failed_observation"),
                check_sql: None,
                check: Some((table.clone(), false, one.to_vec())),
            });
            !failed
        });
    }
    let mut policy = admission.policy;
    let backed = |f: &FactOutcome| f.withheld.is_none() && !f.assertions.is_empty();
    if admission.assume && !policy.authorized_facts && facts.iter().any(backed) {
        // the authorization covers every fact: keep only what an assertion states
        for f in facts
            .iter_mut()
            .filter(|f| f.withheld.is_none() && f.assertions.is_empty())
        {
            f.withheld = Some("declaration_only");
        }
        let keep =
            |table: &str, key: bool, columns: &[String]| !stated(table, key, columns).is_empty();
        for (table, keys) in unique_keys.iter_mut() {
            keys.retain(|k| keep(table, true, k));
        }
        for (table, cols) in not_null.iter_mut() {
            cols.retain(|c| keep(table, false, std::slice::from_ref(c)));
        }
        policy.authorized_facts = true;
    }
    if admission.check_sql && !policy.authorized_facts {
        for f in facts.iter_mut().filter(|f| f.withheld.is_none()) {
            f.check_sql = f
                .check
                .as_ref()
                .and_then(|(table, key, columns)| fact_check_sql(table, *key, columns));
        }
    }
    unique_keys.retain(|_, keys| !keys.is_empty());
    not_null.retain(|_, cols| !cols.is_empty());
    AssumedSchema {
        admission: policy,
        facts,
        requested: admission.assume,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn model_reuse_with_schema(
    query: &str,
    model: &str,
    model_name: &str,
    identity: bool,
    unique_keys: &BTreeMap<String, Vec<Vec<String>>>,
    not_null: &BTreeMap<String, Vec<String>>,
    schema: Option<&SchemaFile>,
    admission: &crate::RefactorAdmission,
) -> Result<Envelope<kumosql_analysis::model_reuse::ModelReuse>, CliError> {
    check_bounded_text(query, "query SQL")?;
    check_bounded_text(model, "model SQL")?;
    if query.trim().is_empty() || model.trim().is_empty() {
        return Err(bad_args("give non-empty query and model SQL"));
    }
    if model_name.trim().is_empty() {
        return Err(bad_args("--model-name must not be empty"));
    }
    if kumosql_sql::parse_query(query.trim()).is_err()
        || kumosql_sql::parse_query(model.trim()).is_err()
    {
        return Err(bad_input("query and model SQL must be valid queries"));
    }
    let admission = admission.resolve()?;
    let (mut unique_keys, mut not_null) = (unique_keys.clone(), not_null.clone());
    let assumed = reuse_facts(&mut unique_keys, &mut not_null, &admission);
    let options = ReuseOptions {
        schema: schema_column_names(schema),
        not_null,
        unique_keys,
        types: schema_column_types(schema),
        model_name: model_name.trim().to_string(),
        identity,
        admission: assumed.admission,
    };
    let mut result = rewrite_over_model(query, model, &options);
    let mut fact_admission = assumed.to_json();
    if result.sql.is_some() {
        let used = result.assumptions.clone();
        fact_admission["fact_dependencies"] = json!(assumed.dependencies(&used));
        result.assumptions.extend(assumed.assumption_lines(&used));
    }
    result.fact_admission = Some(fact_admission);
    Ok(Envelope::new(Command::ModelReuse, result))
}

// ================================================================================ 6. view-candidates

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ViewCandidateEntry {
    pub shape: kumosql_analysis::view_candidates::Shape,
    pub columns: Vec<BTreeSet<String>>,
    pub queries: BTreeSet<String>,
    pub size: usize,
    /// Features of a query that keep a rewrite over this view from being proven (empty for most).
    pub rewrite_limits: BTreeMap<String, BTreeSet<String>>,
    pub sql: String,
}

impl From<kumosql_analysis::view_candidates::Candidate> for ViewCandidateEntry {
    fn from(c: kumosql_analysis::view_candidates::Candidate) -> Self {
        let size = c.size();
        let sql = c.sql();
        ViewCandidateEntry {
            shape: c.shape,
            columns: c.columns,
            queries: c.queries,
            rewrite_limits: c.rewrite_limits,
            size,
            sql,
        }
    }
}

/// A query the miner could not read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ViewSkip {
    pub query: String,
    pub code: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ViewCandidatesOutput {
    pub candidates: Vec<ViewCandidateEntry>,
    pub selected: Vec<ViewCandidateEntry>,
    pub unread: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// files; absent for a `--workload`, which has no project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<InputResolution>,
    /// Queries looked at.
    pub queries: usize,
    /// Queries that could not be read, with a typed code and no SQL, sorted by query.
    pub skip_reasons: Vec<ViewSkip>,
    /// The skipped queries counted by code.
    pub skipped_by_code: BTreeMap<String, usize>,
}

fn parse_workload_json(text: &str) -> Result<BTreeMap<String, String>, CliError> {
    check_bounded_text(text, "workload")?;
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text);
    let value: Value = serde_json::from_str(trimmed).map_err(|e| {
        bad_input(format!(
            "workload must be a JSON object or array (line {}, column {})",
            e.line(),
            e.column()
        ))
    })?;
    let mut queries = BTreeMap::new();
    match value {
        Value::Object(map) => {
            for (name, val) in map {
                let sql = val
                    .as_str()
                    .ok_or_else(|| bad_input("workload object values must be SQL strings"))?;
                queries.insert(name, sql.to_string());
            }
        }
        Value::Array(items) => {
            for (idx, item) in items.into_iter().enumerate() {
                match item {
                    Value::String(sql) => {
                        queries.insert(format!("q{:04}", idx + 1), sql);
                    }
                    Value::Object(mut obj) => {
                        let sql = obj
                            .remove("sql")
                            .and_then(|v| match v {
                                Value::String(s) => Some(s),
                                _ => None,
                            })
                            .ok_or_else(|| {
                                bad_input(format!(
                                    "workload[{idx}] object must contain a string 'sql' field"
                                ))
                            })?;
                        let name = obj
                            .remove("name")
                            .and_then(|v| match v {
                                Value::String(s) if !s.trim().is_empty() => Some(s),
                                _ => None,
                            })
                            .unwrap_or_else(|| format!("q{:04}", idx + 1));
                        queries.insert(name, sql);
                    }
                    _ => {
                        return Err(bad_input(format!(
                            "workload[{idx}] must be a SQL string or {{name, sql}} object"
                        )));
                    }
                }
            }
        }
        _ => {
            return Err(bad_input(
                "workload must be a JSON object mapping name to SQL, or an array of SQL strings",
            ));
        }
    }
    Ok(queries)
}

/// Mine shared join shapes across a Dataform project or a JSON SQL workload.
pub fn view_candidates(
    project_dir: Option<&Path>,
    workload: Option<&Path>,
    workload_json: Option<&str>,
    min_support: usize,
    max_tables: usize,
    budget: Option<usize>,
    schema: Option<&Path>,
) -> Result<Envelope<ViewCandidatesOutput>, CliError> {
    view_candidates_with_schema(
        project_dir,
        None,
        workload,
        workload_json,
        min_support,
        max_tables,
        budget,
        load_schema(schema)?.as_ref(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn view_candidates_with_schema(
    project_dir: Option<&Path>,
    compiled: Option<&Path>,
    workload: Option<&Path>,
    workload_json: Option<&str>,
    min_support: usize,
    max_tables: usize,
    budget: Option<usize>,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<ViewCandidatesOutput>, CliError> {
    if min_support < 1 {
        return Err(bad_args("--min-support must be at least 1"));
    }
    if !(2..=kumosql_analysis::view_candidates::MAX_TABLES).contains(&max_tables) {
        return Err(bad_args(format!(
            "--max-tables must be between 2 and {}",
            kumosql_analysis::view_candidates::MAX_TABLES
        )));
    }
    let col_schema = schema_column_names(schema);
    let (queries, unread, resolution) = match (project_dir, workload, workload_json) {
        (Some(dir), None, None) => {
            let pipeline = load_project_with(dir, schema, compiled)?;
            let mut map = BTreeMap::new();
            for (key, model) in &pipeline.models {
                if !model.sql.trim().is_empty() {
                    map.insert(key.clone(), model.sql.clone());
                }
            }
            (map, read_gaps(&pipeline), Some(pipeline.input_resolution()))
        }
        // a workload has no project, so no compiled graph
        (None, Some(path), None) => {
            let text = read_parity_file(path, "workload file")?;
            (parse_workload_json(&text)?, Vec::new(), None)
        }
        (None, None, Some(text)) => (parse_workload_json(text)?, Vec::new(), None),
        _ => return Err(bad_args("give exactly one of project_dir and --workload")),
    };
    let mined = mine_views(&queries, &col_schema, min_support, max_tables);
    let skipped_by_code = mined.skipped_by_code();
    let skip_reasons: Vec<ViewSkip> = mined
        .skips
        .iter()
        .map(|s| ViewSkip {
            query: s.query.clone(),
            code: s.code.clone(),
        })
        .collect();
    let query_count = mined.queries;
    let found = mined.candidates;
    let chosen = budget.map(|b| select_views(&found, b)).unwrap_or_default();
    Ok(Envelope::new(
        Command::ViewCandidates,
        ViewCandidatesOutput {
            candidates: found.into_iter().map(ViewCandidateEntry::from).collect(),
            selected: chosen.into_iter().map(ViewCandidateEntry::from).collect(),
            unread,
            resolution,
            queries: query_count,
            skip_reasons,
            skipped_by_code,
        },
    ))
}

// ================================================================================ 7. reconcile-sql

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReconcileSqlOutput {
    pub executed: bool,
    pub left: kumosql_analysis::reconcile::Input,
    pub right: kumosql_analysis::reconcile::Input,
    pub dialect: String,
    pub keys: Vec<(String, String)>,
    pub compared: Vec<(ReconcileColumn, ReconcileColumn)>,
    pub left_only: Vec<String>,
    pub right_only: Vec<String>,
    pub ignored: Vec<String>,
    pub skipped: Vec<BTreeMap<String, String>>,
    pub notes: Vec<String>,
    pub include_samples: bool,
    pub sample_limit: usize,
    pub standalone: bool,
    pub sql: String,
    pub differs: Vec<String>,
    pub comparisons: Vec<Value>,
    pub float_tolerance: (f64, f64),
    /// What a `--known-differences` file did to the query: the entries written into it, the ones
    /// that can match nothing here, and where each expected-size check is in the SQL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub known_differences: Option<kumosql_analysis::known_differences::KnownDifferenceReport>,
    /// The names of `--rules` in order: the query counts the rows rule 1 explains as `r1`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<String>,
    /// Left column to the rule that the crosswalk (`--map`) says explains it.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub explanations: BTreeMap<String, String>,
}

#[allow(clippy::too_many_arguments)]
pub fn reconcile_sql(
    left: &str,
    right: &str,
    keys: &[String],
    ignore: &[String],
    include_samples: bool,
    sample_limit: usize,
    standalone: bool,
    float_tolerance: f64,
    float_relative: f64,
    tolerance: Option<&str>,
    as_of: Option<&str>,
    known: Option<kumosql_analysis::known_differences::KnownSet>,
    schema: Option<&Path>,
) -> Result<Envelope<ReconcileSqlOutput>, CliError> {
    reconcile_sql_with_schema(
        left,
        right,
        keys,
        ignore,
        include_samples,
        sample_limit,
        standalone,
        FloatArg::from_f64(float_tolerance)?,
        FloatArg::from_f64(float_relative)?,
        tolerance,
        as_of,
        known,
        &ReconcileMapping::default(),
        load_schema(schema)?.as_ref(),
    )
}

/// Which left column is which right column, and the rules that explain a difference.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileMapping {
    /// `--map`: a crosswalk file, or `saved` for the entries of `kumosql equivalence`.
    pub map: Option<String>,
    /// `--data-dir`: the folder `--map saved` reads (default: the KumoSQL data folder).
    pub data_dir: Option<PathBuf>,
    /// `--rules`: a file of known-difference rules; the first one that holds explains a row.
    pub rules: Option<PathBuf>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn reconcile_sql_with_schema(
    left: &str,
    right: &str,
    keys: &[String],
    ignore: &[String],
    include_samples: bool,
    sample_limit: usize,
    standalone: bool,
    float_tolerance: FloatArg,
    float_relative: FloatArg,
    tolerance: Option<&str>,
    as_of: Option<&str>,
    known: Option<kumosql_analysis::known_differences::KnownSet>,
    explained: &ReconcileMapping,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<ReconcileSqlOutput>, CliError> {
    let left_spec = classify_input_spec(left)?;
    let right_spec = classify_input_spec(right)?;
    if let (InputSpec::Table(l), InputSpec::Table(r)) = (left_spec, right_spec) {
        let l_raw = l.trim().trim_matches('`');
        let r_raw = r.trim().trim_matches('`');
        let l_key = schema.and_then(|s| s.resolve(l_raw)).unwrap_or(l_raw);
        let r_key = schema.and_then(|s| s.resolve(r_raw)).unwrap_or(r_raw);
        if l_key.eq_ignore_ascii_case(r_key) {
            return Err(bad_args("--left and --right must name different tables"));
        }
    }
    let schema = schema.ok_or_else(|| {
        bad_args("--schema is required for offline reconcile-sql column resolution")
    })?;
    if keys.is_empty() {
        return Err(bad_args("give at least one --key column"));
    }
    let key_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    let ReconcileMapping {
        map,
        data_dir,
        rules,
    } = explained;
    let options = ReconcileOptions {
        ignore: ignore.to_vec(),
        crosswalk: crate::local_data::crosswalk(map.as_deref(), data_dir.as_deref())?,
        rules: match rules {
            Some(path) => crate::local_data::load_rules(path)?,
            None => Vec::new(),
        },
        include_samples,
        sample_limit,
        standalone,
        float_tolerance: float_tolerance.get(),
        float_relative: float_relative.get(),
        tolerance: tolerance.map(str::to_string),
        snapshot: as_of
            .map(kumosql_prover::SnapshotPin::parse)
            .transpose()
            .map_err(|e| bad_args(e.to_string()))?,
        known,
    };
    let mut executor = SchemaExecutor::new(schema);
    let plan = plan_reconcile_inputs(left_spec, right_spec, &key_refs, &mut executor, &options)
        .map_err(|e| bad_input(sanitize_reconcile_error(&e)))?;
    ensure_readonly_output(&plan.sql, "reconcile query")?;
    Ok(Envelope::new(
        Command::ReconcileSql,
        ReconcileSqlOutput {
            executed: false,
            left: plan.left,
            right: plan.right,
            dialect: plan.dialect,
            keys: plan.keys,
            compared: plan.compared,
            left_only: plan.left_only,
            right_only: plan.right_only,
            ignored: plan.ignored,
            skipped: plan.skipped,
            notes: plan.notes,
            include_samples: plan.include_samples,
            sample_limit: plan.sample_limit,
            standalone: plan.standalone,
            sql: plan.sql,
            differs: plan.differs,
            comparisons: plan.comparisons,
            float_tolerance: plan.float_tolerance,
            known_differences: plan.known_report,
            rules: plan.rules.into_iter().map(|rule| rule.name).collect(),
            explanations: plan.explanations,
        },
    ))
}

// ================================================================================ 8. fingerprint-sql

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FingerprintTableSql {
    pub model: String,
    pub before_table: String,
    pub after_table: String,
    pub columns: Option<Vec<String>>,
    pub only_before: Vec<String>,
    pub only_after: Vec<String>,
    pub ignored: Vec<String>,
    pub before_sql: String,
    pub after_sql: String,
    pub compare_sql: String,
    pub diff_sql: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FingerprintDiagnostic {
    pub model: String,
    pub code: String,
    pub message: String,
}

/// One query for all the tables of a comparison, in place of one for each table.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FingerprintAllSql {
    pub before_sql: String,
    pub after_sql: String,
    pub compare_sql: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FingerprintSqlOutput {
    pub executed: bool,
    pub tables: Vec<FingerprintTableSql>,
    /// The same checksums for every table in one query, when asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub one_query: Option<FingerprintAllSql>,
    pub diagnostics: Vec<FingerprintDiagnostic>,
    pub unmatched: Vec<String>,
    /// How many actions of the project were resolved from a compiled graph (`--compiled`) and how
    /// many from raw files; absent without a project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<InputResolution>,
}

/// Which tables and columns [`fingerprint_sql_scoped`] compares.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct FingerprintScope {
    /// With a project: only these models (empty: every model).
    pub models: Vec<String>,
    /// Columns left out of every checksum, such as load times.
    pub ignore_columns: Vec<String>,
    /// With a project: `MODEL=PREDICATE` limits both reads of that model, in place of the predicate
    /// for every model.
    pub model_where: Vec<String>,
    /// With a project: where each side's tables are, relative to the target of each model.
    pub before_location: Location,
    pub after_location: Location,
    /// With a project: the edited project, a folder or a git revision, when the change adds,
    /// removes or moves models or columns.
    pub after_project: Option<PathBuf>,
    /// With a project: also write one query that covers every table.
    pub one_query: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn fingerprint_sql(
    project_dir: Option<&Path>,
    before: Option<&str>,
    after: Option<&str>,
    before_dataset: Option<&str>,
    after_dataset: Option<&str>,
    columns: &[String],
    label: Option<&str>,
    where_clause: Option<&str>,
    normalize: &BTreeMap<String, String>,
    keys: &[String],
    limit: Option<usize>,
    schema: Option<&Path>,
) -> Result<Envelope<FingerprintSqlOutput>, CliError> {
    fingerprint_sql_with_schema(
        project_dir,
        None,
        before,
        after,
        before_dataset,
        after_dataset,
        columns,
        label,
        where_clause,
        normalize,
        keys,
        limit,
        &FingerprintScope::default(),
        load_schema(schema)?.as_ref(),
    )
}

/// [`fingerprint_sql`] of some models of a project, or without some columns.
#[allow(clippy::too_many_arguments)]
pub fn fingerprint_sql_scoped(
    project_dir: Option<&Path>,
    before: Option<&str>,
    after: Option<&str>,
    before_dataset: Option<&str>,
    after_dataset: Option<&str>,
    columns: &[String],
    label: Option<&str>,
    where_clause: Option<&str>,
    normalize: &BTreeMap<String, String>,
    keys: &[String],
    limit: Option<usize>,
    scope: &FingerprintScope,
    schema: Option<&Path>,
) -> Result<Envelope<FingerprintSqlOutput>, CliError> {
    fingerprint_sql_with_schema(
        project_dir,
        None,
        before,
        after,
        before_dataset,
        after_dataset,
        columns,
        label,
        where_clause,
        normalize,
        keys,
        limit,
        scope,
        load_schema(schema)?.as_ref(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn fingerprint_sql_with_schema(
    project_dir: Option<&Path>,
    compiled: Option<&Path>,
    before: Option<&str>,
    after: Option<&str>,
    before_dataset: Option<&str>,
    after_dataset: Option<&str>,
    columns: &[String],
    label: Option<&str>,
    where_clause: Option<&str>,
    normalize: &BTreeMap<String, String>,
    keys: &[String],
    limit: Option<usize>,
    scope: &FingerprintScope,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<FingerprintSqlOutput>, CliError> {
    if let Some(dir) = project_dir {
        if before.is_some() || after.is_some() {
            return Err(bad_args("give either --project or --before/--after"));
        }
        if !columns.is_empty() || label.is_some() {
            return Err(bad_args(
                "--column and --label need --before and --after (with --project, use --model and --ignore-column)",
            ));
        }
        if limit == Some(0) {
            return Err(bad_args("--limit must be at least 1"));
        }
        // `--before-dataset` is the dataset of the location
        let place = |location: &Location, dataset: Option<&str>| {
            let given = |part: &Option<String>| {
                part.as_deref()
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(str::to_string)
            };
            Location {
                project: given(&location.project),
                dataset: given(&dataset.map(str::to_string)).or_else(|| given(&location.dataset)),
                ..location.clone()
            }
        };
        let before_place = place(&scope.before_location, before_dataset);
        let after_place = place(&scope.after_location, after_dataset);
        if before_place == after_place && scope.after_project.is_none() {
            return Err(bad_args(
                "--project needs to know where the tables of the two sides are: give one side its own dataset (--after-dataset), dataset suffix, table prefix or suffix, or project",
            ));
        }
        let (pipeline, after_pipeline) = match &scope.after_project {
            None => (load_project_with(dir, schema, compiled)?, None),
            Some(edited) => {
                let anchors = crate::git_input::Anchors::new(None, &[dir, edited]);
                let before = crate::git_input::load_side(dir, &anchors, schema, compiled)?;
                let after = crate::git_input::load_side(edited, &anchors, schema, None)?;
                (before.pipeline, Some(after.pipeline))
            }
        };
        let pipelines = || std::iter::once(&pipeline).chain(after_pipeline.as_ref());
        let model_key = |name: &str, flag: &str| {
            pipelines()
                .find_map(|p| p.resolve(name).filter(|key| p.models.contains_key(key)))
                .ok_or_else(|| {
                    CliError::new(
                        ErrorKind::NotFound,
                        format!("{flag} names no model of the project"),
                    )
                })
        };
        let models = scope
            .models
            .iter()
            .map(|name| model_key(name, "--model"))
            .collect::<Result<BTreeSet<String>, CliError>>()?;
        let mut predicates: BTreeMap<String, String> = BTreeMap::new();
        if let Some(predicate) = where_clause {
            for key in pipelines().flat_map(|p| p.models.keys()) {
                predicates.insert(key.clone(), predicate.to_string());
            }
        }
        for spec in &scope.model_where {
            let (name, predicate) = spec
                .split_once('=')
                .map(|(name, predicate)| (name.trim(), predicate.trim()))
                .filter(|(name, predicate)| !name.is_empty() && !predicate.is_empty())
                .ok_or_else(|| bad_args("--model-where expects MODEL=PREDICATE"))?;
            predicates.insert(model_key(name, "--model-where")?, predicate.to_string());
        }
        let options = PlanOptions {
            before_location: Some(Locator::At(before_place)),
            after_location: Some(Locator::At(after_place)),
            models: (!models.is_empty()).then_some(models),
            normalize: normalize.clone(),
            ignore_columns: scope.ignore_columns.clone(),
            r#where: predicates,
        };
        let plan = plan_output_comparison(&pipeline, after_pipeline.as_ref(), options).map_err(
            |_| {
                bad_input(
                    "a model has the same table on both sides: give one side another dataset, dataset suffix, table prefix or suffix, or project",
                )
            },
        )?;
        let one_query = if scope.one_query {
            let whole = |sql: Result<String, String>| {
                let sql = sql.map_err(|_| bad_input("the project has no table to compare"))?;
                ensure_readonly_output(&sql, "query for every table")?;
                Ok::<_, CliError>(sql)
            };
            Some(FingerprintAllSql {
                before_sql: whole(plan.fingerprint_sql("before"))?,
                after_sql: whole(plan.fingerprint_sql("after"))?,
                compare_sql: whole(plan.compare_sql())?,
            })
        } else {
            None
        };
        let mut tables = Vec::new();
        let mut diagnostics = Vec::new();
        for t in plan.tables {
            let cols = t.columns.as_deref();
            let predicate = plan.r#where.get(&t.model).map(String::as_str);
            let before_sql = t.fingerprint_sql(false, predicate, &plan.normalize);
            let after_sql = t.fingerprint_sql(true, predicate, &plan.normalize);
            let compare_sql = t.compare_sql(predicate, &plan.normalize);
            let has_keys = || {
                keys.iter()
                    .all(|key| cols.is_some_and(|c| c.iter().any(|c| c.eq_ignore_ascii_case(key))))
            };
            let diff_sql = if keys.is_empty() && limit.is_none() {
                None
            } else if !has_keys() {
                diagnostics.push(FingerprintDiagnostic {
                    model: t.model.clone(),
                    code: "key_not_in_columns".to_string(),
                    message: "a --key column is not among the compared columns, so there is no query for the rows that differ".to_string(),
                });
                None
            } else {
                let sql = diff_rows_sql(
                    &t.before_table,
                    &t.after_table,
                    cols,
                    keys,
                    predicate,
                    &plan.normalize,
                    limit.unwrap_or(20),
                );
                Some(sql.map_err(|_| bad_args("could not build diff SQL (check --limit)"))?)
            };
            let invalid_code = [&before_sql, &after_sql, &compare_sql]
                .into_iter()
                .chain(diff_sql.as_ref())
                .find_map(|sql| {
                    kumosql_sql::validation::validate_generated_readonly_query(sql)
                        .err()
                        .map(|_| {
                            if sql.chars().count()
                                > kumosql_sql::validation::MAX_GENERATED_READONLY_QUERY_CHARS
                            {
                                "query_too_long"
                            } else {
                                "generated_sql_invalid"
                            }
                        })
                });
            if let Some(code) = invalid_code {
                diagnostics.push(FingerprintDiagnostic {
                    model: t.model,
                    code: code.to_string(),
                    message: if code == "query_too_long" {
                        "a generated query is over the length limit; leave columns out with --ignore-column".to_string()
                    } else {
                        "a generated query is not one read-only query, so none is given".to_string()
                    },
                });
                continue;
            }
            tables.push(FingerprintTableSql {
                model: t.model,
                before_table: t.before_table,
                after_table: t.after_table,
                columns: t.columns,
                only_before: t.only_before,
                only_after: t.only_after,
                ignored: t.ignored,
                before_sql,
                after_sql,
                compare_sql,
                diff_sql,
            });
        }
        diagnostics.extend(plan.diagnostics.into_iter().map(|d| FingerprintDiagnostic {
            model: d.model,
            code: d.code,
            message: d.message,
        }));
        let unmatched = plan.unmatched.into_iter().map(|u| u.model).collect();
        return Ok(Envelope::new(
            Command::FingerprintSql,
            FingerprintSqlOutput {
                executed: false,
                tables,
                one_query,
                diagnostics,
                unmatched,
                resolution: Some(pipeline.input_resolution()),
            },
        ));
    }

    if !scope.models.is_empty() || !scope.model_where.is_empty() {
        return Err(bad_args("--model and --model-where need --project"));
    }
    if before_dataset.is_some() || after_dataset.is_some() {
        return Err(bad_args(
            "--before-dataset and --after-dataset need --project",
        ));
    }
    if scope.one_query
        || scope.after_project.is_some()
        || scope.before_location != Location::default()
        || scope.after_location != Location::default()
    {
        return Err(bad_args(
            "the options that place the two sides, --after-project and --one-query need --project",
        ));
    }
    let before_table = before
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| bad_args("give --before and --after, or --project"))?;
    let after_table = after
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| bad_args("give --before and --after, or --project"))?;
    if before_table == after_table {
        return Err(bad_args("--before and --after must name different tables"));
    }
    let model = label.unwrap_or(after_table).to_string();
    let mut diagnostics = Vec::new();
    let mut diagnose = |code: &str, message: &str| {
        diagnostics.push(FingerprintDiagnostic {
            model: model.clone(),
            code: code.to_string(),
            message: message.to_string(),
        });
    };
    let mut only_before: Vec<String> = Vec::new();
    let mut only_after: Vec<String> = Vec::new();
    let mut resolved_cols: Option<Vec<String>> = if columns.is_empty() {
        let listed = |table: &str| {
            let fields = schema.and_then(|schema| schema.fields(table))?;
            Some(fields.iter().map(|f| f.name.clone()).collect::<Vec<_>>())
        };
        match (listed(before_table), listed(after_table)) {
            (Some(before), Some(after)) => {
                let has = |names: &[String], name: &String| {
                    names.iter().any(|n| n.eq_ignore_ascii_case(name))
                };
                only_after = after.iter().filter(|c| !has(&before, c)).cloned().collect();
                let (shared, only) = before.into_iter().partition(|c| has(&after, c));
                only_before = only;
                Some(shared).filter(|shared: &Vec<String>| !shared.is_empty())
            }
            (Some(one), None) | (None, Some(one)) => {
                diagnose(
                    "unknown_columns",
                    "the schema lists one of the two tables, so the columns of the other are taken to be the same",
                );
                Some(one)
            }
            (None, None) => {
                diagnose(
                    "unknown_columns",
                    "the columns are unknown; comparing whole rows only, which is sensitive to column order: give --schema or --column",
                );
                None
            }
        }
    } else {
        Some(columns.to_vec())
    };
    let ignores = |column: &String| {
        scope
            .ignore_columns
            .iter()
            .any(|name| name.eq_ignore_ascii_case(column))
    };
    let mut ignored = Vec::new();
    for only in [&mut only_before, &mut only_after] {
        ignored.extend(only.iter().filter(|c| ignores(c)).cloned());
        only.retain(|c| !ignores(c));
    }
    if !only_before.is_empty() || !only_after.is_empty() {
        diagnose(
            "columns_differ",
            "the two tables do not have the same columns (only_before, only_after), so the comparison does not match; leave a column out with --ignore-column",
        );
    }
    if !scope.ignore_columns.is_empty() {
        let columns = resolved_cols.as_mut().ok_or_else(|| {
            bad_args("--ignore-column needs the columns of the tables: give --schema or --column")
        })?;
        columns.retain(|column| {
            let skip = ignores(column);
            if skip {
                ignored.push(column.clone());
            }
            !skip
        });
        if columns.is_empty() {
            return Err(bad_args("--ignore-column leaves no column to compare"));
        }
    }
    let pair = TableComparison {
        model,
        before_table: before_table.to_string(),
        after_table: after_table.to_string(),
        columns: resolved_cols,
        only_before,
        only_after,
        ignored,
    };
    let cols = pair.columns.as_deref();
    let before_sql = pair.fingerprint_sql(false, where_clause, normalize);
    let after_sql = pair.fingerprint_sql(true, where_clause, normalize);
    let compare_sql = pair.compare_sql(where_clause, normalize);
    ensure_readonly_output(&before_sql, "fingerprint query")?;
    ensure_readonly_output(&after_sql, "fingerprint query")?;
    ensure_readonly_output(&compare_sql, "fingerprint compare query")?;
    let diff_sql = if !keys.is_empty() || limit.is_some() {
        let lim = limit.unwrap_or(20);
        let sql = diff_rows_sql(
            before_table,
            after_table,
            cols,
            keys,
            where_clause,
            normalize,
            lim,
        )
        .map_err(|_| bad_args("could not build diff SQL (check --limit and --columns)"))?;
        ensure_readonly_output(&sql, "diff query")?;
        Some(sql)
    } else {
        None
    };
    Ok(Envelope::new(
        Command::FingerprintSql,
        FingerprintSqlOutput {
            executed: false,
            one_query: None,
            tables: vec![FingerprintTableSql {
                model: pair.model,
                before_table: pair.before_table,
                after_table: pair.after_table,
                columns: pair.columns,
                only_before: pair.only_before,
                only_after: pair.only_after,
                ignored: pair.ignored,
                before_sql,
                after_sql,
                compare_sql,
                diff_sql,
            }],
            diagnostics,
            unmatched: Vec::new(),
            resolution: None,
        },
    ))
}

// ================================================================================ 9. key-check-sql

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KeyCheckSqlOutput {
    pub executed: bool,
    pub table: kumosql_analysis::reconcile::Input,
    pub dialect: String,
    pub keys: Vec<String>,
    pub other: Option<kumosql_analysis::reconcile::Input>,
    pub on: Vec<(String, String)>,
    pub include_samples: bool,
    pub top: usize,
    pub notes: Vec<String>,
    pub sql: String,
    pub join_sql: Option<String>,
}

#[allow(clippy::too_many_arguments)]
pub fn key_check_sql(
    table: &str,
    keys: &[String],
    join: Option<&str>,
    on: &[String],
    split: Option<&str>,
    include_samples: bool,
    top: usize,
    schema: Option<&Path>,
) -> Result<Envelope<KeyCheckSqlOutput>, CliError> {
    key_check_sql_with_schema(
        table,
        keys,
        join,
        on,
        split,
        include_samples,
        top,
        load_schema(schema)?.as_ref(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn key_check_sql_with_schema(
    table: &str,
    keys: &[String],
    join: Option<&str>,
    on: &[String],
    split: Option<&str>,
    include_samples: bool,
    top: usize,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<KeyCheckSqlOutput>, CliError> {
    let schema = schema.ok_or_else(|| {
        bad_args("--schema is required for offline key-check-sql column resolution")
    })?;
    if keys.is_empty() {
        return Err(bad_args("give at least one --key column"));
    }
    let table_spec = classify_input_spec(table)?;
    let join_spec = match join {
        Some(j) => Some(classify_input_spec(j)?),
        None => None,
    };
    let parsed_split = parse_split(split, join_spec.is_some())?;
    let mut executor = SchemaExecutor::new(schema);
    let options = KeyCheckOptions {
        join: join_spec,
        on: on.to_vec(),
        include_samples,
        top,
    };
    let plan = plan_key_check_inputs(table_spec, keys, &mut executor, &options)
        .map_err(|error| bad_input(key_check_reason(&error.to_string())))?;
    ensure_readonly_output(&plan.sql, "key-check query")?;
    let standalone_join_sql = match (&plan.other, &parsed_split) {
        (Some(other), Some(_)) => {
            let sql = join_sql::build_sql(
                &format!("{} AS kumo_src", plan.table.source),
                &format!("{} AS kumo_src", other.source),
                &plan.on,
                &plan.dialect,
                parsed_split.as_ref(),
                plan.top,
            )
            .map_err(|_| bad_input("could not build join profile SQL"))?;
            ensure_readonly_output(&sql, "join profile query")?;
            Some(sql)
        }
        _ => None,
    };
    Ok(Envelope::new(
        Command::KeyCheckSql,
        KeyCheckSqlOutput {
            executed: false,
            table: plan.table,
            dialect: plan.dialect,
            keys: plan.keys,
            other: plan.other,
            on: plan.on,
            include_samples: plan.include_samples,
            top: plan.top,
            notes: plan.notes,
            sql: plan.sql,
            join_sql: standalone_join_sql,
        },
    ))
}

// ================================================================================ 10. join-order

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JoinPlanNode {
    pub aliases: Vec<String>,
    pub card: f64,
    pub cost: f64,
    pub left: Option<Box<JoinPlanNode>>,
    pub right: Option<Box<JoinPlanNode>>,
}

impl From<&JoinPlan> for JoinPlanNode {
    fn from(p: &JoinPlan) -> Self {
        JoinPlanNode {
            aliases: p.aliases.iter().cloned().collect(),
            card: p.card,
            cost: p.cost,
            left: p.left.as_deref().map(|l| Box::new(JoinPlanNode::from(l))),
            right: p.right.as_deref().map(|r| Box::new(JoinPlanNode::from(r))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JoinOrderOutput {
    pub model: String,
    pub algorithm: String,
    pub tables: Vec<String>,
    pub estimated_card: f64,
    pub estimated_cost: f64,
    pub plan_text: String,
    pub plan: JoinPlanNode,
    pub optimized_sql: Option<String>,
    /// Why there is no `optimized_sql`, although there is a plan.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_rewritten: Option<String>,
    /// Tables, by their name in the query, whose filters could not be run on the rows of the
    /// statistics. The estimate counts all their rows.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub filters_not_read: Vec<String>,
    /// What was collected from the data files, when the statistics came from them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collected: Option<CollectedStats>,
}

/// The data files `join-order` collects its statistics from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct JoinOrderData {
    /// `NAME=FILE`: one file for each table of the query, by the name the query uses.
    pub tables: Vec<String>,
    /// The rows kept per table (default 100000, a random sample of a larger table).
    pub sample_rows: Option<usize>,
    /// The seed of the sample (default 42).
    pub seed: Option<u64>,
    /// Write the statistics here (gzip-compressed JSON), for `stats` of a later run.
    pub save: Option<PathBuf>,
}

/// Statistics collected from data files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CollectedStats {
    pub tables: Vec<CollectedTable>,
    /// The file the statistics were written to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CollectedTable {
    pub table: String,
    pub rows: u64,
    /// Rows the statistics hold. Fewer than `rows` is a sample.
    pub rows_kept: usize,
}

/// Collect the statistics that planning `query` needs from data files.
fn collect_join_stats(
    query: &kumosql_analysis::joinorder::JoinQuery,
    data: &JoinOrderData,
) -> Result<(Statistics, CollectedStats), CliError> {
    use kumosql_analysis::joinorder::{collect_statistics_with, CollectOptions};
    if let Some(path) = &data.save {
        crate::proofs::check_write_target(path, "--save-stats")?;
        let real = |p: &Path| std::fs::canonicalize(p).ok();
        let mut files = data.tables.iter().filter_map(|t| t.split_once('='));
        if path.exists() && files.any(|(_, file)| real(Path::new(file)) == real(path)) {
            return Err(bad_args("--save-stats names a --table file"));
        }
    }
    // The planner knows a table by the last part of its name.
    let read: BTreeSet<&String> = query.tables.values().collect();
    let mut tables = BTreeMap::new();
    for (name, rows) in crate::local_data::read_tables(&data.tables)? {
        let name = name.to_lowercase();
        let last = name.rsplit('.').next().unwrap_or(&name).to_string();
        let known = if read.contains(&name) { name } else { last };
        if tables.insert(known, rows).is_some() {
            return Err(bad_input("two --table files are for the same table"));
        }
    }
    if !read.iter().all(|t| tables.contains_key(*t)) {
        return Err(bad_input(
            "a table of the query has no --table file; give NAME=FILE with the name the query uses",
        ));
    }
    let side = |alias: &str, column: &str| {
        let table = query.tables.get(alias).cloned().unwrap_or_default();
        (table, column.to_string())
    };
    let joins: Vec<_> = query
        .edges
        .iter()
        .map(|e| (side(&e.left, &e.left_col), side(&e.right, &e.right_col)))
        .collect();
    let defaults = CollectOptions::default();
    let options = CollectOptions {
        sample_rows: data.sample_rows.unwrap_or(defaults.sample_rows),
        heavy_bins: defaults.heavy_bins,
        range_bins: defaults.range_bins,
        seed: data.seed.unwrap_or(defaults.seed),
        binning: defaults.binning,
        pin_rows: defaults.pin_rows,
    };
    if options.sample_rows == 0 {
        return Err(bad_args("--sample-rows must be above 0"));
    }
    let stats = collect_statistics_with(&tables, &joins, &options);
    if let Some(path) = &data.save {
        stats
            .save(path)
            .map_err(|_| bad_input("the --save-stats file could not be written"))?;
    }
    let kept = stats.tables.values().map(|t| CollectedTable {
        table: t.name.clone(),
        rows: t.rows,
        rows_kept: t.sample.len(),
    });
    let collected = CollectedStats {
        tables: kept.collect(),
        saved: data.save.as_deref().map(display_name),
    };
    Ok((stats, collected))
}

/// Why joins cannot be reordered, without the names a reason can hold.
fn join_order_reason(reason: &str) -> String {
    if reason.starts_with("relation name ") {
        "two tables of the query have the same name; give each its own alias".to_string()
    } else if reason.starts_with("unknown relation ") {
        "a condition names a table that the query does not join".to_string()
    } else {
        reason.to_string()
    }
}

/// Plan join order offline from a query and a JSON or gzip-JSON statistics cache.
pub fn join_order(
    sql: &str,
    stats: Option<&Path>,
    stats_json: Option<&str>,
    model: &str,
    greedy: bool,
) -> Result<Envelope<JoinOrderOutput>, CliError> {
    let data = JoinOrderData::default();
    join_order_with(sql, stats, stats_json, &data, model, greedy)
}

/// [`join_order`], or with the statistics collected from the data files of `data`.
pub fn join_order_with(
    sql: &str,
    stats: Option<&Path>,
    stats_json: Option<&str>,
    data: &JoinOrderData,
    model: &str,
    greedy: bool,
) -> Result<Envelope<JoinOrderOutput>, CliError> {
    check_bounded_text(sql, "SQL input")?;
    let model = model.trim().to_ascii_lowercase();
    if !matches!(model.as_str(), "cout" | "hash") {
        return Err(bad_args("--model must be 'cout' or 'hash'"));
    }
    let from_files = !data.tables.is_empty();
    if !from_files && *data != JoinOrderData::default() {
        return Err(bad_args(
            "--save-stats, --sample-rows and --seed need --table",
        ));
    }
    if from_files && (stats.is_some() || stats_json.is_some()) {
        return Err(bad_args("give either --stats or --table, not both"));
    }
    let query = parse_join_query(sql).map_err(|reason| {
        if crate::sql::syntax_error(sql).is_some() {
            return crate::sql::unparsed(sql);
        }
        bad_input(format!(
            "the joins of this query cannot be reordered: {}",
            join_order_reason(&reason)
        ))
    })?;
    let mut collected = None;
    let loaded_stats = match (stats, stats_json) {
        (None, None) if from_files => {
            let (stats, report) = collect_join_stats(&query, data)?;
            collected = Some(report);
            stats
        }
        (Some(path), None) => {
            require_file(path, "stats file")?;
            let meta = kumosql_pipeline::fs_paths::metadata(path).map_err(|_| {
                CliError::new(
                    ErrorKind::NotReadable,
                    format!("the stats file {} could not be read", display_name(path)),
                )
            })?;
            if meta.len() > MAX_PARITY_INPUT_BYTES as u64 {
                return Err(bad_input(format!(
                    "the stats file {} exceeds the {MAX_PARITY_INPUT_BYTES}-byte limit",
                    display_name(path)
                )));
            }
            Statistics::load(path).map_err(|_| {
                bad_input(format!(
                    "the stats file {} is not valid join-order statistics",
                    display_name(path)
                ))
            })?
        }
        (None, Some(text)) => {
            check_bounded_text(text, "stats JSON")?;
            Statistics::from_json(text)
                .map_err(|_| bad_input("stats JSON is not valid join-order statistics"))?
        }
        _ => {
            return Err(bad_args(
                "give --stats FILE, or --table NAME=FILE for each table of the query",
            ))
        }
    };
    // Without its rows a table counts as empty, which makes every plan look free.
    if !query
        .tables
        .values()
        .all(|table| loaded_stats.tables.contains_key(table))
    {
        return Err(bad_input(
            "the statistics have no entry for a table of the query; its name is the last part of the table's name, in lower case",
        ));
    }
    let filters_not_read: Vec<String> = query
        .filters
        .iter()
        .filter(|(alias, filters)| {
            let stats = &loaded_stats.tables[&query.tables[*alias]];
            !filters.is_empty()
                && kumosql_analysis::joinorder::passing_rows(stats, alias, filters).is_none()
        })
        .map(|(alias, _)| alias.clone())
        .collect();
    let mut estimator = FactorEstimator::new(&loaded_stats);
    let mut card = |subset: &BTreeSet<String>| estimator.estimate(&query, subset);
    let plan = if greedy {
        joinorder_greedy(&query, &mut card, &model)
    } else {
        joinorder_optimize(&query, &mut card, &model)
    }
    .map_err(|_| {
        bad_input(
            "no join plan covers every table: a condition such as a.x = b.y has to connect them",
        )
    })?;
    let algorithm = if greedy || query.aliases().len() > 14 {
        "greedy"
    } else {
        "dpccp"
    };
    let (optimized_sql, not_rewritten) = match try_to_sql(&query, &plan) {
        Ok(sql) => (Some(sql), None),
        Err(reason) => (None, Some(join_order_reason(&reason))),
    };
    Ok(Envelope::new(
        Command::JoinOrder,
        JoinOrderOutput {
            model,
            algorithm: algorithm.to_string(),
            tables: query.aliases(),
            estimated_card: plan.card,
            estimated_cost: plan.cost,
            plan_text: plan.to_string(),
            plan: JoinPlanNode::from(&plan),
            optimized_sql,
            not_rewritten,
            filters_not_read,
            collected,
        },
    ))
}

// ================================================================================ 11. incremental

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct IncrementalOutput {
    pub models: Vec<kumosql_analysis::incremental::ScanRow>,
    pub summary: BTreeMap<String, BTreeMap<String, usize>>,
    pub unread: Vec<ActionUnknown>,
    /// What the caller stated and nothing checked. The verdicts rest on it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub assumptions: Vec<String>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// files; absent for a single `--sqlx` model, which has no project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<InputResolution>,
}

/// What the caller of [`incremental`] states about the tables and the output.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IncrementalFacts {
    /// `TABLE=COL[,COL]`: the columns that identify a row of a source table.
    pub assume_grain: Vec<String>,
    /// `TABLE=COL`: the event-time column of a source table.
    pub event_times: Vec<String>,
    /// Output columns that may differ from a full refresh, such as a load time.
    pub ignore_columns: Vec<String>,
}

impl IncrementalFacts {
    /// The facts, each checked against the tables and columns that `models` read and write.
    fn read(
        &self,
        models: &[IncrementalModel],
        columns: &BTreeMap<String, Vec<(String, String)>>,
    ) -> Result<StatedFacts, CliError> {
        let pairs = |specs: &[String], usage: &str| {
            kumosql_mcp::parse_assumed_grain(specs).map_err(|_| bad_args(usage))
        };
        let keys = pairs(&self.assume_grain, "--assume-grain expects TABLE=COL[,COL]")?;
        let mut event_times = Vec::new();
        for (table, mut named) in pairs(&self.event_times, "--event-time expects TABLE=COL")? {
            match (named.pop(), named.is_empty()) {
                (Some(column), true) => event_times.push((table, column)),
                _ => return Err(bad_args("--event-time expects TABLE=COL")),
            }
        }
        let read: BTreeSet<String> = models
            .iter()
            .flat_map(|model| infer_sources(model, &BTreeMap::new()).into_keys())
            .collect();
        let known = |table: &str, column: &str, flag: &str| {
            if !read.iter().any(|source| same_table(source, table)) {
                return Err(CliError::new(
                    ErrorKind::NotFound,
                    format!("{flag} names a table that no incremental model reads"),
                ));
            }
            let mut listed = columns.iter().filter(|(name, _)| same_table(name, table));
            let (Some((_, listed)), None) = (listed.next(), listed.next()) else {
                return Ok(None);
            };
            let found = listed.iter().find(|(c, _)| c.eq_ignore_ascii_case(column));
            found.map(|(_, ty)| Some(ty.as_str())).ok_or_else(|| {
                let message = format!("{flag} names a column that the schema does not list");
                CliError::new(ErrorKind::NotFound, message)
            })
        };
        for (table, key) in &keys {
            for column in key {
                known(table, column, "--assume-grain")?;
            }
        }
        for (table, column) in &event_times {
            if known(table, column, "--event-time")?.is_some_and(|ty| !is_event_time_type(ty)) {
                return Err(bad_args(
                    "--event-time names a column that is not a DATE, DATETIME or TIMESTAMP",
                ));
            }
        }
        let ignore_columns = crate::local_data::split_names(&self.ignore_columns);
        for column in &ignore_columns {
            let written = models.iter().any(|model| {
                let query = kumosql_sql::parse_query(&model.full_sql).ok();
                query
                    .and_then(|q| q.known_output_names())
                    .is_none_or(|names| names.iter().any(|name| name.eq_ignore_ascii_case(column)))
            });
            if !written {
                return Err(CliError::new(
                    ErrorKind::NotFound,
                    "--ignore-column names a column that no incremental model writes",
                ));
            }
        }
        Ok(StatedFacts {
            keys,
            event_times,
            ignore_columns,
        })
    }
}

/// `facts` as sentences.
fn incremental_assumptions(facts: &StatedFacts) -> Vec<String> {
    let keys = facts.keys.iter().map(|(table, key)| {
        let key = key.join(", ");
        format!("{table} has one row per {key}")
    });
    let times = facts
        .event_times
        .iter()
        .map(|(table, column)| format!("{column} is the event time of {table}"));
    let ignored = facts
        .ignore_columns
        .iter()
        .map(|column| format!("{column} may differ from a full refresh"));
    keys.chain(times).chain(ignored).collect()
}

/// Analyze incremental models in a Dataform project or a single SQLX model offline.
#[allow(clippy::too_many_arguments)]
pub fn incremental(
    project_dir: Option<&Path>,
    sqlx: Option<&str>,
    seeds: u64,
    batches: usize,
    seed: u64,
    change_kinds: &[String],
    facts: &IncrementalFacts,
    schema: Option<&Path>,
) -> Result<Envelope<IncrementalOutput>, CliError> {
    incremental_with_schema(
        project_dir,
        None,
        sqlx,
        seeds,
        batches,
        seed,
        change_kinds,
        &[],
        facts,
        None,
        load_schema(schema)?.as_ref(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn incremental_with_schema(
    project_dir: Option<&Path>,
    compiled: Option<&Path>,
    sqlx: Option<&str>,
    seeds: u64,
    batches: usize,
    seed: u64,
    change_kinds: &[String],
    changing_tables: &[String],
    facts: &IncrementalFacts,
    timeout_seconds: Option<FloatArg>,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<IncrementalOutput>, CliError> {
    for kind in change_kinds {
        if !CHANGE_KINDS.contains(&kind.as_str()) {
            return Err(bad_args("unknown --change-kind value"));
        }
    }
    let default = SearchOptions::default();
    let mut search = SearchOptions {
        seeds,
        batches,
        seed,
        tables: (!changing_tables.is_empty()).then(|| changing_tables.to_vec()),
        time_limit: parse_timeout(timeout_seconds, "--timeout-seconds")?.or(default.time_limit),
        stated: default.stated,
    };
    let overrides: BTreeMap<String, Vec<(String, String)>> = schema
        .map(|sf| {
            sf.tables
                .iter()
                .map(|(t, fields)| {
                    let typed = |f: &kumosql_pipeline::SchemaField| {
                        let ty = f.field_type.clone().unwrap_or_else(|| "STRING".into());
                        (f.name.clone(), ty)
                    };
                    (t.clone(), fields.iter().map(typed).collect())
                })
                .collect()
        })
        .unwrap_or_default();
    let check_changing = |models: &[IncrementalModel]| {
        let read: BTreeSet<String> = models
            .iter()
            .flat_map(|model| infer_sources(model, &BTreeMap::new()).into_keys())
            .collect();
        if changing_tables
            .iter()
            .all(|table| read.iter().any(|source| same_table(source, table)))
        {
            Ok(())
        } else {
            Err(CliError::new(
                ErrorKind::NotFound,
                "--changing-table names a table that no incremental model reads",
            ))
        }
    };
    match (project_dir, sqlx) {
        (Some(dir), None) => {
            if !change_kinds.is_empty() {
                return Err(bad_args(
                    "--change-kind is only supported with single-model SQLX input",
                ));
            }
            let pipeline = load_project_with(dir, schema, compiled)?;
            let read: Vec<IncrementalModel> = pipeline
                .models
                .values()
                .filter_map(|model| incremental_model_from_pipeline(model).ok())
                .collect();
            check_changing(&read)?;
            search.stated = facts.read(&read, &overrides)?;
            let models = scan_pipeline_with(&pipeline, &search, &overrides);
            let summary = summarise_incremental(&models);
            Ok(Envelope::new(
                Command::Incremental,
                IncrementalOutput {
                    models,
                    summary,
                    unread: read_gaps(&pipeline),
                    assumptions: incremental_assumptions(&search.stated),
                    resolution: Some(pipeline.input_resolution()),
                },
            ))
        }
        (None, Some(text)) => {
            // a single model has no project, so no compiled graph
            check_project_sql(text)?;
            let mut model = kumosql_analysis::incremental::parse_incremental_sqlx(text, "model")
                .map_err(|error| {
                    let reason = error.to_string();
                    let safe = [
                        "config type is not incremental",
                        "an interpolation that is not",
                    ];
                    bad_input(if safe.iter().any(|start| reason.starts_with(start)) {
                        format!("the --sqlx model cannot be checked: {reason}")
                    } else if reason.starts_with("cannot read the SQLX config") {
                        "the config block of the --sqlx model could not be read".to_string()
                    } else {
                        "could not parse incremental SQLX model".to_string()
                    })
                })?;
            if !holds_query(&model.incremental_sql) {
                return Err(bad_input("the --sqlx model has no query"));
            }
            check_changing(std::slice::from_ref(&model))?;
            search.stated = facts.read(std::slice::from_ref(&model), &overrides)?;
            let sources = stated_sources(&mut model, &overrides, &search.stated);
            let verdicts = if change_kinds.is_empty() {
                CONTRACTS
                    .iter()
                    .map(|(name, kinds)| {
                        (
                            (*name).to_string(),
                            check_incremental(&model, &sources, kinds, &search),
                        )
                    })
                    .collect()
            } else {
                let kinds: Vec<&str> = change_kinds.iter().map(String::as_str).collect();
                BTreeMap::from([(
                    "custom".to_string(),
                    check_incremental(&model, &sources, &kinds, &search),
                )])
            };
            let models = vec![kumosql_analysis::incremental::ScanRow {
                model: model.target,
                verdicts,
            }];
            let summary = summarise_incremental(&models);
            Ok(Envelope::new(
                Command::Incremental,
                IncrementalOutput {
                    models,
                    summary,
                    unread: Vec::new(),
                    assumptions: incremental_assumptions(&search.stated),
                    resolution: None,
                },
            ))
        }
        _ => Err(bad_args("give exactly one of project_dir and --sqlx")),
    }
}

// ================================================================================ 12. ci-check

#[derive(Debug, Serialize)]
pub struct CiCheckOutput {
    pub check_name: &'static str,
    pub conclusion: &'static str,
    pub summary: String,
    pub comment: String,
    pub changes: Vec<crate::ModelChange>,
    pub diagnostics: Vec<crate::SnapshotDiagnostic>,
    /// How many actions of each snapshot were resolved from a compiled graph and how many from
    /// raw files.
    pub resolution: crate::local::SnapshotResolution,
    /// Where each side was read from: a folder, or a git revision with its commit id.
    pub snapshots: crate::local::Snapshots,
}

/// Produce a conservative CI check conclusion comparing two local Dataform snapshots, each a
/// project folder or a git revision.
pub fn ci_check_report(
    base: &Path,
    head: &Path,
    fail_on_unproven: bool,
    schema: Option<&Path>,
) -> Result<Envelope<CiCheckOutput>, CliError> {
    ci_check_with_schema(
        base,
        head,
        None,
        None,
        None,
        fail_on_unproven,
        &CiCheckDetails::default(),
        load_schema(schema)?.as_ref(),
    )
}

/// What `ci-check` says about each change beyond its evidence.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CiCheckDetails {
    /// Statistics, dry-run bytes and rates: each change gets a `cost_estimate`, and the comment
    /// shows it.
    pub cost: crate::CostOptions,
    /// Figures the caller has: a JSON object of model name to `{basis, before, after}`.
    pub costs: Option<PathBuf>,
    /// Compare each added or modified model with the tables that may already compute the same.
    pub overlaps: bool,
    /// Usage exports, as `change-report --usage` reads them: each change lists the readers outside
    /// the project that it reaches, and the comment names them.
    pub usage: Vec<PathBuf>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn ci_check_with_schema(
    base: &Path,
    head: &Path,
    base_compiled: Option<&Path>,
    head_compiled: Option<&Path>,
    repo: Option<&Path>,
    fail_on_unproven: bool,
    details: &CiCheckDetails,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<CiCheckOutput>, CliError> {
    let cost_context = details.cost.context()?;
    let usage = crate::load_usage_opt(&details.usage)?;
    let anchors = crate::git_input::Anchors::new(repo, &[base, head]);
    let mut base_side = crate::git_input::load_side(base, &anchors, schema, base_compiled)?;
    let mut head_side = crate::git_input::load_side(head, &anchors, schema, head_compiled)?;
    crate::project_scan::add_views(&mut base_side.pipeline)?;
    crate::project_scan::add_views(&mut head_side.pipeline)?;
    crate::project_scan::add_known_lineage(&mut base_side.pipeline)?;
    crate::project_scan::add_known_lineage(&mut head_side.pipeline)?;
    let options = ReportOptions {
        base_root: base_side.root.as_deref(),
        head_root: head_side.root.as_deref(),
        base_texts: base_side.texts.as_ref(),
        head_texts: head_side.texts.as_ref(),
        generated_at: Some(String::new()),
        skip_overlaps: !details.overlaps,
        usage: usage.as_ref(),
        costs: crate::cost_options::supplied_costs(
            details.costs.as_deref(),
            [&head_side.pipeline, &base_side.pipeline],
        )?,
        cost_inputs: cost_context.as_ref(),
        ..Default::default()
    };
    let (base_pipeline, head_pipeline) = (base_side.pipeline, head_side.pipeline);
    let mut raw = build_change_report(&base_pipeline, &head_pipeline, &options);
    let mut changes: Vec<crate::ModelChange> = serde_json::from_value(raw["changes"].take())
        .map_err(|_| CliError::internal("the change report has an unexpected shape"))?;
    // the check is redacted: the class stays, the SQL that backs it does not
    for change in &mut changes {
        if let Some(Value::Object(evidence)) = &mut change.class_evidence {
            for key in ["predicate_changes", "difference_surface", "affected_rows"] {
                evidence.remove(key);
            }
        }
        if let Some(Value::Object(overlaps)) = &mut change.overlaps {
            for key in ["rollups", "rollups_summary"] {
                overlaps.remove(key);
            }
        }
    }
    let diagnostics = crate::local::snapshot_diagnostics(&base_pipeline, &head_pipeline);
    // Project to redacted structured data before rendering the CI comment so raw parser
    // messages, proof text, and host paths never appear in the output.
    let sanitized_diags: Vec<Value> = diagnostics
        .iter()
        .map(|d| json!({"asset": d.asset, "message": d.code}))
        .collect();
    let sanitized_report = json!({
        "changes": changes,
        "diagnostics": sanitized_diags,
    });
    let check = ci_check::build_check(Some(&sanitized_report), fail_on_unproven);
    let conclusion = ci_check::conclude(Some(&sanitized_report), fail_on_unproven);
    let summary = check["summary"].as_str().unwrap_or_default().to_string();
    let comment = ci_check::render_comment(Some(&sanitized_report), fail_on_unproven);
    Ok(Envelope::new(
        Command::CiCheck,
        CiCheckOutput {
            check_name: ci_check::CHECK_NAME,
            conclusion,
            summary,
            comment,
            changes,
            diagnostics,
            resolution: crate::local::SnapshotResolution {
                base: base_pipeline.input_resolution(),
                head: head_pipeline.input_resolution(),
            },
            snapshots: crate::local::Snapshots {
                base: base_side.source,
                head: head_side.source,
            },
        },
    ))
}

// ================================================================================ 13. consolidate

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConsolidateOutput {
    pub applied: bool,
    pub status: String,
    pub reason: String,
    pub target: String,
    pub folded: Vec<String>,
    pub sql: String,
    pub original_sql: String,
    pub assumptions: Vec<String>,
    pub notes: Vec<String>,
    pub admission: Value,
    /// `unconditional`, `scoped`, `conditional` (the proof rests on a declared fact, such as one
    /// an enabled assertion states and is assumed to pass, listed in `fact_dependencies`) or
    /// `unresolved`.
    pub proof_outcome: String,
    /// The assumed facts the proof relied on: `{fact, premise, assertions, admitted_as}`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fact_dependencies: Vec<Value>,
    /// What the run let the proof rest on: `{assume_assertions, authorized_facts,
    /// accept_error_scope, assumed, withheld: [{fact, reason}], check_sql, checks}`.
    pub fact_admission: Value,
    /// `proved`, `conditional` or `unknown`. A conditional fold is never applied: its
    /// `admission` stays refused.
    pub tier: Tier,
    /// The route that proved the fold: `congruence` or `prover`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proved_by: Option<ProvedBy>,
    /// Why the fold is not proved, in the same vocabulary as `rewrite`'s `unknown_reason`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unknown_reason: Option<VerdictReason>,
    /// For a conditional fold: what would settle it, cheapest first. All are needed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unlockers: Vec<Unlocker>,
    /// For a fold left unproven only because rows can tie: one read-only query per tie-dependent
    /// window, counting the groups of rows that tie (see `--same-tie-breaking`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tie_check_sql: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timed_out: Option<bool>,
    pub unread: Vec<ActionUnknown>,
    /// With status `equivalent`: what produced the proof, with the fingerprints of
    /// `original_sql` and `sql` (`kumosql/output-proof-record/v1`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record: Option<Value>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// SQLX, SQL or JavaScript files.
    pub resolution: InputResolution,
    /// `--migrate-assertions` was in effect (left out otherwise).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub migrate_assertions: bool,
    /// Each standalone assertion that reads a folded table: `{model, path, reads, status, why,
    /// sql?}`, `status` `migrated` (with `--migrate-assertions`, rewritten and proved) or
    /// `dropped`. Such an assertion never blocks the fold.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub assertion_readers: Vec<Value>,
    /// Each settled check of a folded table's inline assertions (`--migrate-assertions`), in
    /// `reduce`'s shape: `{model, path, check, status, target, why}`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub migrated_assertions: Vec<Value>,
    /// Each check of a folded table's inline assertions that goes with it: `{model, path, check,
    /// why}`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dropped_assertions: Vec<Value>,
    /// The standalone assertion files `--migrate-assertions` proposes: `{model, path,
    /// migrated_from, text}`. Nothing is written.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub assertion_files: Vec<Value>,
    /// Each folded table a usage export names that `--allow-delete` let go: `{model,
    /// usage_exports}`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub externally_consumed: Vec<Value>,
}

/// What a fold does beyond the proof (see [`consolidate_with`]): the assertions on the folded
/// tables, and the usage exports that guard them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConsolidateFollowUpArgs {
    /// `--migrate-assertions`: settle the inline assertions of each folded table as `reduce`
    /// does (subsumed by the target, moved to its config, or to a proposed standalone assertion)
    /// and rewrite each standalone assertion that reads a folded table. Every move is proved;
    /// nothing is written.
    pub migrate_assertions: bool,
    /// `--usage`: usage exports, read as `reduce --usage` reads them. A folded table one of them
    /// names is refused unless `allow_delete` names it.
    pub usage: Vec<std::path::PathBuf>,
    /// `--allow-delete`: folded tables that may go although a usage export names them.
    pub allow_delete: Vec<String>,
}

/// Dry-run consolidation proposal folding `tables` into `target`. Never writes files.
pub fn consolidate(
    project_dir: &Path,
    tables: &[String],
    target: &str,
    stable_selection: bool,
    timeout_seconds: Option<f64>,
    schema: Option<&Path>,
) -> Result<Envelope<ConsolidateOutput>, CliError> {
    consolidate_admitting(
        project_dir,
        tables,
        target,
        stable_selection,
        timeout_seconds,
        schema,
        &crate::RefactorAdmission::default(),
    )
}

/// [`consolidate_admitting`] with the assertion and usage options of [`ConsolidateFollowUpArgs`].
/// `admission.admit` takes `universal`, `data` and `execution`. Reads the usage exports given;
/// never writes files.
#[allow(clippy::too_many_arguments)]
pub fn consolidate_with(
    project_dir: &Path,
    tables: &[String],
    target: &str,
    stable_selection: bool,
    timeout_seconds: Option<f64>,
    schema: Option<&Path>,
    admission: &crate::RefactorAdmission,
    follow_up: &ConsolidateFollowUpArgs,
) -> Result<Envelope<ConsolidateOutput>, CliError> {
    let timeout = timeout_seconds.map(FloatArg::from_f64).transpose()?;
    consolidate_with_schema(
        project_dir,
        None,
        tables,
        target,
        stable_selection,
        false,
        timeout,
        load_schema(schema)?.as_ref(),
        admission,
        false,
        follow_up,
    )
}

/// [`consolidate`] under an admission policy (see [`crate::RefactorAdmission`]).
pub fn consolidate_admitting(
    project_dir: &Path,
    tables: &[String],
    target: &str,
    stable_selection: bool,
    timeout_seconds: Option<f64>,
    schema: Option<&Path>,
    admission: &crate::RefactorAdmission,
) -> Result<Envelope<ConsolidateOutput>, CliError> {
    let timeout = timeout_seconds.map(FloatArg::from_f64).transpose()?;
    consolidate_with_schema(
        project_dir,
        None,
        tables,
        target,
        stable_selection,
        false,
        timeout,
        load_schema(schema)?.as_ref(),
        admission,
        false,
        &ConsolidateFollowUpArgs::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn consolidate_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    tables: &[String],
    target: &str,
    stable_selection: bool,
    include_generated: bool,
    timeout_seconds: Option<FloatArg>,
    schema: Option<&SchemaFile>,
    admission: &crate::RefactorAdmission,
    same_tie_breaking: bool,
    follow_up: &ConsolidateFollowUpArgs,
) -> Result<Envelope<ConsolidateOutput>, CliError> {
    let ConsolidateFollowUpArgs {
        migrate_assertions,
        usage: usage_files,
        allow_delete,
    } = follow_up;
    if tables.is_empty() {
        return Err(bad_args("give at least one --table to fold"));
    }
    if target.trim().is_empty() {
        return Err(bad_args("--target must not be empty"));
    }
    if allow_delete.iter().any(|t| t.trim().is_empty()) {
        return Err(bad_args("--allow-delete must not be empty"));
    }
    let timeout = parse_timeout(timeout_seconds, "--timeout-seconds")?;
    let crate::refactor_admission::ResolvedAdmission {
        assume,
        policy,
        execution,
        check_sql,
        withheld,
        contracts: _,
    } = admission.resolve_admitting_execution()?;
    let mut usage = Vec::new();
    for path in usage_files {
        usage.extend(crate::reduce_keep::usage_refs(path)?);
    }
    let pipeline = load_project_with(project_dir, schema, compiled)?;
    let mut facts = prover_schema(&pipeline);
    // the folded tables go, and their assertions with them: nothing they state is assumed
    let target_key = kumosql_refactor::pipeline_equivalence::resolve_model(&pipeline, target).ok();
    let gone: BTreeSet<String> = tables
        .iter()
        .filter_map(|t| kumosql_refactor::pipeline_equivalence::resolve_model(&pipeline, t).ok())
        .filter(|k| Some(k) != target_key.as_ref())
        .collect();
    if assume || check_sql || policy.authorized_facts {
        kumosql_refactor::assumed_facts::add_active_assertions(&pipeline, &mut facts, &gone);
    }
    let mut assumed = kumosql_refactor::assumed_facts::assume_active_assertions(
        &pipeline, &mut facts, &gone, &withheld, assume, policy,
    );
    if check_sql && !assumed.admission.authorized_facts {
        assumed.attach_checks();
    }
    let options = ConsolidateOptions {
        schema: Some(facts),
        stable_selection,
        include_generated,
        timeout,
        admission: assumed.admission,
        admit_execution: execution,
        same_tie_breaking,
        migrate_assertions: *migrate_assertions,
        usage,
        allow_delete: allow_delete.clone(),
    };
    let result = consolidate_tables(&pipeline, tables, target, &options).map_err(|error| {
        if error.generated {
            // names only the table and the spec path, never SQL
            bad_input(error.message)
        } else if matches!(
            error.kind,
            kumosql_refactor::consolidate::ConsolidationErrorKind::StillReadOutside
                | kumosql_refactor::consolidate::ConsolidationErrorKind::ExternallyConsumed
        ) {
            // the message names the blocking readers by their model keys
            // (`consolidate::blocking_readers`), or the folded tables and the file names of the
            // usage exports that name them, never SQL
            bad_input(format!(
                "could not build a consolidation proposal ({}): {}: {}",
                error.kind.code(),
                error.kind.sanitized_message(),
                error.message
            ))
        } else {
            bad_input(format!(
                "could not build a consolidation proposal ({}): {}",
                error.kind.code(),
                error.kind.sanitized_message()
            ))
        }
    })?;
    let admission = serde_json::to_value(&result.admission)
        .map_err(|_| CliError::internal("could not serialize admission decision"))?;
    let proved = result.status == "equivalent";
    let proof_outcome = assumed
        .proof_outcome(proved, &result.assumptions)
        .to_string();
    let fact_dependencies = if proved {
        assumed.dependencies(&result.assumptions)
    } else {
        Vec::new()
    };
    let mut assumptions = result.assumptions;
    if proved {
        assumptions.extend(assumed.assumption_lines(&assumptions.clone()));
    }
    let record = (result.status == "equivalent").then(|| {
        kumosql_prover::output_record(
            "consolidation",
            &assumptions,
            &result.original_sql,
            &result.sql,
        )
    });
    Ok(Envelope::new(
        Command::Consolidate,
        ConsolidateOutput {
            applied: false,
            status: result.status,
            reason: result.reason,
            target: result.target,
            folded: result.folded,
            sql: result.sql,
            original_sql: result.original_sql,
            assumptions,
            notes: result.notes,
            admission,
            proof_outcome,
            fact_dependencies,
            fact_admission: assumed.to_json(),
            tier: result.tier,
            proved_by: result.proved_by,
            unknown_reason: result.unknown_reason,
            unlockers: result.unlockers,
            tie_check_sql: result.tie_check_sql,
            timed_out: result.timed_out.then_some(true),
            unread: read_gaps(&pipeline),
            record,
            resolution: pipeline.input_resolution(),
            migrate_assertions: result.follow_up.migrate_assertions,
            assertion_readers: result.follow_up.assertion_readers,
            migrated_assertions: result.follow_up.migrated_assertions,
            dropped_assertions: result.follow_up.dropped_assertions,
            assertion_files: result.follow_up.assertion_files,
            externally_consumed: result.follow_up.externally_consumed,
        },
    ))
}

// ================================================================================ 14. shared-models

/// Read a convention file (YAML, up to 256 KiB). The error names the file, never its text.
pub(crate) fn load_conventions(
    path: &Path,
) -> Result<kumosql_pipeline::conventions::Conventions, CliError> {
    let name = display_name(path);
    let bytes = kumosql_pipeline::fs_paths::read(path).map_err(|_| {
        CliError::new(
            ErrorKind::NotFound,
            format!("the convention file {name} cannot be read"),
        )
    })?;
    let text = String::from_utf8(bytes).map_err(|_| {
        CliError::new(
            ErrorKind::NotReadable,
            format!("the convention file {name} is not UTF-8"),
        )
    })?;
    kumosql_pipeline::conventions::Conventions::parse(&text)
        .map_err(|detail| bad_input(format!("{name}: {detail}")))
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SharedModelsOutput {
    pub applied: bool,
    pub files_available: bool,
    pub groups: Vec<Value>,
    pub patch: Option<Value>,
    /// With `tiers`: how many groups are in each tier, and the extractable groups left unchecked
    /// (beyond [`kumosql_refactor::shared_models::MAX_TIERED_GROUPS`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tiers: Option<Value>,
    pub unread: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// SQLX, SQL or JavaScript files. A patch over a compiled model is proved on the graph's SQL.
    pub resolution: InputResolution,
    /// With `near_duplicates`: a shared superset model for each near-duplicate cluster, proved
    /// groups first (see [`kumosql_refactor::shared_models::near_duplicate_supersets`]). Only a
    /// proved and admitted group carries SQL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub near_duplicate_groups: Option<Vec<Value>>,
    /// Production schedules of `--workflows` that could not be used in full.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unresolved_schedules: Vec<crate::UnresolvedSchedule>,
}

/// Dry-run repeated-CTE detection and shared-model extraction proposals. Never writes files.
pub fn shared_models(
    project_dir: &Path,
    group_id: Option<&str>,
    name: Option<&str>,
    kind: Option<&str>,
    min_nodes: usize,
    conventions: Option<&Path>,
    schema: Option<&Path>,
) -> Result<Envelope<SharedModelsOutput>, CliError> {
    shared_models_with_tiers(
        project_dir,
        group_id,
        name,
        kind,
        min_nodes,
        conventions,
        false,
        schema,
    )
}

/// [`shared_models`], and with `tiers` also place every group: proved, conditional (ranked, with
/// the unlockers that would settle each), unknown or refuted. Placing an extractable group
/// checks its patch, so it costs a proof per group (the first
/// [`kumosql_refactor::shared_models::MAX_TIERED_GROUPS`]).
#[allow(clippy::too_many_arguments)]
pub fn shared_models_with_tiers(
    project_dir: &Path,
    group_id: Option<&str>,
    name: Option<&str>,
    kind: Option<&str>,
    min_nodes: usize,
    conventions: Option<&Path>,
    tiers: bool,
    schema: Option<&Path>,
) -> Result<Envelope<SharedModelsOutput>, CliError> {
    shared_models_with_schema(
        project_dir,
        None,
        group_id,
        name,
        kind,
        min_nodes,
        conventions,
        tiers,
        false,
        &SharedModelProofs::default(),
        None,
        load_schema(schema)?.as_ref(),
    )
}

/// [`shared_models_with_tiers`], and with `near_duplicates` also a shared superset model for each
/// near-duplicate cluster (an extra column, an extra filter, a different constant): planned from
/// the variants themselves, with every thin caller proved equal to its variant. Costs a proof per
/// variant of each absorbable cluster.
#[allow(clippy::too_many_arguments)]
pub fn shared_models_with_near_duplicates(
    project_dir: &Path,
    group_id: Option<&str>,
    name: Option<&str>,
    kind: Option<&str>,
    min_nodes: usize,
    conventions: Option<&Path>,
    tiers: bool,
    near_duplicates: bool,
    schema: Option<&Path>,
) -> Result<Envelope<SharedModelsOutput>, CliError> {
    shared_models_with_schema(
        project_dir,
        None,
        group_id,
        name,
        kind,
        min_nodes,
        conventions,
        tiers,
        near_duplicates,
        &SharedModelProofs::default(),
        None,
        load_schema(schema)?.as_ref(),
    )
}

/// One near-duplicate group. With `conditions` a caller that is not proven also lists the facts it
/// would hold under and what would settle it.
fn near_duplicate_json(group: &NearDuplicateSuperset, conditions: bool) -> Value {
    let mut out = group.to_json();
    if conditions {
        if let Some(rows) = out["callers"].as_array_mut() {
            for (row, caller) in rows.iter_mut().zip(&group.callers) {
                if !caller.conditions.is_empty() {
                    row["conditions"] = json!(caller.conditions);
                }
                if !caller.unlockers.is_empty() {
                    row["unlockers"] = json!(caller.unlockers);
                }
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn shared_models_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    group_id: Option<&str>,
    name: Option<&str>,
    kind: Option<&str>,
    min_nodes: usize,
    conventions: Option<&Path>,
    tiers: bool,
    near_duplicates: bool,
    proofs: &SharedModelProofs,
    schedules: Option<&crate::ScheduleFiles>,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<SharedModelsOutput>, CliError> {
    let SharedModelProofs {
        admit,
        similarity,
        conditions,
    } = proofs;
    let (admission, admit_execution) = crate::edit_policy(*admit);
    let threshold = similarity.map_or(NearSupersetOptions::default().threshold, FloatArg::get);
    if !(0.0..=1.0).contains(&threshold) {
        return Err(bad_args("--similarity must be a number from 0 to 1"));
    }
    if min_nodes < 1 {
        return Err(bad_args("--min-nodes must be at least 1"));
    }
    if let Some(k) = kind {
        if !matches!(k, "view" | "table") {
            return Err(bad_args("--kind must be 'view' or 'table'"));
        }
    }
    if group_id.is_none() {
        if name.is_some() || kind.is_some() {
            return Err(bad_args(
                "--name and --kind are for the model that --group-id extracts",
            ));
        }
        if schedules.is_some() && !tiers {
            return Err(bad_args("schedules are used with --group-id or --tiers"));
        }
        if *admit != crate::CategorySet::default() && !tiers && !near_duplicates {
            return Err(bad_args(
                "--admit is used with --group-id, --tiers or --near-duplicates",
            ));
        }
    }
    let conventions = conventions.map(load_conventions).transpose()?;
    let pipeline = load_project_with(project_dir, schema, compiled)?;
    let files = read_project_files(project_dir);
    let mut groups = repeated_ctes(&pipeline, &files, min_nodes);
    groups.sort_by(|a, b| {
        (!a.extractable())
            .cmp(&!b.extractable())
            .then(b.sites.len().cmp(&a.sites.len()))
            .then(b.node_count.cmp(&a.node_count))
            .then(a.id.cmp(&b.id))
    });
    let schedules = schedules
        .map(|files| crate::dataform_files::schedule_times(&pipeline, files))
        .transpose()?;
    let options = ExtractOptions {
        name: name.map(str::to_string),
        kind: kind.map(str::to_string),
        pipeline: Some(&pipeline),
        prove: None,
        min_nodes: Some(min_nodes),
        admission,
        conventions: conventions.as_ref(),
        schedules: schedules.as_ref().map(|s| &s.by_table),
    };
    let patch = match group_id {
        Some(id) => {
            let group = groups.iter().find(|group| group.id == id).ok_or_else(|| {
                bad_input("--group-id is not the id of a group in `groups` (see --min-nodes)")
            })?;
            if !group.extractable() {
                return Err(bad_input(
                    "the group of --group-id cannot be extracted: `problem` in its entry of `groups` says why",
                ));
            }
            let extracted = extract_shared_model(&files, id, &options).map_err(|_| {
                bad_input(match name {
                    Some(_) => "--name is not free, or not letters, digits and underscores",
                    None => "could not build a shared-model patch for that group",
                })
            })?;
            Some(extracted.to_json())
        }
        None => None,
    };
    let mut group_values: Vec<Value> = groups.iter().map(RepeatedCte::to_json).collect();
    let mut tier_summary = None;
    if tiers {
        let report = candidate_tiers(&files, &groups, &options);
        let mut by_id: BTreeMap<String, Value> = group_values
            .drain(..)
            .filter_map(|v| Some((v.get("id")?.as_str()?.to_string(), v)))
            .collect();
        let mut ordered = Vec::new();
        for candidate in &report.candidates {
            if let Some(mut group) = by_id.remove(&candidate.group) {
                if let (Some(object), Value::Object(extra)) =
                    (group.as_object_mut(), candidate.to_json())
                {
                    for (key, value) in extra {
                        if key != "group" {
                            object.insert(key, value);
                        }
                    }
                    // a group that is not conditional keeps no stale unlockers
                    if candidate.unlockers.is_empty() {
                        object.remove("unlockers");
                    }
                }
                ordered.push(group);
            }
        }
        // groups whose patch was not checked keep their place after the placed ones
        ordered.extend(groups.iter().filter_map(|g| by_id.remove(&g.id)));
        group_values = ordered;
        let count = |tier: Tier| report.candidates.iter().filter(|c| c.tier == tier).count();
        tier_summary = Some(json!({
            "proved": count(Tier::Proved),
            "conditional": count(Tier::Conditional),
            "unknown": count(Tier::Unknown),
            "refuted": count(Tier::Refuted),
            "unchecked": report.unchecked,
        }));
    }
    Ok(Envelope::new(
        Command::SharedModels,
        SharedModelsOutput {
            applied: false,
            files_available: !files.is_empty(),
            groups: group_values,
            patch,
            tiers: tier_summary,
            unread: read_gaps(&pipeline),
            resolution: pipeline.input_resolution(),
            near_duplicate_groups: near_duplicates.then(|| {
                near_duplicate_supersets(
                    &pipeline,
                    &NearSupersetOptions {
                        min_nodes,
                        threshold,
                        admission,
                        admit_execution,
                        conditional: *conditions,
                    },
                )
                .iter()
                .map(|group| near_duplicate_json(group, *conditions))
                .collect()
            }),
            unresolved_schedules: schedules.map(|s| s.unresolved).unwrap_or_default(),
        },
    ))
}

/// How `shared-models` proves its proposals.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SharedModelProofs {
    /// `--admit`: the assumption categories an edited model's proof may rest on (see
    /// [`crate::project_edit_admission`]). `execution` applies to near duplicates. The default
    /// admits none.
    pub admit: crate::CategorySet,
    /// `--similarity`: the least similarity (`0..=1`) of a near duplicate to the variant its
    /// cluster is built on; the default is 0.7.
    pub similarity: Option<FloatArg>,
    /// `--conditions`: also report, per near duplicate that is not proven, the facts it would hold
    /// under (`conditions`) and what would settle it (`unlockers`). It never changes a status.
    pub conditions: bool,
}

// ================================================================================ 15. minimize

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MinimizeOutput {
    pub applied: bool,
    pub tables: BTreeMap<String, String>,
    pub protected: Vec<String>,
    pub proofs: BTreeMap<String, Value>,
    pub score: f64,
    pub original_score: f64,
    pub moves: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<String>,
    pub added: Vec<String>,
    pub tried: usize,
    pub rejected: usize,
    pub rejected_moves: Vec<Value>,
    /// Every rejected move by reason code (`rejected_moves` keeps a few examples with their text).
    pub rejections: Rejections,
    /// Rewrites were rejected because rows can tie: one read-only query per tie-dependent window
    /// of the given tables, counting the groups of rows that tie (see `--same-tie-breaking`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tie_check_sql: Vec<String>,
    /// The cap on one table's SQL the search ran under, in bytes (`--max-sql-bytes`).
    pub max_sql_bytes: usize,
    /// How many tables the given tables read without being among them had their columns
    /// `declared` (by `--schema`), taken from the compiled graph (`--compiled`), `inferred`, or
    /// are `unknown`.
    pub column_sources: Value,
    pub stopped: String,
    pub seconds: f64,
    /// Proofs of moves that `--timeout-seconds` or the end of the time budget cut short: such a
    /// move is rejected. Left out when there is none.
    #[serde(skip_serializing_if = "is_zero")]
    pub timed_out_proofs: usize,
    pub complexity_unscored_tables: usize,
    pub evidence: String,
    /// The deterministic work budget the search ran under, when one was given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work_budget: Option<u64>,
    /// Units of prover work the search used, when a budget was given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work_units: Option<u64>,
    /// With a state file: `{resumed, complete}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume: Option<Value>,
    /// What the proof cache did, when one was given: `{lookups, hits, misses, stored, hit_rate}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proof_cache: Option<Value>,
    /// Every move with its stable id (`{id, move}`), which `--exclude-move` takes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub move_details: Vec<Value>,
    /// What became of each move the caller excluded (`{id, move, status}`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub excluded_moves: Vec<Value>,
    /// The axes, flags and ranking of the moves, with `--score-weight`, `--max-axis-worsening` or
    /// `--allow-worsening`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub move_ranking: Option<Value>,
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

/// What a minimization must leave alone, and how it judges its moves.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MinimizeRules {
    /// `--pin TABLE[=col1,col2]`: tables kept exactly as given. Their SQL is not read, so their
    /// columns are known only when listed.
    pub pin: Vec<String>,
    /// `--keep-column TABLE=col1,col2`: columns that are never pruned.
    pub keep_columns: Vec<String>,
    /// `--check TABLE`: tables that may go but, while they exist, must stay proved equal on the
    /// columns they keep.
    pub check: Vec<String>,
    /// `--exclude-move`: moves the search must not take, by id or exact text.
    pub exclude_moves: Vec<String>,
    /// `--max-attempts`: a limit on the search in prover checks.
    pub max_attempts: Option<u64>,
    /// `--score-weight`, `--max-axis-worsening` and `--allow-worsening`.
    pub axes: crate::MoveAxes,
    /// `--stats` and `--dry-run-bytes`: the axes of each move then include the bytes the tables
    /// read (`scan_bytes`). The rates are not used.
    pub cost: crate::CostOptions,
    /// `--facts` and `--facts-json`: the unique keys and NOT NULL columns of the source tables
    /// (`unique_keys` and `not_null`, as `prove --facts` takes them). A step may rest on one only
    /// when [`MinimizeLimits::admit`] has `data`.
    pub facts: Option<crate::JsonInput>,
}

/// Limits that make a minimization reproducible, and the opt-in proof cache.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MinimizeLimits {
    /// Units of prover work the search may use. Equal inputs and an equal budget give equal
    /// output.
    pub work_budget: Option<u64>,
    /// A folder to remember proofs in across runs. It is created if missing and is the only place
    /// the command writes; no folder is used unless this is given.
    pub proof_cache: Option<std::path::PathBuf>,
    /// The assumption categories a kept step may rest on (`--admit`, see
    /// [`crate::project_edit_admission`]). The default admits none.
    pub admit: crate::CategorySet,
    /// `--same-tie-breaking`: assume tied rows are broken alike before and after.
    pub same_tie_breaking: bool,
    /// `--congruence` and `--shared-choice`: prove a step by congruence too.
    pub congruence: crate::CongruenceArgs,
    /// `--resume`: a state file (see [`kumosql_refactor::project_reduction::resume`]). The search
    /// continues from it when it exists, and the state it ends in is written back. It holds the
    /// SQL of the tables.
    pub resume: Option<std::path::PathBuf>,
}

/// What a proof cache did, as a report gives it.
pub(crate) fn proof_cache_stats(used: &kumosql_prover::CacheStats) -> Value {
    serde_json::json!({
        "lookups": used.lookups, "hits": used.hits, "misses": used.misses,
        "stored": used.stored, "hit_rate": used.hit_rate(),
    })
}

pub(crate) fn open_proof_cache(
    dir: &Path,
) -> Result<std::sync::Arc<kumosql_prover::ProofCache>, CliError> {
    kumosql_prover::ProofCache::open(crate::proofs::extended_target(dir))
        .map(std::sync::Arc::new)
        .map_err(|_| {
            CliError::new(
                ErrorKind::NotReadable,
                format!("cannot use {} as a proof cache folder", display_name(dir)),
            )
        })
}

fn parse_tables_map(text: &str) -> Result<BTreeMap<String, String>, CliError> {
    check_bounded_text(text, "tables JSON")?;
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text);
    let value: Value = serde_json::from_str(trimmed).map_err(|e| {
        bad_input(format!(
            "tables input must be a JSON object mapping name to SQL (line {}, column {})",
            e.line(),
            e.column()
        ))
    })?;
    let obj = value
        .as_object()
        .ok_or_else(|| bad_input("tables input must be a JSON object mapping name to SQL"))?;
    if obj.is_empty() {
        return Err(bad_input("tables object must not be empty"));
    }
    let mut map = BTreeMap::new();
    for (name, val) in obj {
        let sql = val
            .as_str()
            .ok_or_else(|| bad_input("tables object values must be SQL strings"))?;
        map.insert(name.clone(), sql.to_string());
    }
    Ok(map)
}

/// Dry-run table minimization over a `{name: sql}` JSON map. Never writes files.
#[allow(clippy::too_many_arguments)]
pub fn minimize(
    tables: Option<&Path>,
    tables_json: Option<&str>,
    protect: &[String],
    factor: bool,
    lower_score_only: bool,
    max_seconds: Option<f64>,
    max_steps: Option<usize>,
    timeout_seconds: Option<f64>,
    schema: Option<&Path>,
) -> Result<Envelope<MinimizeOutput>, CliError> {
    minimize_within(
        tables,
        tables_json,
        protect,
        factor,
        lower_score_only,
        max_seconds,
        max_steps,
        timeout_seconds,
        None,
        schema,
    )
}

/// [`minimize`] with a cap on the SQL of one table (`max_sql_bytes`, `--max-sql-bytes`; `None` is
/// the default of [`kumosql_refactor::table_minimizer::MAX_SQL_CHARS`] bytes). The cap in effect is
/// reported as `max_sql_bytes`.
#[allow(clippy::too_many_arguments)]
pub fn minimize_within(
    tables: Option<&Path>,
    tables_json: Option<&str>,
    protect: &[String],
    factor: bool,
    lower_score_only: bool,
    max_seconds: Option<f64>,
    max_steps: Option<usize>,
    timeout_seconds: Option<f64>,
    max_sql_bytes: Option<usize>,
    schema: Option<&Path>,
) -> Result<Envelope<MinimizeOutput>, CliError> {
    minimize_with_schema(
        tables,
        tables_json,
        None,
        protect,
        factor,
        lower_score_only,
        max_seconds.map(FloatArg::from_f64).transpose()?,
        max_steps,
        timeout_seconds.map(FloatArg::from_f64).transpose()?,
        &MinimizeLimits::default(),
        max_sql_bytes,
        &MinimizeRules::default(),
        load_schema(schema)?.as_ref(),
    )
}

/// The cap of `--max-sql-bytes`: a whole number of bytes from 1 to the ceiling.
pub(crate) fn check_max_sql_bytes(requested: Option<usize>) -> Result<Option<usize>, CliError> {
    effective_max_sql_bytes(requested).map_err(|_| {
        bad_args(format!(
            "--max-sql-bytes must be a whole number from 1 to {MAX_SQL_BYTES_CEILING}"
        ))
    })?;
    Ok(requested)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn minimize_with_schema(
    tables: Option<&Path>,
    tables_json: Option<&str>,
    compiled: Option<&Path>,
    protect: &[String],
    factor: bool,
    lower_score_only: bool,
    max_seconds: Option<FloatArg>,
    max_steps: Option<usize>,
    timeout_seconds: Option<FloatArg>,
    limits: &MinimizeLimits,
    max_sql_bytes: Option<usize>,
    rules: &MinimizeRules,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<MinimizeOutput>, CliError> {
    if protect.is_empty() {
        return Err(bad_args("give at least one --protect table"));
    }
    let max_sql_bytes = check_max_sql_bytes(max_sql_bytes)?;
    let map = match (tables, tables_json) {
        (Some(path), None) => parse_tables_map(&read_parity_file(path, "tables file")?)?,
        (None, Some(text)) => parse_tables_map(text)?,
        _ => return Err(bad_args("give exactly one of tables file and JSON text")),
    };
    let timeout = parse_timeout(timeout_seconds, "--timeout-seconds")?;
    let max_secs = match max_seconds {
        Some(v) => {
            let secs = v.get();
            if !secs.is_finite() || secs <= 0.0 || secs > 3600.0 {
                return Err(bad_args(
                    "--max-seconds must be a positive number up to 3600",
                ));
            }
            Some(secs)
        }
        None => None,
    };
    let MinimizeRules {
        pin,
        keep_columns,
        check,
        exclude_moves,
        max_attempts,
        axes,
        cost,
        facts,
    } = rules;
    let mut fixed = BTreeMap::new();
    for spec in pin {
        let (table, columns) = table_columns(spec);
        let columns = (!columns.is_empty()).then_some(columns);
        fixed.insert(given_table(&map, table, "--pin")?, columns);
    }
    let mut kept_columns: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for spec in keep_columns {
        let (table, columns) = table_columns(spec);
        if columns.is_empty() {
            return Err(bad_args("--keep-column expects TABLE=col1,col2"));
        }
        kept_columns
            .entry(given_table(&map, table, "--keep-column")?)
            .or_default()
            .extend(columns);
    }
    let checked = check
        .iter()
        .map(|name| given_table(&map, name, "--check"))
        .collect::<Result<Vec<_>, _>>()?;
    let ranking = if axes.is_empty() && cost.is_empty() {
        None
    } else {
        let config = axes.ranking(cost)?;
        Some(std::sync::Arc::new(config))
    };
    for name in protect {
        given_table(&map, name, "--protect")?;
    }
    let table_pairs: Vec<(String, String)> = map.into_iter().collect();
    // Columns the tables read but do not define: the caller's schema first, then what the
    // compiled graph (when given) resolves for them. Names only, never a key or NOT NULL column.
    let known = match compiled {
        Some(path) => {
            let graph = crate::read_compiled_input(path)?;
            let pipeline = kumosql_pipeline::load_compiled_graph_value(&graph, None)
                .map_err(|_| bad_input("could not read the compiled graph"))?;
            kumosql_refactor::column_origins::known_columns(&pipeline, true)
        }
        None => BTreeMap::new(),
    };
    let (mut sources, column_sources) = kumosql_refactor::column_origins::complete_for_tables(
        &table_pairs,
        &schema_to_sources_map(schema),
        &known,
    );
    state_source_facts(&mut sources, &table_pairs, facts.as_ref())?;
    // every field of each struct is listed: a new one does not compile until it is placed
    let MinimizeLimits {
        work_budget,
        proof_cache,
        admit,
        same_tie_breaking,
        congruence,
        resume,
    } = limits;
    let saved = match resume {
        Some(file) => state_file::load(file).map_err(|e| bad_input(e.0))?,
        None => None,
    };
    let resumed = saved.is_some();
    let crate::CongruenceArgs {
        congruence,
        shared_choice,
    } = *congruence;
    let (admission, admit_execution) = crate::edit_policy(*admit);
    let options = MinimizeOptions {
        sources,
        dialect: None,
        max_seconds: max_secs,
        max_steps,
        work_budget: *work_budget,
        max_attempts: *max_attempts,
        max_sql_bytes,
        resume: saved,
        proof_cache: proof_cache.as_deref().map(open_proof_cache).transpose()?,
        fixed,
        incremental: Vec::new(), // `--pin`, which keeps a table the same way
        checked,
        keep_columns: kept_columns,
        factor,
        lower_score_only,
        timeout,
        progress: None,
        admission,
        congruence,
        shared_choice,
        admit_execution,
        same_tie_breaking: *same_tie_breaking,
        exclude_moves: exclude_moves.clone(),
        ranking,
    };
    let cache_before = options.proof_cache.as_ref().map(|cache| cache.stats());
    let result = minimize_tables(&table_pairs, protect, &options).map_err(|e| {
        bad_input(if e.0 == "the tables read each other in a cycle" {
            "the tables read each other in a cycle"
        } else if resumed {
            "could not minimize the supplied tables; the state file may belong to other tables or options"
        } else {
            "could not minimize the supplied tables"
        })
    })?;
    if let Some(file) = resume {
        state_file::save(file, &result.search)
            .map_err(|e| CliError::new(ErrorKind::NotReadable, e.0))?;
    }
    let proof_cache = options
        .proof_cache
        .as_ref()
        .zip(cache_before)
        .map(|(cache, before)| proof_cache_stats(&cache.stats().since(&before)));
    let json = result.to_json();
    let proofs = json["proofs"]
        .as_object()
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();
    Ok(Envelope::new(
        Command::Minimize,
        MinimizeOutput {
            applied: false,
            tables: result.tables,
            protected: result.protected,
            proofs,
            score: result.score,
            original_score: result.original_score,
            moves: result.moves,
            removed: result.removed,
            changed: result.changed,
            added: result.added,
            tried: result.tried,
            rejected: result.rejected,
            rejected_moves: result.rejected_moves,
            rejections: result.rejections,
            tie_check_sql: result.tie_check_sql,
            max_sql_bytes: result.max_sql_bytes,
            column_sources: column_sources.to_json(),
            stopped: result.stopped,
            seconds: json["seconds"].as_f64().unwrap_or(result.seconds),
            timed_out_proofs: result.timed_out_proofs,
            complexity_unscored_tables: result.unscored,
            evidence: json["evidence"].as_str().unwrap_or_default().to_string(),
            work_budget: limits.work_budget,
            work_units: limits.work_budget.map(|_| result.work_units),
            resume: resume.as_ref().map(
                |_| serde_json::json!({"resumed": resumed, "complete": result.search.complete()}),
            ),
            proof_cache,
            move_details: result.move_ids,
            excluded_moves: result.excluded_moves,
            move_ranking: result.ranking.map(|r| r.json),
        },
    ))
}

/// Checks that every table a flag names is one of the given tables, and spells it as they do.
fn given_table(map: &BTreeMap<String, String>, name: &str, flag: &str) -> Result<String, CliError> {
    let wanted = name.trim().replace('`', "");
    map.keys()
        .find(|key| key.replace('`', "") == wanted)
        .cloned()
        .ok_or_else(|| {
            bad_args(format!(
                "{flag} names a table that is not one of the tables"
            ))
        })
}

/// `TABLE=col1,col2`, or `TABLE` alone when the columns are optional.
fn table_columns(spec: &str) -> (&str, Vec<String>) {
    let (table, columns) = spec.split_once('=').unwrap_or((spec, ""));
    let columns = columns
        .split(',')
        .map(|c| c.trim().trim_matches('`').to_string())
        .filter(|c| !c.is_empty())
        .collect();
    (table, columns)
}

// ================================================================================ 16. reduce

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReduceOutput {
    pub applied: bool,
    pub keep: Vec<String>,
    pub verified: bool,
    pub verdict: String,
    pub checks: Vec<Value>,
    pub assumptions: Vec<String>,
    pub diagnostics: Vec<String>,
    pub score: Value,
    pub actions: Value,
    pub removed: Vec<Value>,
    pub changed: Vec<String>,
    pub added: Vec<Value>,
    pub fixed: Vec<Value>,
    pub dropped_assertions: Vec<Value>,
    /// Every assertion that stays and the dependency that keeps it: `{model, path, kind, kept_by,
    /// handling}`.
    pub retained_assertions: Vec<Value>,
    /// `guarding` (an assertion goes only when it guards nothing a kept action reads) or `strict`.
    pub assertion_mode: String,
    /// What became of each check of the inline `assertions` of a table the reduction removed:
    /// `{model, path, check, status, target, why, reproved}`. `status` is `subsumed` (a table
    /// that stays is proved to return the same rows on the columns the check reads and already
    /// states it) or `migrated` (`target.kind` `config`: written into such a table's config;
    /// `standalone`: written as a new assertion file over the removed table's own query).
    pub migrated_assertions: Vec<Value>,
    /// Whether `--migrate-assertions` was in effect.
    pub migrate_assertions: bool,
    /// The declared keys and NOT NULL columns a proof may rest on, the assertion or declaration
    /// that supplies each, and the kept outputs whose proofs may use it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fact_dependencies: Vec<Value>,
    /// `unconditional`, `scoped`, `conditional` (the proofs rest on a declared fact or an
    /// assertion assumed to pass, listed in `fact_dependencies` and `assumptions`) or
    /// `unresolved`.
    pub proof_outcome: String,
    /// What the run let proofs rest on: `{assume_assertions, authorized_facts,
    /// accept_error_scope, assumed, withheld: [{fact, reason}], check_sql}`.
    pub fact_admission: Value,
    pub moves: Vec<String>,
    pub rejected_moves: Vec<Value>,
    pub tried: usize,
    pub rejected: usize,
    /// Every rejected move by reason code, over all moves the search checked (`rejected_moves`
    /// keeps a few examples with their text): `{total, by_reason: [{code, count}]}`, most frequent
    /// first, then by code.
    pub rejections: Rejections,
    /// Rewrites were rejected because rows can tie: one read-only query per tie-dependent window
    /// of the tables read, counting the groups of rows that tie (see `--same-tie-breaking`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tie_check_sql: Vec<String>,
    /// Changes that are not proven and not in the patch, each `{moves, unproved, files, diff,
    /// checks}`: the files apply on top of the patch, and each check returns zero `violations`
    /// when that output keeps its rows.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unproven: Vec<Value>,
    /// The cap on one table's SQL the rewrite search and the final proof ran under, in bytes
    /// (`--max-sql-bytes`; 200000 unless set).
    pub max_sql_bytes: usize,
    /// How many tables the search read without rewriting had their columns `declared` (by
    /// `--schema`), taken from the compiled graph, `inferred` from the project's SQL, or are
    /// `unknown`. Compiled and inferred lists are names only: never a key or NOT NULL column.
    pub column_sources: Value,
    pub files: Vec<Value>,
    pub changed_files: Vec<String>,
    pub diff: String,
    pub stopped: String,
    pub seconds: f64,
    pub notes: Vec<String>,
    pub evidence: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timed_out: Option<bool>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// files.
    pub resolution: InputResolution,
    /// Every generated file of the project and whether the patch edits it (see
    /// [`kumosql_pipeline::generated_files`]); left out when no file is marked.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub generated: Vec<Value>,
    /// The keep-set used: `{explicit, auto_roots: {no_readers, usage_exports, protected}}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_set: Option<Value>,
    /// Roots kept only because a usage export or protected pattern names them, and the ones the
    /// caller allowed to go: `{refused, allowed}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_refusals: Option<Value>,
    /// Every deletion and fold, grouped by reason, each with its evidence.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub deletion_groups: Vec<Value>,
    /// The usage exports' references and the tables that matched no action.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage_exports: Option<Value>,
    /// Planned only: nothing was proved and no patch is offered.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub preview: bool,
    /// The deterministic work budget the search ran under, when one was given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work_budget: Option<u64>,
    /// Units of prover work the search used, when a budget was given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work_units: Option<u64>,
    /// The limit on prover checks the search ran under, when one was given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt_budget: Option<u64>,
    /// With a state file: `{resumed, complete}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume: Option<Value>,
    /// What the proof cache did, when one was given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proof_cache: Option<Value>,
    /// Every move with its stable id (`{id, move}`), in the order taken. Pass an id to
    /// `--exclude-move` to leave the move out.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub move_details: Vec<Value>,
    /// What became of each excluded move: `{id, move, status}`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub excluded_moves: Vec<Value>,
    /// The actions pinned with `--pin`, as project keys.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pinned: Vec<String>,
    /// Axes, flags, rank and score of each move, the moves refused for their axes and the project
    /// totals (see the reduce chapter of the CLI guide). Absent when the search did not run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub move_ranking: Option<Value>,
    /// The readers rewritten onto a canonical table under a stand-in contract (`--stand-ins`
    /// with `--admit data`), each with the `data` assumption it rests on.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stand_in_rewrites: Vec<Value>,
    /// The stand-in rewrites refused or left unverified, each with a typed code, a reason and
    /// the contract's read-only check SQL.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stand_in_checks: Vec<Value>,
}

/// Limits that make a reduction reproducible, and the opt-in proof cache.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReduceLimits {
    /// Units of prover work the rewrite search may use (see
    /// [`kumosql_refactor::table_minimizer::MinimizeOptions::work_budget`]). Equal inputs and an
    /// equal budget give equal output.
    pub work_budget: Option<u64>,
    /// A limit on the rewrite search in prover checks over the whole search, a resumed run
    /// included (see [`kumosql_refactor::project_reduction::ReduceOptions::max_attempts`]).
    pub max_attempts: Option<u64>,
    /// The most bytes of SQL one table may reach in the rewrite search and the final proof (see
    /// [`kumosql_refactor::table_minimizer::MinimizeOptions::max_sql_bytes`]); from 1 to
    /// [`kumosql_refactor::table_minimizer::MAX_SQL_BYTES_CEILING`]. `None` is the default,
    /// [`kumosql_refactor::table_minimizer::MAX_SQL_CHARS`]. The value in effect is reported as
    /// `max_sql_bytes`.
    pub max_sql_bytes: Option<usize>,
    /// A state file: the search continues from it when it exists and writes its final state to
    /// it (see [`kumosql_refactor::project_reduction::resume`]). It holds the SQL the search
    /// reached. No file is read or written unless this is given.
    pub resume: Option<std::path::PathBuf>,
    /// A folder to remember proofs in across runs. It is created if missing and is, with the
    /// state file above, the only place a reduction writes; no folder is used unless this is
    /// given.
    pub proof_cache: Option<std::path::PathBuf>,
    /// Allow edits to generated files (see [`kumosql_pipeline::generated_files`]). Without it a
    /// file whose header marks it as generated is left as written.
    pub include_generated: bool,
    /// Usage exports, protected patterns, a saved keep-set, overrides and the preview switch.
    pub keep_args: crate::ReduceKeepArgs,
    /// What the proofs may rest on: by default, the enabled assertions of the project assumed to
    /// pass (see [`crate::RefactorAdmission`]).
    pub admission: crate::RefactorAdmission,
}

/// Dry-run project reduction proposal. Never calls `apply()` and never writes files.
///
/// `keep` may be empty when [`ReduceLimits::keep_args`] gives other keep roots: a keep file,
/// usage exports or protected patterns (see [`crate::ReduceKeepArgs::has_keep_roots`]). With no
/// root at all the call fails with a `bad_arguments` error.
#[allow(clippy::too_many_arguments)]
pub fn reduce(
    project_dir: &Path,
    keep: &[String],
    keep_assertions: bool,
    strict: bool,
    no_rewrite: bool,
    no_factor: bool,
    new_table_type: &str,
    max_seconds: Option<f64>,
    timeout_seconds: Option<f64>,
    schema: Option<&Path>,
) -> Result<Envelope<ReduceOutput>, CliError> {
    reduce_within(
        project_dir,
        keep,
        keep_assertions,
        strict,
        no_rewrite,
        no_factor,
        new_table_type,
        max_seconds,
        timeout_seconds,
        &ReduceLimits::default(),
        schema,
    )
}

/// [`reduce`] with a work budget and a proof cache (see [`ReduceLimits`]).
#[allow(clippy::too_many_arguments)]
pub fn reduce_within(
    project_dir: &Path,
    keep: &[String],
    keep_assertions: bool,
    strict: bool,
    no_rewrite: bool,
    no_factor: bool,
    new_table_type: &str,
    max_seconds: Option<f64>,
    timeout_seconds: Option<f64>,
    limits: &ReduceLimits,
    schema: Option<&Path>,
) -> Result<Envelope<ReduceOutput>, CliError> {
    reduce_with_schema(
        project_dir,
        None,
        keep,
        keep_assertions,
        strict,
        no_rewrite,
        no_factor,
        new_table_type,
        max_seconds.map(FloatArg::from_f64).transpose()?,
        timeout_seconds.map(FloatArg::from_f64).transpose()?,
        limits,
        load_schema(schema)?.as_ref(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn reduce_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    keep: &[String],
    keep_assertions: bool,
    strict: bool,
    no_rewrite: bool,
    no_factor: bool,
    new_table_type: &str,
    max_seconds: Option<FloatArg>,
    timeout_seconds: Option<FloatArg>,
    limits: &ReduceLimits,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<ReduceOutput>, CliError> {
    if !project_dir.is_dir() {
        crate::require_dir(project_dir, "project folder")?;
    }
    if keep.is_empty() && !limits.keep_args.has_keep_roots() {
        return Err(bad_args(crate::reduce_keep::NO_KEEP_ROOTS));
    }
    if !matches!(new_table_type, "view" | "table") {
        return Err(bad_args("--new-table-type must be 'view' or 'table'"));
    }
    let timeout = parse_timeout(timeout_seconds, "--timeout-seconds")?;
    let max_secs = match max_seconds {
        Some(v) => {
            let secs = v.get();
            if !secs.is_finite() || secs <= 0.0 || secs > 3600.0 {
                return Err(bad_args(
                    "--max-seconds must be a positive number up to 3600",
                ));
            }
            secs
        }
        None => 300.0,
    };
    // every field of each struct is listed: a new one does not compile until it is placed
    let ReduceLimits {
        work_budget,
        max_attempts,
        max_sql_bytes,
        resume,
        proof_cache,
        include_generated,
        keep_args,
        admission,
    } = limits;
    let crate::ReduceKeepArgs {
        usage: _, // `policy`
        keep_file: _,
        allow_delete: _,
        protect_schemas: _,
        protect_names: _,
        preview: _,
        strict_assertions,
        migrate_assertions,
        exclude_moves,
        pin,
        score_weights: _, // `ranking`
        max_axis_worsening: _,
        allow_worsening: _,
        cost: _,
        admit,
        same_tie_breaking,
        congruence,
        stand_ins: _, // `stand_in_contracts`
        logical_tables: _,
    } = keep_args;
    let crate::CongruenceArgs {
        congruence,
        shared_choice,
    } = *congruence;
    let crate::refactor_admission::ResolvedAdmission {
        assume,
        policy,
        execution,
        check_sql,
        withheld,
        contracts: _,
    } = admission.resolve_with(Some(*admit))?;
    let options = ReduceOptions {
        keep_assertions,
        assertions: if *strict_assertions {
            kumosql_refactor::project_reduction::AssertionMode::Strict
        } else {
            kumosql_refactor::project_reduction::AssertionMode::Guarding
        },
        migrate_assertions: *migrate_assertions,
        strict,
        rewrite: !no_rewrite,
        factor: !no_factor,
        new_table_type: new_table_type.to_string(),
        source_columns: schema_to_sources_map(schema),
        max_seconds: max_secs,
        work_budget: *work_budget,
        max_attempts: *max_attempts,
        max_sql_bytes: check_max_sql_bytes(*max_sql_bytes)?,
        resume: resume.clone(),
        proof_cache: proof_cache.as_deref().map(open_proof_cache).transpose()?,
        timeout,
        progress: None,
        admission: policy,
        admit_execution: execution,
        same_tie_breaking: *same_tie_breaking,
        congruence,
        shared_choice,
        assume_assertions: assume,
        withheld_facts: withheld,
        fact_check_sql: check_sql,
        compiled_graph: compiled.map(crate::read_compiled_input).transpose()?,
        head_compiled_graph: None,
        include_generated: *include_generated,
        generated_marker: crate::project_scan::configured_generated_marker(),
        generated_header_lines: crate::project_scan::configured_generated_header_lines(),
        keep_policy: keep_args.policy()?,
        exclude_moves: exclude_moves.clone(),
        pin: pin.clone(),
        ranking: keep_args.ranking()?,
        stand_ins: keep_args.stand_in_contracts()?,
        // `reduce` keeps its per-search budget (`max_seconds`); no overall deadline
        deadline: None,
    };
    // Dry-run only: never invoke `reduction.apply(...)`.
    let reduction = reduce_project(project_dir, keep, &options).map_err(|e| {
        if e.0 == kumosql_refactor::project_reduction::keep_set::EMPTY_KEEP_SET {
            bad_args(kumosql_refactor::project_reduction::keep_set::EMPTY_KEEP_SET)
        } else {
            crate::stack::input_error(e, "build a reduction proposal")
        }
    })?;
    let mut json = reduction.to_json();
    let timed_out = json.get("timed_out").and_then(Value::as_bool);
    Ok(Envelope::new(
        Command::Reduce,
        ReduceOutput {
            applied: false,
            keep: reduction.keep,
            verified: reduction.verified,
            verdict: json["verdict"].as_str().unwrap_or("unknown").to_string(),
            checks: json["checks"].as_array().cloned().unwrap_or_default(),
            assumptions: serde_json::from_value(json["assumptions"].take()).unwrap_or_default(),
            diagnostics: serde_json::from_value(json["diagnostics"].take()).unwrap_or_default(),
            score: json["score"].take(),
            actions: json["actions"].take(),
            removed: json["removed"].as_array().cloned().unwrap_or_default(),
            changed: reduction.changed,
            added: json["added"].as_array().cloned().unwrap_or_default(),
            fixed: json["fixed"].as_array().cloned().unwrap_or_default(),
            dropped_assertions: json["dropped_assertions"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
            retained_assertions: json["retained_assertions"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
            assertion_mode: json["assertion_mode"]
                .as_str()
                .unwrap_or("guarding")
                .to_string(),
            migrated_assertions: json["migrated_assertions"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
            migrate_assertions: reduction.migrate_assertions,
            fact_dependencies: json["fact_dependencies"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
            proof_outcome: json["proof_outcome"]
                .as_str()
                .unwrap_or("unresolved")
                .to_string(),
            fact_admission: json["fact_admission"].take(),
            moves: reduction.moves,
            rejected_moves: json["rejected_moves"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
            tried: reduction.tried,
            rejected: reduction.rejected,
            rejections: reduction.rejections,
            tie_check_sql: reduction.tie_check_sql,
            unproven: reduction.unproven,
            max_sql_bytes: reduction.max_sql_bytes,
            column_sources: json["column_sources"].take(),
            files: json["files"].as_array().cloned().unwrap_or_default(),
            changed_files: serde_json::from_value(json["changed_files"].take()).unwrap_or_default(),
            diff: json["diff"].as_str().unwrap_or_default().to_string(),
            stopped: reduction.stopped,
            seconds: json["seconds"].as_f64().unwrap_or(reduction.seconds),
            notes: reduction.notes,
            evidence: json["evidence"].as_str().unwrap_or_default().to_string(),
            timed_out,
            work_budget: json["work_budget"].as_u64(),
            work_units: json["work_units"].as_u64(),
            attempt_budget: json["attempt_budget"].as_u64(),
            resume: json.get_mut("resume").map(Value::take),
            proof_cache: json.get_mut("proof_cache").map(Value::take),
            resolution: reduction.resolution,
            generated: reduction.generated,
            keep_set: json.get_mut("keep_set").map(Value::take),
            keep_refusals: json.get_mut("keep_refusals").map(Value::take),
            deletion_groups: json["deletion_groups"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
            usage_exports: json.get_mut("usage_exports").map(Value::take),
            preview: json["preview"].as_bool().unwrap_or(false),
            move_details: json["move_details"].as_array().cloned().unwrap_or_default(),
            excluded_moves: json["excluded_moves"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
            pinned: reduction.pinned,
            move_ranking: json.get_mut("move_ranking").map(Value::take),
            stand_in_rewrites: reduction.stand_in_rewrites,
            stand_in_checks: reduction.stand_in_checks,
        },
    ))
}

// ================================================================================ 17. advisor

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AdvisorOutput {
    pub materialization: Value,
    pub incremental_fit: Value,
    /// Advice from the project alone (evidence basis `static`): present with or without job
    /// history, never from telemetry.
    pub static_advice: Value,
    pub jobs_loaded: usize,
    pub unread: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// SQLX, SQL or JavaScript files.
    pub resolution: InputResolution,
    /// Production schedules of `--workflows` that could not be used in full.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unresolved_schedules: Vec<crate::UnresolvedSchedule>,
}

/// Offline materialization, incremental-fit, and cost advice over a Dataform project.
#[allow(clippy::too_many_arguments)]
pub fn advisor(
    project_dir: &Path,
    jobs: Option<&Path>,
    sizes: Option<&Path>,
    refresh_per_day: Option<f64>,
    days: Option<f64>,
    budget_bytes: Option<f64>,
    limit: Option<usize>,
    schema: Option<&Path>,
) -> Result<Envelope<AdvisorOutput>, CliError> {
    advisor_with_schema(
        project_dir,
        None,
        jobs.map(crate::JobHistory::from).as_ref(),
        sizes,
        refresh_per_day.map(FloatArg::from_f64).transpose()?,
        days.map(FloatArg::from_f64).transpose()?,
        budget_bytes.map(FloatArg::from_f64).transpose()?,
        limit,
        &StaticAdviceLimits::default(),
        &AdvisorInputs::default(),
        load_schema(schema)?.as_ref(),
    )
}

/// The limits of the advice `advisor` gives from the project alone (`static_advice`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StaticAdviceLimits {
    /// `--min-readers`: how many readers a view needs before it is suggested as a table.
    pub min_readers: Option<usize>,
    /// `--max-per-kind`: how many findings of each kind are listed; the summary counts them all.
    pub max_per_kind: Option<usize>,
}

impl StaticAdviceLimits {
    fn options(&self) -> StaticOptions {
        let Self {
            min_readers,
            max_per_kind,
        } = self;
        let default = StaticOptions::default();
        StaticOptions {
            min_readers: min_readers.unwrap_or(default.min_readers),
            max_per_kind: max_per_kind.unwrap_or(default.max_per_kind),
        }
    }
}

/// The bytes of each sized table by the last part of its name, which is how the incremental-fit
/// advice names a table. A part that two sized tables share names neither.
fn bytes_by_last_name(sizes: &BTreeMap<String, TableSize>) -> BTreeMap<String, f64> {
    let mut found: BTreeMap<String, Option<f64>> = BTreeMap::new();
    for (name, size) in sizes {
        let last = name.rsplit('.').next().unwrap_or(name).to_lowercase();
        found
            .entry(last)
            .and_modify(|bytes| *bytes = None)
            .or_insert(size.bytes);
    }
    found
        .into_iter()
        .filter_map(|(name, bytes)| Some((name, bytes?)))
        .collect()
}

/// What [`advisor`] may know beside the project and its job history.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AdvisorInputs {
    pub pricing: crate::PricingArgs,
    /// The production schedules: tables that the same ones refresh are judged as refreshed
    /// together.
    pub schedules: Option<crate::ScheduleFiles>,
    /// The share of a table's partitions with new or changed rows per run, for the cost of an
    /// incremental build (default: one day of a year).
    pub changed_fraction: Option<FloatArg>,
    /// `--late-spread`: how many partitions of the table one changed parent partition touches,
    /// when the two are partitioned by different columns (default 2).
    pub late_spread: Option<FloatArg>,
    /// `--key-span`: how many partitions hold the old and the new rows of the changed keys, for a
    /// build by key (default 3).
    pub key_span: Option<FloatArg>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn advisor_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    jobs: Option<&crate::JobHistory>,
    sizes: Option<&Path>,
    refresh_per_day: Option<FloatArg>,
    days: Option<FloatArg>,
    budget_bytes: Option<FloatArg>,
    limit: Option<usize>,
    static_limits: &StaticAdviceLimits,
    inputs: &AdvisorInputs,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<AdvisorOutput>, CliError> {
    let pricing = inputs.pricing.pricing()?;
    if sizes.is_none()
        && (inputs.changed_fraction.is_some()
            || inputs.late_spread.is_some()
            || inputs.key_span.is_some())
    {
        return Err(bad_args(
            "--changed-fraction, --late-spread and --key-span need --sizes",
        ));
    }
    if jobs.is_none() && (refresh_per_day.is_some() || budget_bytes.is_some()) {
        return Err(bad_args(
            "--refresh-per-day and --budget-bytes need --jobs: only a job history gives candidates",
        ));
    }
    let defaults = CostAssumptions::default();
    let given = |value: Option<FloatArg>, default: f64| value.map_or(default, FloatArg::get);
    let assumptions = CostAssumptions::new(
        given(inputs.changed_fraction, defaults.changed_fraction),
        given(inputs.late_spread, defaults.late_spread),
        given(inputs.key_span, defaults.key_span),
    )
    .map_err(|_| {
        bad_args(
            "--changed-fraction must be above 0 and at most 1, and --late-spread and --key-span not below 0",
        )
    })?;
    let pipeline = load_project_with(project_dir, schema, compiled)?;
    let loaded_jobs = match jobs {
        Some(jobs) => jobs_from_records(&jobs.records()?),
        None => Vec::new(),
    };
    let loaded_sizes = read_sizes(sizes)?;
    let table_bytes = (!loaded_sizes.is_empty()).then(|| bytes_by_last_name(&loaded_sizes));
    let defaults = MaterializationOptions::default();
    let (schedules, unresolved_schedules) = match &inputs.schedules {
        Some(files) => {
            let read = crate::dataform_files::schedule_names(&pipeline, files)?;
            (read.by_table, read.unresolved)
        }
        None => Default::default(),
    };
    let mat_options = MaterializationOptions {
        sizes: loaded_sizes,
        refresh_per_day: refresh_per_day.map(FloatArg::get),
        days: days.map(FloatArg::get),
        budget_bytes: budget_bytes.map(FloatArg::get),
        pricing,
        schedules,
        exact_limit: defaults.exact_limit,
    };
    let mat_advice = advise(&pipeline, &loaded_jobs, &mat_options);
    let fit_schema = schema.map(|sf| {
        sf.tables
            .iter()
            .map(|(table, fields)| {
                (
                    table.clone(),
                    fields
                        .iter()
                        .map(|f| (f.name.clone(), f.field_type.clone().unwrap_or_default()))
                        .collect(),
                )
            })
            .collect()
    });
    let fit_options = IncrementalFitOptions {
        source_schema: fit_schema,
        table_bytes,
        limit,
        assumptions,
    };
    let fit_advice = advise_incremental_fit(&pipeline, &fit_options);
    let static_advice = advise_static(&pipeline, &static_limits.options());
    Ok(Envelope::new(
        Command::Advisor,
        AdvisorOutput {
            materialization: mat_advice.to_json(),
            incremental_fit: incremental_fit_report_json(&fit_advice),
            static_advice: static_advice.to_json(),
            jobs_loaded: loaded_jobs.len(),
            unread: read_gaps(&pipeline),
            resolution: pipeline.input_resolution(),
            unresolved_schedules,
        },
    ))
}

// ================================================================== metric-definition

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MetricDefinitionOutput {
    pub definitions: Vec<MetricDefinition>,
    /// With `--branches`: the column as each branch of the `UNION` it comes from computes it, in
    /// written order. One entry, the same as in `definitions`, when it comes from no `UNION`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branches: Option<Vec<MetricDefinition>>,
    pub unread: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// files.
    pub resolution: InputResolution,
}

/// The metric definition of one output column, of every column of one model, or of every column
/// of every model of a Dataform project.
pub fn metric_definition(
    project_dir: &Path,
    model: Option<&str>,
    column: Option<&str>,
    assume_grain: &[String],
    schema: Option<&Path>,
) -> Result<Envelope<MetricDefinitionOutput>, CliError> {
    metric_definition_with_schema(
        project_dir,
        None,
        model,
        column,
        false,
        assume_grain,
        load_schema(schema)?.as_ref(),
    )
}

pub(crate) fn metric_definition_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    model: Option<&str>,
    column: Option<&str>,
    branches: bool,
    assume_grain: &[String],
    schema: Option<&SchemaFile>,
) -> Result<Envelope<MetricDefinitionOutput>, CliError> {
    if column.is_some() && model.is_none() {
        return Err(bad_args("--column needs --model"));
    }
    if branches && column.is_none() {
        return Err(bad_args("--branches needs --model and --column"));
    }
    let pipeline = load_project_and_views(project_dir, schema, compiled)?;
    let (_, declared) = collect_project_grains(project_dir, &pipeline, assume_grain, None)?;
    let options = MetricDefinitionOptions {
        declared_grains: declared,
    };
    let mut by_branch = None;
    let definitions = match (model, column) {
        (None, _) => metric_definitions(&pipeline, &options),
        (Some(model), None) => {
            if pipeline
                .resolve(model)
                .is_none_or(|k| !pipeline.models.contains_key(&k))
            {
                return Err(bad_args("the project has no model with that name"));
            }
            model_metric_definitions(&pipeline, model, &options)
        }
        (Some(model), Some(column)) => {
            let Some(key) = pipeline
                .resolve(model)
                .filter(|k| pipeline.models.contains_key(k))
            else {
                return Err(bad_args("the project has no model with that name"));
            };
            let Some(written) = pipeline
                .output_columns(&key)
                .into_iter()
                .find(|c| c.eq_ignore_ascii_case(column))
            else {
                return Err(bad_args("the model has no output column with that name"));
            };
            if branches {
                let found = union_branch_metric_definitions(&pipeline, &key, &written, &options);
                by_branch = Some(pipeline.restore_masked(found));
            }
            vec![metric_definition_of(&pipeline, &key, &written, &options)]
        }
    };
    Ok(Envelope::new(
        Command::MetricDefinition,
        MetricDefinitionOutput {
            definitions: pipeline.restore_masked(definitions),
            branches: by_branch,
            unread: read_gaps(&pipeline),
            resolution: pipeline.input_resolution(),
        },
    ))
}

fn metric_definition_of(
    pipeline: &Pipeline,
    key: &str,
    column: &str,
    options: &MetricDefinitionOptions,
) -> MetricDefinition {
    kumosql_analysis::metrics::metric_definition(pipeline, key, column, options)
}

// ================================================================== metric-diff

/// The body of a `kumosql/metric-diff/v1` document: the diff and what could not be read of the
/// project.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MetricDiffOutput {
    #[serde(flatten)]
    pub diff: MetricDiff,
    pub unread: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// SQLX, SQL or JavaScript files.
    pub resolution: InputResolution,
}

/// How two output columns of a Dataform project differ as metrics. `left` and `right` are
/// `model.column` (the model by name or key).
pub fn metric_diff(
    project_dir: &Path,
    left: &str,
    right: &str,
    assume_grain: &[String],
    schema: Option<&Path>,
) -> Result<Envelope<MetricDiffOutput>, CliError> {
    metric_diff_with_schema(
        project_dir,
        None,
        left,
        right,
        assume_grain,
        &MetricColumnFacts::default(),
        load_schema(schema)?.as_ref(),
    )
}

/// The model key and the column as the model writes it, from `model.column`. The column is what
/// follows the last dot.
fn metric_column(
    pipeline: &Pipeline,
    flag: &str,
    spec: &str,
) -> Result<(String, String), CliError> {
    let Some((model, column)) = spec.rsplit_once('.') else {
        return Err(bad_args(format!("{flag} must be MODEL.COLUMN")));
    };
    let Some(key) = pipeline
        .resolve(model)
        .filter(|k| pipeline.models.contains_key(k))
    else {
        return Err(bad_args(format!(
            "the project has no model with that name ({flag})"
        )));
    };
    let Some(written) = pipeline
        .output_columns(&key)
        .into_iter()
        .find(|c| c.eq_ignore_ascii_case(column))
    else {
        return Err(bad_args(format!(
            "the model has no output column with that name ({flag})"
        )));
    };
    Ok((key, written))
}

/// What `metric-diff` may assume about source columns, each written as `project.schema.table.column`.
/// The default assumes nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetricColumnFacts {
    /// `--not-null`: columns that are never `NULL`.
    pub not_null: Vec<String>,
    /// `--integer`: columns that hold whole numbers (`INT64`).
    pub integer: Vec<String>,
    /// `--exact`: columns of an exact numeric type (`INT64`, `NUMERIC`, `BIGNUMERIC`).
    pub exact: Vec<String>,
}

impl MetricColumnFacts {
    fn options(&self) -> MetricDiffOptions {
        let Self {
            not_null,
            integer,
            exact,
        } = self;
        let set = |columns: &[String]| -> BTreeSet<String> {
            columns.iter().map(|c| c.trim().replace('`', "")).collect()
        };
        MetricDiffOptions {
            not_null: set(not_null),
            integer: set(integer),
            exact: set(exact),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn metric_diff_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    left: &str,
    right: &str,
    assume_grain: &[String],
    facts: &MetricColumnFacts,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<MetricDiffOutput>, CliError> {
    let pipeline = load_project_and_views(project_dir, schema, compiled)?;
    let (_, declared) = collect_project_grains(project_dir, &pipeline, assume_grain, None)?;
    let options = MetricDefinitionOptions {
        declared_grains: declared,
    };
    let (left_key, left_column) = metric_column(&pipeline, "--left", left)?;
    let (right_key, right_column) = metric_column(&pipeline, "--right", right)?;
    let a = metric_definition_of(&pipeline, &left_key, &left_column, &options);
    let b = metric_definition_of(&pipeline, &right_key, &right_column, &options);
    Ok(Envelope::new(
        Command::MetricDiff,
        MetricDiffOutput {
            diff: pipeline.restore_masked(diff_metrics_with(&a, &b, &facts.options())),
            unread: read_gaps(&pipeline),
            resolution: pipeline.input_resolution(),
        },
    ))
}

// ================================================================== metric-candidates

/// What `metric-candidates` was asked, before the config file is applied.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MetricCandidateParams {
    /// Model globs.
    pub select: Vec<String>,
    pub tags: Vec<String>,
    pub folders: Vec<String>,
    pub candidate_threshold: Option<f64>,
    pub split_threshold: Option<f64>,
    /// `word=expansion`.
    pub abbreviations: Vec<String>,
    pub compare_within_model: bool,
    pub assume_grain: Vec<String>,
    /// The `metrics` section of the config file, if one was used.
    pub config: Option<crate::MetricsConfig>,
    /// Workbook files (`.twb`, `.twbx`) or folders of them whose calculated fields are compared
    /// with the warehouse columns. Read from files only.
    pub assets: Vec<PathBuf>,
    /// Folders of `.malloy` files whose measures are compared with the warehouse columns too.
    pub malloy: Vec<PathBuf>,
    /// Usage exports: a reader outside the project that names a column counts among its readers.
    pub usage: Vec<PathBuf>,
}

/// The outside readers of `--usage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MetricUsageSection {
    /// How many outside readers name a metric of the project.
    pub consumers: usize,
    /// How many metrics they name.
    pub metrics: usize,
    /// How many reads of a table with a metric do not say which columns they use. They count for
    /// no metric.
    pub reads_without_columns: usize,
}

/// Count each outside reader that names a metric's column among the metric's readers.
fn add_usage_readers(
    paths: &[PathBuf],
    inputs: &mut [MetricCandidateInput],
) -> Result<Option<MetricUsageSection>, CliError> {
    let Some(usage) = crate::load_usage_opt(paths)? else {
        return Ok(None);
    };
    let mut section = MetricUsageSection {
        consumers: 0,
        metrics: 0,
        reads_without_columns: 0,
    };
    let (mut named, mut asked) = (BTreeSet::new(), BTreeSet::new());
    for input in inputs {
        let MetricId::Column { model, column } = &input.id else {
            continue;
        };
        let column = column.to_lowercase();
        let first = asked.insert(model.clone());
        let mut found = BTreeSet::new();
        for reader in usage.readers_of(model) {
            match &reader.read.columns {
                Some(columns) if columns.contains(&column) || columns.contains("*") => {
                    let consumer = reader.consumer;
                    found.insert(format!("{}:{}", consumer.kind, consumer.name));
                }
                Some(_) => {}
                None if first => section.reads_without_columns += 1,
                None => {}
            }
        }
        if !found.is_empty() {
            section.metrics += 1;
            input.consumers.extend(found.iter().cloned());
            input.consumers.sort();
            input.consumers.dedup();
            named.extend(found);
        }
    }
    section.consumers = named.len();
    Ok(Some(section))
}

/// The Malloy measures of `--malloy`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MalloySection {
    /// How many files were read.
    pub files: usize,
    /// How many measures took part.
    pub measures: usize,
    /// Files and fields that could not be read.
    pub not_read: Vec<MalloyUnknown>,
}

/// Add the measures of every `.malloy` file under `folders` to the metrics to compare.
fn add_malloy_measures(
    pipeline: &Pipeline,
    folders: &[PathBuf],
    inputs: &mut Vec<MetricCandidateInput>,
) -> Result<Option<MalloySection>, CliError> {
    if folders.is_empty() {
        return Ok(None);
    }
    let ignore = crate::project_scan::configured_malloy_ignore();
    let mut section = MalloySection {
        files: 0,
        measures: 0,
        not_read: Vec::new(),
    };
    for folder in folders {
        require_dir(folder, "Malloy folder")?;
        let mut model = read_malloy_dir_ignoring(folder, &ignore);
        if folders.len() > 1 {
            // a file is named by its path in its folder, which two folders can share
            let name = display_name(folder);
            let sources = model.sources.iter_mut().map(|s| &mut s.file);
            for file in sources.chain(model.unknown.iter_mut().map(|u| &mut u.file)) {
                *file = format!("{name}/{file}");
            }
        }
        section.files += model.files.len();
        section.not_read.append(&mut model.unknown);
        let measures = lower_malloy_model_measures(&model, Some(pipeline), "malloy");
        section.measures += measures.len();
        inputs.extend(measures.into_iter().map(MalloyMetric::into_candidate_input));
    }
    Ok(Some(section))
}

/// The settings a run used, after flags, the config file and the defaults were combined.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MetricCandidateSettings {
    pub candidate_threshold: f64,
    pub split_threshold: f64,
    /// The abbreviations added to the built-in list.
    pub abbreviations: BTreeMap<String, String>,
    pub selection: MetricSelection,
    pub compare_within_model: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MetricCandidatesOutput {
    pub settings: MetricCandidateSettings,
    #[serde(flatten)]
    pub candidates: MetricCandidates,
    /// What was read of the workbooks, when `assets` were given.
    #[serde(flatten)]
    pub bi: Option<BiSection>,
    /// What was read of the Malloy folders, when `malloy` was given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub malloy: Option<MalloySection>,
    /// The readers outside the project, when `usage` was given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<MetricUsageSection>,
    pub unread: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// SQLX, SQL or JavaScript files.
    pub resolution: InputResolution,
}

/// A BI field as one side of a comparison: where it is written.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BiFieldLocation {
    /// The workbook file, project-relative.
    pub asset: String,
    pub data_source: String,
    /// The internal name of the field.
    pub field: String,
    /// The caption people see.
    pub caption: String,
    /// The sheets and dashboards that use the field.
    pub sheets: Vec<String>,
    pub dashboards: Vec<String>,
    pub line: Option<u32>,
}

/// How two members of a cluster differ, for every pair that has a BI field in it. Computed with
/// the same comparison as `metric-diff`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BiPairDiff {
    pub cluster: String,
    pub a: MetricId,
    pub b: MetricId,
    /// Set for a BI field.
    pub a_location: Option<BiFieldLocation>,
    pub b_location: Option<BiFieldLocation>,
    pub diff: MetricDiff,
}

/// What the workbooks of `--assets` contributed to a `metric-candidates` run.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BiSection {
    pub assets: Vec<BiAssetSummary>,
    /// Every calculated field read from the workbooks, with its definition.
    pub bi_fields: Vec<BiField>,
    /// Calculated fields that could not be read completely, with the reason. Also in `bi_fields`.
    pub unparsed: Vec<UnparsedField>,
    pub differences: Vec<BiPairDiff>,
}

fn location_of(bi: &BiMetrics, id: &MetricId) -> Option<BiFieldLocation> {
    let field = bi.fields.iter().find(|f| &f.id == id)?;
    let MetricId::External {
        asset,
        field: internal,
        ..
    } = &field.id
    else {
        return None;
    };
    Some(BiFieldLocation {
        asset: asset.clone(),
        data_source: field.data_source.clone(),
        field: internal.clone(),
        caption: field.name.clone(),
        sheets: field.sheets.clone(),
        dashboards: field.dashboards.clone(),
        line: field.line,
    })
}

fn bi_differences(
    candidates: &MetricCandidates,
    inputs: &[MetricCandidateInput],
    bi: &BiMetrics,
) -> Vec<BiPairDiff> {
    let definitions: BTreeMap<&MetricId, &MetricDefinition> =
        inputs.iter().map(|i| (&i.id, &i.definition)).collect();
    let mut out = Vec::new();
    for cluster in &candidates.clusters {
        for pair in &cluster.pairs {
            let external = |id: &MetricId| matches!(id, MetricId::External { .. });
            if !external(&pair.a) && !external(&pair.b) {
                continue;
            }
            let (Some(a), Some(b)) = (definitions.get(&pair.a), definitions.get(&pair.b)) else {
                continue;
            };
            out.push(BiPairDiff {
                cluster: cluster.id.clone(),
                a: pair.a.clone(),
                b: pair.b.clone(),
                a_location: location_of(bi, &pair.a),
                b_location: location_of(bi, &pair.b),
                diff: diff_metrics_with(a, b, &MetricDiffOptions::default()),
            });
        }
    }
    out
}

/// Clusters of output columns that are probably the same metric. A flag beats the config file,
/// which beats the default.
pub fn metric_candidates(
    project_dir: &Path,
    params: &MetricCandidateParams,
    schema: Option<&Path>,
) -> Result<Envelope<MetricCandidatesOutput>, CliError> {
    metric_candidates_with_schema(project_dir, None, params, load_schema(schema)?.as_ref())
}

/// What a run of the metric commands compares: the settings, the loaded project and the metrics
/// (warehouse columns, and the BI fields of `--assets`).
struct CandidateSetup {
    settings: MetricCandidateSettings,
    options: MetricCandidateOptions,
    pipeline: Pipeline,
    inputs: Vec<MetricCandidateInput>,
    not_metrics: usize,
    bi: Option<BiMetrics>,
    malloy: Option<MalloySection>,
    usage: Option<MetricUsageSection>,
}

/// Combine flags, the config file and the defaults, load the project and read the workbooks.
fn candidate_setup(
    project_dir: &Path,
    compiled: Option<&Path>,
    params: &MetricCandidateParams,
    schema: Option<&SchemaFile>,
) -> Result<CandidateSetup, CliError> {
    let file = params.config.clone().unwrap_or_default();
    let abbreviations = if params.abbreviations.is_empty() {
        file.abbreviations.clone()
    } else {
        let mut parsed = BTreeMap::new();
        for spec in &params.abbreviations {
            let Some((word, expansion)) = spec.split_once('=') else {
                return Err(bad_args("--abbreviation expects WORD=EXPANSION"));
            };
            parsed.insert(word.trim().to_lowercase(), expansion.trim().to_lowercase());
        }
        parsed
    };
    let pair_threshold = params
        .candidate_threshold
        .or(file.candidate_threshold)
        .unwrap_or(DEFAULT_PAIR_THRESHOLD);
    // Unless somebody sets it, the split threshold follows a raised pair threshold.
    let explicit_split = params.split_threshold.or(file.split_threshold);
    let split_threshold = explicit_split.unwrap_or(DEFAULT_SPLIT_THRESHOLD.max(pair_threshold));
    let mut pipeline = load_project_and_views(project_dir, schema, compiled)?;
    let (_, declared) = collect_project_grains(project_dir, &pipeline, &params.assume_grain, None)?;
    let defaults = MetricCandidateOptions::default();
    let options = MetricCandidateOptions {
        selection: MetricSelection {
            models: params.select.clone(),
            tags: params.tags.clone(),
            folders: params.folders.clone(),
        },
        pair_threshold,
        split_threshold,
        abbreviations: abbreviations.clone(),
        compare_within_container: params.compare_within_model,
        definitions: MetricDefinitionOptions {
            declared_grains: declared,
        },
        weights: defaults.weights,
        max_cluster_size: defaults.max_cluster_size,
        max_block_size: defaults.max_block_size,
        evidence_floor: defaults.evidence_floor,
    };
    options.validate().map_err(bad_args)?;
    let (mut inputs, not_metrics) = metric_candidate_inputs(&pipeline, &options);
    let bi = if params.assets.is_empty() {
        None
    } else {
        // Workbooks are read from files; nothing is contacted.
        let assets = read_bi_assets(&params.assets, project_dir).map_err(bad_input)?;
        let bi = bi_metrics(&mut pipeline, &assets, &options.definitions);
        // A workbook whose data source reads a model's column reads that metric too.
        let readers = bi.readers_by_column();
        for input in &mut inputs {
            if let MetricId::Column { model, column } = &input.id {
                if let Some(found) = readers.get(&(model.clone(), column.to_lowercase())) {
                    input.consumers.extend(found.iter().cloned());
                    input.consumers.sort();
                    input.consumers.dedup();
                }
            }
        }
        inputs.extend(bi.candidate_inputs());
        Some(bi)
    };
    let usage = add_usage_readers(&params.usage, &mut inputs)?;
    let malloy = add_malloy_measures(&pipeline, &params.malloy, &mut inputs)?;
    let settings = MetricCandidateSettings {
        candidate_threshold: pair_threshold,
        split_threshold,
        abbreviations,
        selection: options.selection.clone(),
        compare_within_model: params.compare_within_model,
    };
    Ok(CandidateSetup {
        settings,
        options,
        pipeline,
        inputs,
        not_metrics,
        bi,
        malloy,
        usage,
    })
}

pub(crate) fn metric_candidates_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    params: &MetricCandidateParams,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<MetricCandidatesOutput>, CliError> {
    let CandidateSetup {
        settings,
        options,
        pipeline,
        inputs,
        not_metrics,
        bi,
        malloy,
        usage,
    } = candidate_setup(project_dir, compiled, params, schema)?;
    let mut candidates = cluster_metrics(&inputs, &options);
    candidates.stats.not_metrics = not_metrics;
    let bi = bi.map(|bi| BiSection {
        differences: bi_differences(&candidates, &inputs, &bi),
        assets: bi.assets,
        bi_fields: bi.fields,
        unparsed: bi.unparsed,
    });
    Ok(Envelope::new(
        Command::MetricCandidates,
        MetricCandidatesOutput {
            settings,
            candidates: pipeline.restore_masked(candidates),
            bi,
            malloy,
            usage,
            unread: read_gaps(&pipeline),
            resolution: pipeline.input_resolution(),
        },
    ))
}

// ================================================================== metric-proof

/// The body of a `kumosql/metric-proof/v1` document: the proof and what could not be read of the
/// project.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MetricProofOutput {
    #[serde(flatten)]
    pub proof: kumosql_refactor::metric_proof::MetricProof,
    pub unread: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// files.
    pub resolution: InputResolution,
}

/// Whether two output columns of a Dataform project hold the same metric. `left` and `right` are
/// `model.column`. `top` is the number of keys in the gap SQL, `tolerance` (`abs:V`, `rel:V` or a
/// number) widens "equal" for the gap SQL and `snapshot` pins both sides to one timestamp. No SQL
/// is run.
#[allow(clippy::too_many_arguments)]
pub fn metric_proof(
    project_dir: &Path,
    left: &str,
    right: &str,
    assume_grain: &[String],
    top: Option<usize>,
    tolerance: Option<&str>,
    snapshot: Option<&str>,
    schema: Option<&Path>,
) -> Result<Envelope<MetricProofOutput>, CliError> {
    metric_proof_with_schema(
        project_dir,
        None,
        left,
        right,
        assume_grain,
        top,
        tolerance,
        snapshot,
        None,
        crate::SearchBounds::default(),
        load_schema(schema)?.as_ref(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn metric_proof_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    left: &str,
    right: &str,
    assume_grain: &[String],
    top: Option<usize>,
    tolerance: Option<&str>,
    snapshot: Option<&str>,
    timeout_seconds: Option<FloatArg>,
    search: crate::SearchBounds,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<MetricProofOutput>, CliError> {
    use kumosql_refactor::metric_proof::{
        prove_metric_pair, MetricProofOptions, DEFAULT_TOP, MAX_TOP,
    };
    let defaults = MetricProofOptions::default();
    let mut options = MetricProofOptions {
        timeout: parse_timeout(timeout_seconds, "--timeout-seconds")?,
        definition: defaults.definition,
        gap: defaults.gap,
        search: search.config()?,
    };
    if let Some(text) = tolerance {
        options.gap.tolerance = Some(
            kumosql_prover::NumericTolerance::parse(text).map_err(|e| bad_args(e.to_string()))?,
        );
    }
    if let Some(text) = snapshot {
        options.gap.snapshot =
            Some(kumosql_prover::SnapshotPin::parse(text).map_err(|e| bad_args(e.to_string()))?);
    }
    options.gap.top = match top {
        None => DEFAULT_TOP,
        Some(0) => return Err(bad_args("--top must be at least 1")),
        Some(n) if n > MAX_TOP => return Err(bad_args(format!("--top must be at most {MAX_TOP}"))),
        Some(n) => n,
    };
    let pipeline = load_project_and_views(project_dir, schema, compiled)?;
    let (_, declared) = collect_project_grains(project_dir, &pipeline, assume_grain, None)?;
    options.definition = MetricDefinitionOptions {
        declared_grains: declared,
    };
    let (left_key, left_column) = metric_column(&pipeline, "--left", left)?;
    let (right_key, right_column) = metric_column(&pipeline, "--right", right)?;
    let proof = prove_metric_pair(
        &pipeline,
        &ColumnRef {
            model: left_key,
            column: left_column,
        },
        &ColumnRef {
            model: right_key,
            column: right_column,
        },
        &options,
    );
    Ok(Envelope::new(
        Command::MetricProof,
        MetricProofOutput {
            proof: pipeline.restore_masked(proof),
            unread: read_gaps(&pipeline),
            resolution: pipeline.input_resolution(),
        },
    ))
}

// ================================================================== metric consistency

/// What `metrics consistency` was asked, before the config file is applied.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MetricConsistencyParams {
    /// Selection, thresholds, abbreviations, assets and the `metrics` section of the config file,
    /// as for `metric-candidates`.
    pub candidates: MetricCandidateParams,
    /// Show only the first N clusters of the ranking.
    pub top: Option<usize>,
    /// Show only clusters whose rank score is at least this.
    pub min_score: Option<f64>,
    /// Try to prove each pair that differs by definition (`metric-proof`).
    pub prove: bool,
    /// Maximum number of pairs to prove when `prove` is true (`None` = default 25, `Some(0)` =
    /// unlimited).
    pub max_proofs: Option<usize>,
    /// How hard a proof looks for a counterexample. Needs `prove`.
    pub search: crate::SearchBounds,
    /// An acknowledgement older than this many days is stale (beats the config file).
    pub max_age_days: Option<u32>,
    /// The date acknowledgements are aged at (`YYYY-MM-DD`; default today).
    pub as_of: Option<String>,
    /// A previous `kumosql/metric-consistency/v1` document: what is new is compared with it.
    pub baseline: Option<PathBuf>,
    /// Gates that fail the run: `new-metric-divergence`.
    pub fail_on: Vec<String>,
    /// The folder of the saved crosswalk (default: the KumoSQL data folder).
    pub data_dir: Option<PathBuf>,
}

// The thresholds are finite (the CLI parser and `validate` reject NaN), so equality is total.
impl Eq for MetricConsistencyParams {}

/// How a `metrics consistency` run prints.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ConsistencyFormat {
    /// The `kumosql/metric-consistency/v1` document.
    #[default]
    Json,
    /// A pull request comment.
    Markdown,
    /// SARIF 2.1.0.
    Sarif,
}

/// How the rank score is made, stated once per document.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RankingSettings {
    pub formula: &'static str,
    pub reach: &'static str,
    pub severity: &'static str,
    pub confidence: &'static str,
}

const RANKING: RankingSettings = RankingSettings {
    formula: "reach x severity x confidence, to four decimals",
    reach: "1 + the distinct models that read any member + the distinct consumers outside the project (BI sheets, dashboards, workbooks) of any member",
    severity: "the worst open difference of the cluster: high 3, medium 2, low 1, nothing open 0 (acknowledged and proven-equal differences are not open)",
    confidence: "the candidate score of the cluster (the mean score of its pairs, 0 to 1)",
};

/// The settings a run used.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MetricConsistencySettings {
    #[serde(flatten)]
    pub candidates: MetricCandidateSettings,
    pub ranking: RankingSettings,
    pub top: Option<usize>,
    pub min_score: f64,
    /// The date acknowledgements were aged at.
    pub as_of: String,
    pub max_age_days: Option<u32>,
    pub prove: bool,
    /// Proof cap used when `prove` is true (omitted when proving is off or unlimited).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_proofs: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MetricConsistencyOutput {
    pub settings: MetricConsistencySettings,
    #[serde(flatten)]
    pub report: MetricConsistencyReport,
    /// Present with `--baseline`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<GateReport>,
    /// The workbook files of `--assets`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assets: Option<Vec<BiAssetSummary>>,
    /// Calculated fields that could not be read completely (never dropped silently).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unparsed: Option<Vec<UnparsedField>>,
    /// What was read of the Malloy folders of `--malloy`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub malloy: Option<MalloySection>,
    /// The readers outside the project, when `usage` was given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<MetricUsageSection>,
    pub unread: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// files.
    pub resolution: InputResolution,
}

/// The consistency report of a Dataform project: clusters ranked by consumer reach, difference
/// severity and candidate confidence, with a suggested canonical member and the diff of every
/// other member against it. Reads the saved crosswalk (the KumoSQL data folder, or `data_dir`);
/// writes nothing.
pub fn metric_consistency(
    project_dir: &Path,
    params: &MetricConsistencyParams,
    schema: Option<&Path>,
) -> Result<Envelope<MetricConsistencyOutput>, CliError> {
    metric_consistency_with_schema(project_dir, None, params, load_schema(schema)?.as_ref())
}

fn validate_fail_on(params: &MetricConsistencyParams) -> Result<bool, CliError> {
    for name in &params.fail_on {
        if name != FAIL_ON_NEW_DIVERGENCE {
            return Err(bad_args(format!(
                "--fail-on takes {FAIL_ON_NEW_DIVERGENCE}, not {}",
                name.chars().take(40).collect::<String>()
            )));
        }
    }
    let wanted = !params.fail_on.is_empty();
    if wanted && params.baseline.is_none() {
        return Err(bad_args(format!(
            "--fail-on {FAIL_ON_NEW_DIVERGENCE} needs --baseline FILE: a previous metric-consistency JSON document"
        )));
    }
    Ok(wanted)
}

fn read_baseline(path: &Path) -> Result<std::collections::BTreeSet<DivergenceKey>, CliError> {
    let text = read_parity_file(path, "baseline file")?;
    let document: Value = serde_json::from_str(&text)
        .map_err(|_| bad_input("the baseline file is not a JSON document"))?;
    baseline_keys(&document).map_err(bad_input)
}

/// A pair of warehouse columns through the metric prover; a BI field has no warehouse query.
fn prove_pair(
    pipeline: &Pipeline,
    options: &kumosql_refactor::metric_proof::MetricProofOptions,
    a: &MetricId,
    b: &MetricId,
) -> PairProof {
    use kumosql_refactor::metric_proof::{prove_metric_pair, MetricVerdict};
    let (
        MetricId::Column {
            model: left_model,
            column: left_column,
        },
        MetricId::Column {
            model: right_model,
            column: right_column,
        },
    ) = (a, b)
    else {
        let reason = kumosql_prover::VerdictReason::new(
            kumosql_prover::UnknownReasonCode::InvalidRequest,
            "metric consistency",
            kumosql_prover::Resolution {
                kind: kumosql_prover::ResolutionKind::ReviseInput,
                detail: "a BI field has no warehouse query to prove: compare it with the model it reads by hand".into(),
                rule_family: None,
            },
        );
        return PairProof {
            status: ProofStatus::Unknown,
            detail: "a BI field has no warehouse query to prove".into(),
            reason: Some(reason),
        };
    };
    let proof = prove_metric_pair(
        pipeline,
        &ColumnRef {
            model: left_model.clone(),
            column: left_column.clone(),
        },
        &ColumnRef {
            model: right_model.clone(),
            column: right_column.clone(),
        },
        options,
    );
    match proof.verdict {
        MetricVerdict::Equivalent { .. } => PairProof {
            status: ProofStatus::Equivalent,
            detail: "proven equal under the facts `metric-proof` lists".into(),
            reason: None,
        },
        MetricVerdict::Different { summary } => PairProof {
            status: ProofStatus::Different,
            detail: summary,
            reason: None,
        },
        MetricVerdict::Unknown { reason, detail, .. } => PairProof {
            status: ProofStatus::Unknown,
            detail,
            reason: Some(reason),
        },
    }
}

/// Put masked Dataform expressions back into the report's texts.
fn restore_consistency(pipeline: &Pipeline, report: &mut MetricConsistencyReport) {
    for pair in report.clusters.iter_mut().flat_map(|c| &mut c.pairs) {
        pair.diff = pipeline.restore_masked(pair.diff.clone());
        if let Some(proof) = &mut pair.proof {
            proof.detail = pipeline.restore_masked_text(&proof.detail).into_owned();
        }
    }
    for divergence in &mut report.divergences {
        divergence.explanation = pipeline
            .restore_masked_text(&divergence.explanation)
            .into_owned();
    }
}

/// The time limit of one proof of `metrics consistency --prove` without `--timeout-seconds`.
const DEFAULT_METRIC_PROOF_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn metric_consistency_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    params: &MetricConsistencyParams,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<MetricConsistencyOutput>, CliError> {
    let enforced = validate_fail_on(params)?;
    if !params.prove && !params.search.is_default() {
        return Err(bad_args(
            "--search-trials, --search-rows and --search-seed need --prove",
        ));
    }
    let file = params.candidates.config.clone().unwrap_or_default();
    let min_score = params.min_score.unwrap_or(0.0);
    let max_age_days = params.max_age_days.or(file.acknowledgement_max_age_days);
    let as_of = params
        .as_of
        .clone()
        .unwrap_or_else(kumosql_analysis::metrics::todays_date);
    let baseline = params.baseline.as_deref().map(read_baseline).transpose()?;
    let CandidateSetup {
        settings,
        options: candidate_options,
        pipeline,
        inputs,
        not_metrics,
        bi,
        malloy,
        usage,
    } = candidate_setup(project_dir, compiled, &params.candidates, schema)?;
    let dir = params
        .data_dir
        .clone()
        .unwrap_or_else(kumosql_analysis::metrics::default_crosswalk_dir);
    let defaults = kumosql_refactor::metric_proof::MetricProofOptions::default();
    let proof_options = kumosql_refactor::metric_proof::MetricProofOptions {
        definition: candidate_options.definitions.clone(),
        timeout: Some(
            kumosql_prover::deadline::attempt_limit().unwrap_or(DEFAULT_METRIC_PROOF_TIMEOUT),
        ),
        gap: defaults.gap,
        search: params.search.config()?,
    };
    let prover = |a: &MetricId, b: &MetricId| prove_pair(&pipeline, &proof_options, a, b);
    let max_proofs = if params.prove {
        match params.max_proofs {
            Some(0) => None,
            Some(n) => Some(n),
            None => Some(kumosql_analysis::metrics::DEFAULT_MAX_PROOFS),
        }
    } else {
        None
    };
    let options = MetricConsistencyOptions {
        candidates: candidate_options,
        inputs: Some((inputs, not_metrics)),
        acknowledgements: kumosql_analysis::equivalences::load_all(&dir),
        as_of: Some(as_of.clone()),
        max_age_days,
        top: params.top,
        min_score,
        prove: params.prove.then_some(&prover),
        max_proofs,
    };
    options.validate().map_err(bad_args)?;
    let mut report = kumosql_analysis::metrics::metric_consistency(&pipeline, &options);
    restore_consistency(&pipeline, &mut report);
    let gate = baseline.map(|keys| {
        let mut gate = evaluate_gate(&report, &keys);
        gate.enforced = enforced;
        gate
    });
    let (assets, unparsed) = match bi {
        Some(bi) => (Some(bi.assets), Some(bi.unparsed)),
        None => (None, None),
    };
    Ok(Envelope::new(
        Command::MetricConsistency,
        MetricConsistencyOutput {
            settings: MetricConsistencySettings {
                candidates: settings,
                ranking: RANKING,
                top: params.top,
                min_score,
                as_of,
                max_age_days,
                prove: params.prove,
                max_proofs,
            },
            report,
            gate,
            assets,
            unparsed,
            malloy,
            usage,
            unread: read_gaps(&pipeline),
            resolution: pipeline.input_resolution(),
        },
    ))
}

/// A link for the Markdown report: an `http://` or `https://` URL.
pub(crate) fn check_json_link(link: &str) -> Result<(), CliError> {
    let shaped = (link.starts_with("https://") || link.starts_with("http://"))
        && link.len() <= 2000
        && !link.chars().any(char::is_control);
    if shaped {
        Ok(())
    } else {
        Err(bad_args("--json-link must be an http:// or https:// URL"))
    }
}

/// The printed form of a consistency run: the JSON document, the Markdown comment or SARIF. A
/// tripped, enforced gate sets the exit status [`crate::EXIT_GATE`] and writes one line to stderr
/// whatever the format.
pub(crate) fn consistency_output(
    document: &Envelope<MetricConsistencyOutput>,
    format: ConsistencyFormat,
    json_link: Option<&str>,
    pretty: bool,
) -> crate::Output {
    let out = &document.report;
    let output = match format {
        ConsistencyFormat::Json => crate::Output {
            stdout: crate::render(document, pretty),
            stderr: None,
            exit_code: crate::EXIT_OK,
        },
        ConsistencyFormat::Markdown => crate::Output {
            stdout: kumosql_analysis::metrics::render_consistency_markdown(
                &out.report,
                out.gate.as_ref(),
                &kumosql_analysis::metrics::MarkdownOptions {
                    json_link: json_link.map(str::to_string),
                    limit: kumosql_analysis::metrics::MarkdownOptions::default().limit,
                },
            ),
            stderr: None,
            exit_code: crate::EXIT_OK,
        },
        ConsistencyFormat::Sarif => crate::Output {
            stdout: crate::render(
                &kumosql_analysis::metrics::render_consistency_sarif(&out.report, crate::VERSION),
                pretty,
            ),
            stderr: None,
            exit_code: crate::EXIT_OK,
        },
    };
    match out.gate.as_ref().filter(|g| g.enforced && g.tripped) {
        Some(gate) => crate::gates::trip(
            output,
            &[(
                FAIL_ON_NEW_DIVERGENCE.to_string(),
                format!(
                    "{} new metric divergence(s) not in the baseline",
                    gate.new_divergences.len()
                ),
            )],
        ),
        None => output,
    }
}

// ================================================================== metric acknowledge

/// What `metrics acknowledge` was asked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetricAcknowledgeParams {
    /// `model.column` of each side.
    pub left: String,
    pub right: String,
    /// The known-difference rule that explains the difference (up to 120 characters).
    pub explanation: String,
    pub evidence: Option<String>,
    /// Replace an existing acknowledgement of exactly this pair.
    pub renew: bool,
    /// The date written as `verified_at` (`YYYY-MM-DD`; default today).
    pub as_of: Option<String>,
    /// The folder of the saved crosswalk (default: the KumoSQL data folder).
    pub data_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MetricAcknowledgeOutput {
    /// The crosswalk entry as saved (`status` `differs`).
    pub recorded: Value,
    /// An earlier entry for the same pair was replaced (`--renew`).
    pub replaced: bool,
    /// The file the entry is in, inside the crosswalk folder.
    pub file: &'static str,
    pub unread: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// files.
    pub resolution: InputResolution,
}

/// Record an intended difference between two output columns as a crosswalk `differs` entry, with
/// today's date as `verified_at`. This writes `crosswalk.json` in the crosswalk folder (a file the
/// KumoSQL commands and apps share); it is refused for the user's real data folder unless the
/// process is a KumoSQL command. Both columns must exist in the project.
pub fn metric_acknowledge(
    project_dir: &Path,
    params: &MetricAcknowledgeParams,
    schema: Option<&Path>,
) -> Result<Envelope<MetricAcknowledgeOutput>, CliError> {
    metric_acknowledge_with_schema(project_dir, None, params, load_schema(schema)?.as_ref())
}

pub(crate) fn metric_acknowledge_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    params: &MetricAcknowledgeParams,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<MetricAcknowledgeOutput>, CliError> {
    let pipeline = load_project_with(project_dir, schema, compiled)?;
    let (left_key, left_column) = metric_column(&pipeline, "LEFT", &params.left)?;
    let (right_key, right_column) = metric_column(&pipeline, "RIGHT", &params.right)?;
    if left_key.eq_ignore_ascii_case(&right_key) {
        return Err(bad_args(
            "the two columns are in one model: acknowledge a difference between two models",
        ));
    }
    let verified_at = params
        .as_of
        .clone()
        .unwrap_or_else(kumosql_analysis::metrics::todays_date);
    let dir = params
        .data_dir
        .clone()
        .unwrap_or_else(kumosql_analysis::metrics::default_crosswalk_dir);
    let record = kumosql_analysis::metrics::acknowledge_difference(
        &dir,
        &AcknowledgementRequest {
            left: left_key,
            right: right_key,
            left_column,
            right_column,
            explanation: params.explanation.clone(),
            evidence: params.evidence.clone(),
            verified_at,
            renew: params.renew,
        },
    )
    .map_err(|e| bad_args(e.0))?;
    Ok(Envelope::new(
        Command::MetricAcknowledge,
        MetricAcknowledgeOutput {
            recorded: pipeline.restore_masked(record.entry),
            replaced: record.replaced,
            file: record.file,
            unread: read_gaps(&pipeline),
            resolution: pipeline.input_resolution(),
        },
    ))
}

// ============================================================ duplicate-drift

/// The body of a `kumosql/duplicate-drift/v1` document: the groups and what could not be read of
/// the project.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DuplicateDriftOutput {
    #[serde(flatten)]
    pub report: DriftReport,
    pub unread: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// SQLX, SQL or JavaScript files.
    pub resolution: InputResolution,
}

/// How the definitions of each table defined by more than one file compare: identical,
/// equivalent or drifted, with the kept file, the rule that picked it and a diff for the drifted
/// ones. `timeout_seconds` limits each prover call (default 30 seconds). Never writes files.
pub fn duplicate_drift(
    project_dir: &Path,
    timeout_seconds: Option<f64>,
    schema: Option<&Path>,
) -> Result<Envelope<DuplicateDriftOutput>, CliError> {
    duplicate_drift_with_schema(
        project_dir,
        None,
        timeout_seconds.map(FloatArg::from_f64).transpose()?,
        load_schema(schema)?.as_ref(),
    )
}

pub(crate) fn duplicate_drift_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    timeout_seconds: Option<FloatArg>,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<DuplicateDriftOutput>, CliError> {
    let timeout = parse_timeout(timeout_seconds, "--timeout-seconds")?;
    let pipeline = load_project_with(project_dir, schema, compiled)?;
    Ok(Envelope::new(
        Command::DuplicateDrift,
        DuplicateDriftOutput {
            report: compare_duplicates(&pipeline, &DriftOptions { timeout }),
            unread: read_gaps(&pipeline),
            resolution: pipeline.input_resolution(),
        },
    ))
}

// ============================================================ job-lineage-compare

/// The body of a `kumosql/job-lineage-compare/v1` document: the comparison and what could not be
/// read of the project.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JobLineageCompareOutput {
    #[serde(flatten)]
    pub comparison: JobLineageComparison,
    pub unread: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// files.
    pub resolution: InputResolution,
}

/// Compare a staged table of what jobs read (CSV or JSON lines exports, with a column mapping of
/// `field=COLUMN` pairs) with the lineage of a project, in both directions: reads the repository
/// does not explain and repository edges no job exercised. `window_start` (inclusive) and
/// `window_end` (exclusive) bound the rows compared; `examples` bounds each list (default 10).
/// Reads only the files named and never writes a file.
pub fn job_lineage_compare(
    project_dir: &Path,
    job_lineage: &[PathBuf],
    mapping: &[String],
    window_start: Option<&str>,
    window_end: Option<&str>,
    examples: Option<usize>,
    schema: Option<&Path>,
) -> Result<Envelope<JobLineageCompareOutput>, CliError> {
    job_lineage_compare_with_schema(
        project_dir,
        None,
        job_lineage,
        mapping,
        window_start,
        window_end,
        examples,
        load_schema(schema)?.as_ref(),
    )
}

/// The bounds given with `--from` (inclusive) and `--to` (exclusive), as ISO-8601 UTC.
pub(crate) fn time_window(
    from: Option<&str>,
    to: Option<&str>,
) -> Result<(Option<String>, Option<String>), CliError> {
    let start = window_bound(from, "--from")?;
    let end = window_bound(to, "--to")?;
    if let (Some(a), Some(b)) = (&start, &end) {
        if a >= b {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "--from must be before --to",
            ));
        }
    }
    Ok((start, end))
}

pub(crate) fn window_bound(text: Option<&str>, flag: &str) -> Result<Option<String>, CliError> {
    let Some(text) = text else { return Ok(None) };
    let window = HistoryWindow::unbounded().with_start(text);
    match window.start {
        Some(time) if time.len() >= 20 && time.ends_with('Z') && time.as_bytes()[4] == b'-' => {
            Ok(Some(time))
        }
        _ => Err(CliError::new(
            ErrorKind::BadArguments,
            format!("{flag} is not a date or a timestamp (2026-11-01 or 2026-11-01T06:00:00Z)"),
        )),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn job_lineage_compare_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    job_lineage: &[PathBuf],
    mapping: &[String],
    window_start: Option<&str>,
    window_end: Option<&str>,
    examples: Option<usize>,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<JobLineageCompareOutput>, CliError> {
    if job_lineage.is_empty() {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "give at least one --job-lineage file",
        ));
    }
    let mapping = JobReadMapping::from_pairs(mapping)
        .map_err(|e| CliError::new(ErrorKind::BadArguments, e.0))?;
    let examples = examples.unwrap_or(DEFAULT_EXAMPLES);
    if examples > MAX_EXAMPLES {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            format!("--examples is at most {MAX_EXAMPLES}"),
        ));
    }
    let (start, end) = time_window(window_start, window_end)?;
    let mut window = HistoryWindow::unbounded();
    if let Some(start) = &start {
        window = window.with_start(start);
    }
    if let Some(end) = &end {
        window = window.with_end(end);
    }
    for path in job_lineage {
        require_file(path, "job lineage file")?;
    }
    let reads = read_job_reads(job_lineage, &mapping).map_err(|e| bad_input(e.0))?;
    let pipeline = load_project_with(project_dir, schema, compiled)?;
    let comparison = compare_job_reads(&pipeline, &reads, &CompareOptions { window, examples });
    Ok(Envelope::new(
        Command::JobLineageCompare,
        JobLineageCompareOutput {
            comparison,
            unread: read_gaps(&pipeline),
            resolution: pipeline.input_resolution(),
        },
    ))
}
