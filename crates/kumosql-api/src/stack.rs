//! `kumosql verify`, `kumosql apply-plan` and `kumosql plan-refactor`: re-prove an edited state of
//! a project against its base, stack transformations before proving the final state against the
//! original, and plan such a stack (dry run).
//!
//! Both read the project states they are given (a folder, or a committed git revision read with
//! the read-only subprocess described in [`crate::git_input`]) and write nothing. `apply-plan
//! --write` is the one opt-in exception: it writes the proven final state into the project
//! folder, through [`kumosql_core::fs_paths`], and only when every kept output is proved.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use kumosql_contracts::stand_in::StandInContract;
use kumosql_refactor::project_reduction::stack::{
    apply_plan_with as run_plan, parse_plan, PlanDocument, PlanInputs, PlanRun, PlanStep,
    StandInContracts,
};
use kumosql_refactor::project_reduction::verify::{verify_states, Verification};
use kumosql_refactor::project_reduction::{
    plan_refactor as run_plan_refactor, AssertionMode, PlanRefactorInputs, ReduceOptions,
    ReductionError,
};
use kumosql_refactor::shared_models::{is_project_file, read_project_files};
use serde::Serialize;
use serde_json::{json, Value};

use crate::git_input::{classify, load_side, Anchors, SnapshotSource, Spec};
use crate::parity_analysis::{bad_args, bad_input, parse_timeout, schema_to_sources_map, FloatArg};
use crate::{
    display_name, load_schema, read_compiled_input, require_dir, CliError, Command, Envelope,
    ReduceKeepArgs,
};
use kumosql_pipeline::SchemaFile;

/// The JSON Schema (draft 2020-12) of a plan file, as shipped in
/// `schemas/v1/requests/plan.schema.json` (and repeated under `$defs.plan` of the
/// `apply-plan` output schema, which `kumosql schema apply-plan` prints).
pub const PLAN_REQUEST_SCHEMA: &str = include_str!("../schemas/v1/requests/plan.schema.json");

/// The largest plan file, in bytes.
pub const MAX_PLAN_BYTES: usize = 4 * 1024 * 1024;

const EVIDENCE: &str =
    "proof: every kept output of the final state is proved equal to the same output of the original";

/// How far the searches and proofs of [`StackArgs`] may go, as for [`crate::ReduceLimits`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StackLimits {
    /// Units of prover work each rewrite search may use; `verify` searches nothing.
    pub work_budget: Option<u64>,
    /// The most bytes of SQL one table may reach in a rewrite search.
    pub max_sql_bytes: Option<usize>,
    /// Let a `reduce` step edit generated files.
    pub include_generated: bool,
    /// A folder to remember proofs in across runs, created if missing.
    pub proof_cache: Option<PathBuf>,
}

/// What `verify` and `apply-plan` take besides the project states.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StackArgs {
    /// Outputs to keep (`auto` and a keep file as for `reduce`).
    pub keep: Vec<String>,
    /// A folder inside the git repository that revisions are read from.
    pub repo: Option<PathBuf>,
    /// A compiled Dataform graph of the base (the original) project.
    pub compiled: Option<PathBuf>,
    /// A compiled Dataform graph of the head (the edited) project; only `verify` reads it. With
    /// it, each side that has a graph is compared as its graph compiles it.
    pub head_compiled: Option<PathBuf>,
    /// A keep file, usage exports, protected patterns and `--keep-assertions strict`.
    pub keep_args: ReduceKeepArgs,
    /// A time limit for each proof, in seconds.
    pub timeout_seconds: Option<FloatArg>,
    /// `kumosql/stand-in/v1` contract files or folders (`--stand-ins`, the `stand_ins` key of
    /// `kumosql.yaml`): every `replace_stand_in` and `reduce` step of `apply-plan` reads them, and
    /// `verify` proves a head whose readers moved onto a canonical table through them (with
    /// `--admit data`). [`ReduceKeepArgs::stand_ins`] is for `reduce` only.
    pub stand_ins: Vec<PathBuf>,
    /// Files or folders of logical table names (`--logical-tables`): a contract's `stand_in` or
    /// `canonical` written as a semantic source name resolves to the table it names. Empty: the
    /// `semantic.logical_tables` of the run's `kumosql.yaml` ([`crate::RunOptions`]).
    pub logical_tables: Vec<PathBuf>,
    /// What the proofs may rest on: by default, the enabled assertions the head still runs,
    /// assumed to pass (see [`crate::RefactorAdmission`]).
    pub admission: crate::RefactorAdmission,
    pub limits: StackLimits,
}

/// The state of a project: its files, and where they came from.
struct State {
    files: BTreeMap<String, String>,
    source: SnapshotSource,
    folder: Option<PathBuf>,
}

fn read_state(
    spec: &Path,
    anchors: &Anchors,
    schema: Option<&SchemaFile>,
    role: &str,
) -> Result<State, CliError> {
    match classify(spec) {
        Spec::Folder => {
            require_dir(spec, role)?;
            let files = read_project_files(spec);
            if files.is_empty() {
                return Err(bad_input(format!(
                    "no Dataform files in the {role} {}",
                    display_name(spec)
                )));
            }
            Ok(State {
                files,
                source: SnapshotSource::folder(),
                folder: Some(spec.to_path_buf()),
            })
        }
        Spec::Revision { .. } => {
            let side = load_side(spec, anchors, schema, None)?;
            let files: BTreeMap<String, String> = side
                .texts
                .unwrap_or_default()
                .into_iter()
                .filter(|(path, _)| is_project_file(path))
                .collect();
            if files.is_empty() {
                return Err(bad_input(format!(
                    "no Dataform files in the {role} {}",
                    display_name(spec)
                )));
            }
            Ok(State {
                files,
                source: side.source,
                folder: None,
            })
        }
    }
}

fn options(
    args: &StackArgs,
    schema: Option<&SchemaFile>,
    max_seconds: Option<FloatArg>,
) -> Result<ReduceOptions, CliError> {
    let timeout = parse_timeout(args.timeout_seconds, "--timeout-seconds")?;
    let max = match max_seconds {
        Some(v) if v.get().is_finite() && v.get() > 0.0 && v.get() <= 3600.0 => v.get(),
        Some(_) => {
            return Err(bad_args(
                "--max-seconds must be a positive number up to 3600",
            ))
        }
        None => 300.0,
    };
    // `--max-seconds` is one deadline for the whole run, from now: every stage, step and proof
    let deadline = max_seconds.and_then(|_| {
        std::time::Instant::now().checked_add(std::time::Duration::from_secs_f64(max))
    });
    // every field of each struct is listed: a new one does not compile until it is placed
    let StackArgs {
        keep: _, // passed to the run beside these options
        repo: _,
        compiled,
        head_compiled: _, // `verify` reads it
        keep_args,
        timeout_seconds: _, // `timeout` above
        stand_ins: _,       // the stack's contracts, not the reduction's
        logical_tables: _,
        admission,
        limits,
    } = args;
    let StackLimits {
        work_budget,
        max_sql_bytes,
        include_generated,
        proof_cache,
    } = limits;
    let ReduceKeepArgs {
        usage: _, // `policy`
        keep_file: _,
        allow_delete: _,
        protect_schemas: _,
        protect_names: _,
        preview: _,
        strict_assertions,
        migrate_assertions,
        exclude_moves: _, // `reduce` only
        pin: _,           // `reduce` only
        score_weights: _, // `ranking`
        max_axis_worsening: _,
        allow_worsening: _,
        cost: _,
        admit,
        same_tie_breaking,
        congruence,
        stand_ins: _, // `reduce` only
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
    Ok(ReduceOptions {
        keep_assertions: false,
        assertions: if *strict_assertions {
            AssertionMode::Strict
        } else {
            AssertionMode::Guarding
        },
        migrate_assertions: *migrate_assertions,
        strict: false,
        rewrite: true,
        factor: true,
        new_table_type: "view".into(),
        source_columns: schema_to_sources_map(schema),
        max_seconds: max,
        work_budget: *work_budget,
        max_attempts: None, // a step of the plan sets its own
        max_sql_bytes: crate::parity_analysis::check_max_sql_bytes(*max_sql_bytes)?,
        resume: None,
        proof_cache: proof_cache
            .as_deref()
            .map(crate::parity_analysis::open_proof_cache)
            .transpose()?,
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
        compiled_graph: compiled.as_deref().map(read_compiled_input).transpose()?,
        head_compiled_graph: None,
        include_generated: *include_generated,
        generated_marker: crate::project_scan::configured_generated_marker(),
        generated_header_lines: crate::project_scan::configured_generated_header_lines(),
        keep_policy: keep_args.policy()?,
        exclude_moves: Vec::new(),
        pin: Vec::new(),
        ranking: keep_args.ranking()?,
        stand_ins: Vec::new(),
        deadline,
    })
}

/// What the proof cache of a run did, when it had one.
fn proof_cache_json(options: &ReduceOptions) -> Option<Value> {
    let cache = options.proof_cache.as_ref()?;
    Some(crate::parity_analysis::proof_cache_stats(&cache.stats()))
}

/// A reduction error is shown only when it names the caller's own input; anything the loaders
/// said stays out of the document.
pub(crate) fn input_error(error: ReductionError, what: &str) -> CliError {
    let message = error.0;
    let own = message.starts_with('\'')
        || message.starts_with("--pin")
        || message.starts_with("name at least one")
        || message.starts_with("step ")
        || message.starts_with("the plan")
        || message.starts_with("two different stand-in");
    if own {
        bad_input(message.chars().take(300).collect::<String>())
    } else {
        bad_input(format!("could not {what} for this project"))
    }
}

fn files_json(verification: &Verification) -> Vec<Value> {
    verification
        .files
        .iter()
        .map(|f| json!({"path": f.path, "action": f.action}))
        .collect()
}

// ------------------------------------------------------------------------------------ verify

/// The result of `kumosql verify`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct VerifyOutput {
    pub base: SnapshotSource,
    pub head: SnapshotSource,
    pub keep: Vec<String>,
    pub verified: bool,
    pub verdict: String,
    pub outputs: Vec<Value>,
    pub assumptions: Vec<String>,
    /// `unconditional`, `scoped`, `conditional` (a proof rests on a declared fact or an assertion
    /// assumed to pass, listed in `fact_dependencies` and `assumptions`) or `unresolved`.
    pub proof_outcome: String,
    /// The declared keys and NOT NULL columns the proofs may rest on, the assertion that states
    /// each, and the kept outputs whose proofs use it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fact_dependencies: Vec<Value>,
    /// What the run let proofs rest on (as for `reduce`).
    pub fact_admission: Value,
    pub diagnostics: Vec<String>,
    pub actions: Value,
    pub files: Vec<Value>,
    pub changed_files: Vec<String>,
    pub diff: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub timed_out: bool,
    pub evidence: String,
    /// With `--stand-ins`: the rewrites of the base a verdict rests on (each a `data`
    /// assumption, only with `--admit data`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stand_in_rewrites: Vec<Value>,
    /// With `--stand-ins`: every rewrite refused, with typed reasons and the check SQL.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stand_in_checks: Vec<Value>,
    /// The tables of `--usage` that are no action of the project: nothing is kept for their
    /// readers.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub usage_unmatched: Vec<String>,
    /// What the proof cache did, when one was given: `{lookups, hits, misses, stored, hit_rate}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proof_cache: Option<Value>,
    /// Dependency cycles no kept output reads, each `{models, status, changed, reason}`. They are
    /// not proved; one the head touches makes the verdict `unknown`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped_cycles: Vec<Value>,
}

/// Re-prove every kept output of `head` against `base`. Each side is a project folder or a git
/// revision.
pub fn verify(
    base: &Path,
    head: &Path,
    args: &StackArgs,
    schema: Option<&Path>,
) -> Result<Envelope<VerifyOutput>, CliError> {
    verify_with_schema(base, head, args, None, load_schema(schema)?.as_ref())
}

pub(crate) fn verify_with_schema(
    base: &Path,
    head: &Path,
    args: &StackArgs,
    max_seconds: Option<FloatArg>,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<VerifyOutput>, CliError> {
    if args.keep.is_empty() && !args.keep_args.has_keep_roots() {
        return Err(bad_args(crate::reduce_keep::NO_KEEP_ROOTS));
    }
    let mut options = options(args, schema, max_seconds)?;
    options.head_compiled_graph = args
        .head_compiled
        .as_deref()
        .map(read_compiled_input)
        .transpose()?;
    options.stand_ins =
        load_stand_in_contracts_with_logical_tables(&args.stand_ins, &args.logical_tables)?;
    let anchors = Anchors::new(args.repo.as_deref(), &[base, head]);
    let base_state = read_state(base, &anchors, schema, "base")?;
    let head_state = read_state(head, &anchors, schema, "head")?;
    let verification = verify_states(base_state.files, head_state.files, &args.keep, &options)
        .map_err(|e| input_error(e, "verify the head"))?;
    Ok(Envelope::new(
        Command::Verify,
        VerifyOutput {
            base: base_state.source,
            head: head_state.source,
            keep: verification.keep.clone(),
            verified: verification.verified(),
            verdict: verification.verdict().to_string(),
            outputs: verification.outputs.iter().map(|o| o.to_json()).collect(),
            assumptions: verification.assumptions(),
            proof_outcome: verification.proof_outcome().to_string(),
            fact_dependencies: verification.fact_dependencies.clone(),
            fact_admission: verification.fact_admission.clone(),
            diagnostics: verification.diagnostics.clone(),
            actions: json!({"base": verification.actions_base, "head": verification.actions_head}),
            files: files_json(&verification),
            changed_files: verification.files.iter().map(|f| f.path.clone()).collect(),
            diff: verification.patch(),
            notes: verification.notes.clone(),
            timed_out: verification.timed_out,
            evidence: EVIDENCE.to_string(),
            stand_in_rewrites: verification.stand_in_rewrites.clone(),
            stand_in_checks: verification.stand_in_checks.clone(),
            skipped_cycles: skipped_cycles_json(&verification),
            usage_unmatched: verification.usage_unmatched.clone(),
            proof_cache: proof_cache_json(&options),
        },
    ))
}

fn skipped_cycles_json(verification: &Verification) -> Vec<Value> {
    verification
        .skipped_cycles
        .iter()
        .map(|c| c.to_json())
        .collect()
}

// ------------------------------------------------------------------------------- apply-plan

/// The result of `kumosql apply-plan`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ApplyPlanOutput {
    pub source: SnapshotSource,
    /// Whether the final state was written into the project (only with `--write`, only when
    /// every kept output is proved).
    pub applied: bool,
    pub keep: Vec<String>,
    pub verified: bool,
    pub verdict: String,
    pub steps: Vec<Value>,
    pub outputs: Vec<Value>,
    pub assumptions: Vec<String>,
    /// `unconditional`, `scoped`, `conditional` (a proof rests on a declared fact or an assertion
    /// assumed to pass, listed in `fact_dependencies` and `assumptions`) or `unresolved`.
    pub proof_outcome: String,
    /// The declared keys and NOT NULL columns the proofs may rest on, the assertion that states
    /// each, and the kept outputs whose proofs use it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fact_dependencies: Vec<Value>,
    /// What the run let proofs rest on (as for `reduce`).
    pub fact_admission: Value,
    pub diagnostics: Vec<String>,
    pub actions: Value,
    pub files: Vec<Value>,
    pub changed_files: Vec<String>,
    pub diff: String,
    pub notes: Vec<String>,
    /// Every stand-in contract a `replace_stand_in` step refused, with typed reasons and the
    /// read-only query that would check it (built from the contract alone).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stand_in_checks: Vec<Value>,
    /// Every reader a `replace_stand_in` or `reduce` step moved onto a canonical table, with the
    /// contract (a `data` assumption) the final proof rests on.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stand_in_rewrites: Vec<Value>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub timed_out: bool,
    /// The tables of `--usage` that are no action of the project: nothing is kept for their
    /// readers.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub usage_unmatched: Vec<String>,
    /// What the proof cache did, when one was given: `{lookups, hits, misses, stored, hit_rate}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proof_cache: Option<Value>,
    /// Dependency cycles no kept output reads, as for [`VerifyOutput::skipped_cycles`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped_cycles: Vec<Value>,
    /// The `--max-seconds` budget ran out: the result is partial (a step was skipped or cut
    /// short, or the final proof was; a proof cut short counts as not proved). Left out when the
    /// run finished within its budget.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub budget_exhausted: bool,
    /// The 1-based steps the budget left no time to start (`status: "skipped"` in `steps`).
    /// `--write` writes nothing when any step was skipped. Left out when none was.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped_steps: Vec<usize>,
    pub evidence: String,
}

/// Where a plan's text comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanInput {
    File(PathBuf),
    Text(String),
}

fn plan_text(input: &PlanInput) -> Result<String, CliError> {
    match input {
        PlanInput::Text(text) => Ok(text.clone()),
        PlanInput::File(path) => crate::reduce_keep::read_text(path, "plan file"),
    }
}

/// Apply a plan to the project in memory and prove the final state against the original. With
/// `write` (a folder only) the proven final state is written into the folder.
pub fn apply_plan(
    project: &Path,
    plan: &PlanInput,
    args: &StackArgs,
    max_seconds: Option<f64>,
    write: bool,
    schema: Option<&Path>,
) -> Result<Envelope<ApplyPlanOutput>, CliError> {
    apply_plan_with_schema(
        project,
        plan,
        args,
        max_seconds.map(FloatArg::from_f64).transpose()?,
        write,
        load_schema(schema)?.as_ref(),
    )
}

pub(crate) fn apply_plan_with_schema(
    project: &Path,
    plan: &PlanInput,
    args: &StackArgs,
    max_seconds: Option<FloatArg>,
    write: bool,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<ApplyPlanOutput>, CliError> {
    let text = plan_text(plan)?;
    if text.len() > MAX_PLAN_BYTES {
        return Err(bad_input(format!(
            "the plan exceeds the {MAX_PLAN_BYTES}-byte limit"
        )));
    }
    let document = parse_plan(&text).map_err(|e| input_error(e, "read the plan"))?;
    if args.keep.is_empty() && document.keep.is_empty() && !args.keep_args.has_keep_roots() {
        return Err(bad_args(format!(
            "{}, or put `keep` in the plan",
            crate::reduce_keep::NO_KEEP_ROOTS
        )));
    }
    let options = options(args, schema, max_seconds)?;
    let anchors = Anchors::new(args.repo.as_deref(), &[project]);
    let state = read_state(project, &anchors, schema, "project")?;
    if write && state.folder.is_none() {
        return Err(bad_args(
            "--write needs a project folder, not a git revision",
        ));
    }
    let inputs = PlanInputs {
        stand_ins: plan_stand_ins(&document, &args.stand_ins, &args.logical_tables)?,
    };
    let run: PlanRun = run_plan(state.files, &document, &args.keep, &options, &inputs)
        .map_err(|e| input_error(e, "apply the plan"))?;
    let verification = &run.verification;
    let mut notes = verification.notes.clone();
    let mut applied = false;
    if write {
        let folder = state.folder.as_deref().unwrap_or(project);
        match run.apply(folder) {
            Ok(()) => applied = true,
            Err(error) => notes.push(error.0),
        }
    }
    Ok(Envelope::new(
        Command::ApplyPlan,
        ApplyPlanOutput {
            source: state.source,
            applied,
            keep: verification.keep.clone(),
            verified: verification.verified(),
            verdict: verification.verdict().to_string(),
            steps: run.steps.iter().map(|s| s.to_json()).collect(),
            outputs: verification.outputs.iter().map(|o| o.to_json()).collect(),
            assumptions: verification.assumptions(),
            proof_outcome: verification.proof_outcome().to_string(),
            fact_dependencies: verification.fact_dependencies.clone(),
            fact_admission: verification.fact_admission.clone(),
            diagnostics: verification.diagnostics.clone(),
            actions: json!({"before": verification.actions_base, "after": verification.actions_head}),
            files: files_json(verification),
            changed_files: verification.files.iter().map(|f| f.path.clone()).collect(),
            diff: run.patch(),
            notes,
            stand_in_checks: run.stand_in_checks.clone(),
            stand_in_rewrites: run.stand_in_rewrites.clone(),
            timed_out: verification.timed_out,
            skipped_cycles: skipped_cycles_json(verification),
            usage_unmatched: verification.usage_unmatched.clone(),
            proof_cache: proof_cache_json(&options),
            budget_exhausted: run.budget_exhausted,
            skipped_steps: run.skipped_steps.clone(),
            evidence: EVIDENCE.to_string(),
        },
    ))
}

// ------------------------------------------------------------------------------- stand-ins

/// Read `kumosql/stand-in/v1` contracts (JSON or YAML, one per file) and header-less equivalence
/// files (`version: 1` and a `contracts` list) from files and folders (the `.json`, `.yaml` and
/// `.yml` files directly inside; a file in a folder that declares another `schema`, or none, or
/// holds a header-less FD spec, is skipped). An invalid contract is refused with the field that failed,
/// never a value from it. Two different contracts with one id are refused. Reads local files
/// only. A contract table written as a logical name of the run's `semantic.logical_tables` (see
/// [`crate::SemanticPaths::logical_tables`]) is replaced by the table it names.
pub fn load_stand_in_contracts(paths: &[PathBuf]) -> Result<Vec<StandInContract>, CliError> {
    crate::stand_ins::load_stand_ins(paths)
}

/// [`load_stand_in_contracts`] with the logical table names of `logical_tables` (files or folders
/// of semantic source documents with `source` and `table`, or mappings of name to table) instead
/// of the run's `semantic.logical_tables`; an empty list keeps the run's.
pub fn load_stand_in_contracts_with_logical_tables(
    paths: &[PathBuf],
    logical_tables: &[PathBuf],
) -> Result<Vec<StandInContract>, CliError> {
    crate::stand_ins::load_stand_ins_with_logical_tables(paths, logical_tables)
}

/// The contracts the `replace_stand_in` steps of `plan` read: those of `--stand-ins`, and those of
/// every path a step names (read relative to the current folder).
fn plan_stand_ins(
    plan: &PlanDocument,
    shared: &[PathBuf],
    logical_tables: &[PathBuf],
) -> Result<StandInContracts, CliError> {
    let mut contracts = StandInContracts {
        shared: load_stand_in_contracts_with_logical_tables(shared, logical_tables)?,
        ..StandInContracts::default()
    };
    for step in &plan.steps {
        if let PlanStep::ReplaceStandIn { stand_ins, .. } = step {
            for path in stand_ins {
                if !contracts.by_path.contains_key(path) {
                    let loaded = load_stand_in_contracts_with_logical_tables(
                        &[PathBuf::from(path)],
                        logical_tables,
                    )?;
                    contracts.by_path.insert(path.clone(), loaded);
                }
            }
        }
    }
    Ok(contracts)
}

// ---------------------------------------------------------------------------- plan-refactor

/// What `plan-refactor` takes besides the project.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlanRefactorArgs {
    /// The outputs, revision folder, compiled graph, keep rules, admission, proof timeout and
    /// stand-in contracts (`--stand-ins`), as for `apply-plan`.
    pub stack: StackArgs,
    /// A `kumosql/cube-plan-request/v1` file for the cube stage; without one the outputs are the
    /// project's aggregate models.
    pub cube_request: Option<PathBuf>,
    /// Existing cubes by schema glob, name glob or tag.
    pub existing_schemas: Vec<String>,
    pub existing_names: Vec<String>,
    pub existing_tags: Vec<String>,
    /// A YAML convention file for the new cube models.
    pub conventions: Option<PathBuf>,
    /// Tag to when it runs (`HH:MM` or a daily cron expression).
    pub schedules: BTreeMap<String, String>,
    /// The wall-clock budget of the whole run, in seconds: one deadline shared by every stage,
    /// every proof and the final run (see `PlanRefactorOutput::budget_exhausted`). It also bounds
    /// each reduction's search, as before. Without it each reduction's search has 300 seconds and
    /// the run has no overall deadline.
    pub max_seconds: Option<FloatArg>,
    /// Also rank the read-only checks that would unlock more refactors of the original project
    /// (`--suggest-tests`), in the time the stages leave. The run's own project, compiled graph,
    /// stand-in contracts and deadline are used; `repo`, `compiled`, `stand_ins`, `request` and
    /// `max_seconds` of these arguments are ignored. `None` is off.
    pub suggest_tests: Option<crate::SuggestTestsArgs>,
}

/// The result of `kumosql plan-refactor`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlanRefactorOutput {
    pub source: SnapshotSource,
    /// Always false: a dry run never writes.
    pub applied: bool,
    /// The generated `kumosql/plan/v1` plan (`kumosql apply-plan --plan -` reads it), or null when
    /// no stage changed the project.
    pub plan: Option<Value>,
    pub keep: Vec<String>,
    /// The tables of the usage exports, kept like outputs.
    pub usage_exports: Vec<String>,
    pub verified: bool,
    pub verdict: String,
    /// Each stage: whether it went into the plan, and why not.
    pub stages: Vec<Value>,
    pub steps: Vec<Value>,
    pub outputs: Vec<Value>,
    pub assumptions: Vec<String>,
    /// As for [`ApplyPlanOutput::proof_outcome`].
    pub proof_outcome: String,
    /// As for [`ApplyPlanOutput::fact_dependencies`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fact_dependencies: Vec<Value>,
    /// What the run let proofs rest on (as for `reduce`).
    pub fact_admission: Value,
    pub diagnostics: Vec<String>,
    pub actions: Value,
    pub files: Vec<Value>,
    pub changed_files: Vec<String>,
    pub diff: String,
    pub notes: Vec<String>,
    /// Every stand-in contract that was not applied, with typed reasons and its read-only check
    /// query (built from the contract alone).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stand_in_checks: Vec<Value>,
    /// Every reader moved onto a canonical table, as for [`ApplyPlanOutput::stand_in_rewrites`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stand_in_rewrites: Vec<Value>,
    /// Dependency cycles no kept output reads, as for [`VerifyOutput::skipped_cycles`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped_cycles: Vec<Value>,
    /// The tables of `--usage` that are no action of the project: nothing is kept for their
    /// readers.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub usage_unmatched: Vec<String>,
    /// What the proof cache did, when one was given: `{lookups, hits, misses, stored, hit_rate}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proof_cache: Option<Value>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub timed_out: bool,
    /// The `--max-seconds` budget ran out: the plan is partial and best effort. Stages it left no
    /// time for are in `skipped_stages`; a stage it cut short has `reason: "budget_exhausted"`.
    /// Left out when the run finished within its budget.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub budget_exhausted: bool,
    /// The stages the budget left no time to start, in order. Left out when none was skipped.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped_stages: Vec<String>,
    /// The changes that could not be proved and are left out of the plan:
    /// `{stage, step, after_steps, unproved, files, diff, checks}`, each check a query whose
    /// `violations` is 0 when that output's rows are unchanged. Left out when there is none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unproven: Vec<Value>,
    /// `--suggest-tests`: the body of a `kumosql/suggest-tests/v1` document for the original
    /// project, without its envelope and source. Left out without the flag.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_tests: Option<Value>,
    pub evidence: String,
}

fn json_of_file(path: &Path, role: &str) -> Result<Value, CliError> {
    let text = crate::reduce_keep::read_text(path, role)?;
    let request = crate::cube_plan::parse_cube_plan_request(&text)?;
    serde_json::to_value(request)
        .map_err(|_| CliError::new(crate::ErrorKind::Internal, "the request did not serialize"))
}

/// Plan an architectural refactoring of the project (dry run): stand-in replacement, shared
/// cubes, shared models and a dead-upstream sweep, each kept only when the final state still
/// proves every kept output and usage reader against the original. Writes nothing.
pub fn plan_refactor(
    project: &Path,
    args: &PlanRefactorArgs,
    schema: Option<&Path>,
) -> Result<Envelope<PlanRefactorOutput>, CliError> {
    plan_refactor_with_schema(project, args, load_schema(schema)?.as_ref())
}

pub(crate) fn plan_refactor_with_schema(
    project: &Path,
    args: &PlanRefactorArgs,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<PlanRefactorOutput>, CliError> {
    let stack = &args.stack;
    if stack.keep.is_empty() && !stack.keep_args.has_keep_roots() {
        return Err(bad_args(crate::reduce_keep::NO_KEEP_ROOTS));
    }
    let options = options(stack, schema, args.max_seconds)?;
    let anchors = Anchors::new(stack.repo.as_deref(), &[project]);
    let state = read_state(project, &anchors, schema, "project")?;
    let mut contracts = StandInContracts::default();
    for path in &stack.stand_ins {
        let key = path.to_string_lossy().into_owned();
        if let std::collections::btree_map::Entry::Vacant(entry) = contracts.by_path.entry(key) {
            entry.insert(load_stand_in_contracts_with_logical_tables(
                std::slice::from_ref(path),
                &stack.logical_tables,
            )?);
        }
    }
    let conventions = match &args.conventions {
        Some(path) => Some(
            serde_json::to_value(crate::parity_analysis::load_conventions(path)?).map_err(
                |_| {
                    CliError::new(
                        crate::ErrorKind::Internal,
                        "the conventions did not serialize",
                    )
                },
            )?,
        ),
        None => None,
    };
    let inputs = PlanRefactorInputs {
        stand_ins: contracts,
        cube_request: args
            .cube_request
            .as_deref()
            .map(|p| json_of_file(p, "cube plan request"))
            .transpose()?,
        existing_schemas: args.existing_schemas.clone(),
        existing_names: args.existing_names.clone(),
        existing_tags: args.existing_tags.clone(),
        conventions,
        schedules: args.schedules.clone(),
    };
    let original = args.suggest_tests.as_ref().map(|_| state.files.clone());
    let planned = run_plan_refactor(state.files, &stack.keep, &options, &inputs)
        .map_err(|e| input_error(e, "plan a refactoring"))?;
    let run = &planned.run;
    let suggested_tests = match (&args.suggest_tests, original) {
        (Some(suggest), Some(files)) => {
            let mut suggest = suggest.clone();
            if suggest.usage.is_empty() {
                suggest.usage = args.stack.keep_args.usage.clone();
            }
            Some(crate::suggest_tests::for_plan(
                files,
                &suggest,
                &inputs.stand_ins,
                &run.stand_in_checks,
                &options,
                schema,
            )?)
        }
        _ => None,
    };
    let verification = &run.verification;
    let mut usage_exports: Vec<String> = Vec::new();
    for usage in &options.keep_policy.usage {
        if !usage_exports.contains(&usage.table) {
            usage_exports.push(usage.table.clone());
        }
    }
    let mut notes = planned.notes.clone();
    if !usage_exports.is_empty() && planned.plan.is_some() {
        notes.push(
            "apply-plan reads the same --usage exports again: the plan names the outputs, not the exports"
                .into(),
        );
    }
    Ok(Envelope::new(
        Command::PlanRefactor,
        PlanRefactorOutput {
            source: state.source,
            applied: false,
            plan: planned
                .plan
                .as_ref()
                .map(|p| serde_json::to_value(p).unwrap_or(Value::Null)),
            keep: verification.keep.clone(),
            usage_exports,
            verified: verification.verified(),
            verdict: verification.verdict().to_string(),
            stages: planned.stages.clone(),
            steps: run.steps.iter().map(|s| s.to_json()).collect(),
            outputs: verification.outputs.iter().map(|o| o.to_json()).collect(),
            assumptions: verification.assumptions(),
            proof_outcome: verification.proof_outcome().to_string(),
            fact_dependencies: verification.fact_dependencies.clone(),
            fact_admission: verification.fact_admission.clone(),
            diagnostics: verification.diagnostics.clone(),
            actions: json!({"before": verification.actions_base, "after": verification.actions_head}),
            files: files_json(verification),
            changed_files: verification.files.iter().map(|f| f.path.clone()).collect(),
            diff: run.patch(),
            notes,
            stand_in_checks: run.stand_in_checks.clone(),
            stand_in_rewrites: run.stand_in_rewrites.clone(),
            skipped_cycles: skipped_cycles_json(verification),
            usage_unmatched: verification.usage_unmatched.clone(),
            proof_cache: proof_cache_json(&options),
            timed_out: verification.timed_out,
            budget_exhausted: planned.budget_exhausted,
            skipped_stages: planned.skipped_stages.clone(),
            unproven: planned.unproven.clone(),
            suggested_tests,
            evidence: EVIDENCE.to_string(),
        },
    ))
}
