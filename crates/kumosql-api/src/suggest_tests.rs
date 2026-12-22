//! `kumosql suggest-tests`: [`kumosql_refactor::test_advice`] over a Dataform project.
//!
//! Ranks read-only BigQuery checks by how many proven refactors they would unlock. Strictly
//! offline: it prints SQL and draft contracts, never runs a query, never writes a file, and never
//! admits a recommendation into a proof.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use kumosql_pipeline::{Pipeline, SchemaFile};
use kumosql_refactor::shared_models::{is_project_file, read_project_files};
use kumosql_refactor::test_advice::{
    self, Budget, Limits, PremiseKey, Recommendation, RecommendationKind, SuggestTests,
    SuggestTestsOptions, COLLECTORS,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::cost_options::CostOptions;
use crate::git_input::{load_side, Anchors, SnapshotSource};
use crate::parity_analysis::{
    bad_args, bad_input, key_check_sql_with_schema, parse_timeout, reconcile_sql_with_schema,
    FloatArg, ReconcileMapping,
};
use crate::{load_schema, CliError, Command, Envelope};

/// The `schema` member of a `--request` document.
pub const SUGGEST_TESTS_REQUEST_SCHEMA_ID: &str = "kumosql/suggest-tests-request/v1";

/// The JSON Schema (draft 2020-12) of a `--request` document, as shipped in
/// `schemas/v1/requests/suggest-tests-request.schema.json`.
pub const SUGGEST_TESTS_REQUEST_SCHEMA: &str =
    include_str!("../schemas/v1/requests/suggest-tests-request.schema.json");

/// The largest `--top`.
pub const MAX_TOP: usize = 200;

const EVIDENCE: &str = "static: ranked from the project's conditional proofs and stand-in hypotheses; nothing was run, written or admitted into a proof";

/// What `suggest-tests` takes besides the project. Options left out come from the `--request`
/// document, then from the defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SuggestTestsArgs {
    /// A folder inside the git repository that a revision is read from.
    pub repo: Option<PathBuf>,
    /// A compiled Dataform graph of the project.
    pub compiled: Option<PathBuf>,
    /// Consumer usage exports: a check that unlocks models many consumers read ranks higher.
    pub usage: Vec<PathBuf>,
    /// Statistics exports and rates: a check that unlocks models with many stored bytes ranks
    /// higher.
    pub cost: CostOptions,
    /// `kumosql/stand-in/v1` contracts: their pairs are not discovered again, and those the
    /// stand-in pass refuses for want of a passing check are ranked.
    pub stand_ins: Vec<PathBuf>,
    /// A `kumosql/suggest-tests-request/v1` document.
    pub request: Option<PathBuf>,
    /// How many recommendations to show (default 20, at most 200).
    pub top: Option<usize>,
    /// Only these kinds (`stand_in_candidate`, `model_overlap_candidate`, `uniqueness_check`,
    /// `not_null_check`, `fd_check`, `scope_check`).
    pub kinds: Vec<String>,
    /// The confidence a discovered stand-in pair needs (default 0.5).
    pub min_confidence: Option<FloatArg>,
    /// Whether to look for stand-in pairs (default true).
    pub discover_stand_ins: Option<bool>,
    /// The wall-clock budget, in seconds: past it the result is `partial`.
    pub max_seconds: Option<FloatArg>,
    /// A time limit for each proof, in seconds.
    pub timeout_seconds: Option<FloatArg>,
    /// The smallest model (in syntax nodes) compared for near duplicates (default 12).
    pub min_nodes: Option<usize>,
    /// Only these collectors (see [`COLLECTORS`]).
    pub collectors: Vec<String>,
}

/// The body of a `kumosql/suggest-tests/v1` document.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SuggestTestsOutput {
    pub source: SnapshotSource,
    /// Always false: nothing ran against a warehouse.
    pub executed: bool,
    pub recommendations: Vec<Recommendation>,
    /// How many recommendations are shown.
    pub shown: usize,
    /// How many there were before `--top`.
    pub total: usize,
    pub unverifiable: Vec<Value>,
    pub prerequisites: Vec<Value>,
    pub collected: BTreeMap<String, Value>,
    pub skipped: BTreeMap<String, usize>,
    pub partial: bool,
    pub notes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stand_in_discovery: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_overlap: Option<Value>,
    pub evidence: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestDocument {
    schema: String,
    top: Option<usize>,
    kinds: Option<Vec<String>>,
    min_confidence: Option<f64>,
    discover_stand_ins: Option<bool>,
    max_seconds: Option<f64>,
    timeout_seconds: Option<f64>,
    min_nodes: Option<usize>,
    collectors: Option<Vec<String>>,
    limits: Option<RequestLimits>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestLimits {
    max_pairs: Option<usize>,
    max_partners_per_root: Option<usize>,
    max_readers_per_root: Option<usize>,
    max_merge_proofs: Option<usize>,
    max_folds: Option<usize>,
}

fn read_request(path: &Path) -> Result<RequestDocument, CliError> {
    let text = crate::reduce_keep::read_text(path, "request")?;
    let document: RequestDocument = serde_json::from_str(&text).map_err(|e| {
        bad_input(format!(
            "the request is not a {SUGGEST_TESTS_REQUEST_SCHEMA_ID} document (line {}, column {})",
            e.line(),
            e.column()
        ))
    })?;
    if document.schema != SUGGEST_TESTS_REQUEST_SCHEMA_ID {
        return Err(bad_input(format!(
            "the request's schema must be {SUGGEST_TESTS_REQUEST_SCHEMA_ID}"
        )));
    }
    Ok(document)
}

fn bounded(value: usize, low: usize, high: usize, name: &str) -> Result<usize, CliError> {
    if value < low || value > high {
        return Err(bad_args(format!("{name} must be between {low} and {high}")));
    }
    Ok(value)
}

/// The settled options: flags first, then the request, then the defaults.
struct Settled {
    top: usize,
    kinds: BTreeSet<RecommendationKind>,
    min_confidence: f64,
    discover_stand_ins: bool,
    max_seconds: Option<f64>,
    timeout: Option<std::time::Duration>,
    min_nodes: usize,
    collectors: BTreeSet<String>,
    limits: Limits,
}

fn settle(args: &SuggestTestsArgs) -> Result<Settled, CliError> {
    let request = match &args.request {
        Some(path) => read_request(path)?,
        None => RequestDocument::default(),
    };
    let top = bounded(args.top.or(request.top).unwrap_or(20), 1, MAX_TOP, "--top")?;
    let kind_names = if args.kinds.is_empty() {
        request.kinds.clone().unwrap_or_default()
    } else {
        args.kinds.clone()
    };
    let kinds: BTreeSet<RecommendationKind> = if kind_names.is_empty() {
        RecommendationKind::ALL.into_iter().collect()
    } else {
        kind_names
            .iter()
            .flat_map(|k| k.split(','))
            .filter(|k| !k.trim().is_empty())
            .map(|k| {
                RecommendationKind::parse(k).ok_or_else(|| {
                    bad_args("--kinds takes stand_in_candidate, model_overlap_candidate, uniqueness_check, not_null_check, fd_check and scope_check")
                })
            })
            .collect::<Result<_, _>>()?
    };
    let min_confidence = args
        .min_confidence
        .map(FloatArg::get)
        .or(request.min_confidence)
        .unwrap_or(0.5);
    if !(0.0..=1.0).contains(&min_confidence) {
        return Err(bad_args("--min-confidence must be between 0 and 1"));
    }
    let max_seconds = args.max_seconds.map(FloatArg::get).or(request.max_seconds);
    if let Some(max) = max_seconds {
        if !max.is_finite() || max <= 0.0 || max > 3600.0 {
            return Err(bad_args(
                "--max-seconds must be a positive number up to 3600",
            ));
        }
    }
    let timeout_seconds = match args.timeout_seconds {
        Some(v) => Some(v),
        None => request
            .timeout_seconds
            .map(FloatArg::from_f64)
            .transpose()?,
    };
    let timeout = parse_timeout(timeout_seconds, "--timeout-seconds")?;
    let min_nodes = bounded(
        args.min_nodes.or(request.min_nodes).unwrap_or(12),
        1,
        100_000,
        "--min-nodes",
    )?;
    let collector_names = if args.collectors.is_empty() {
        request.collectors.clone().unwrap_or_default()
    } else {
        args.collectors.clone()
    };
    let collectors: BTreeSet<String> = if collector_names.is_empty() {
        COLLECTORS.iter().map(|c| c.to_string()).collect()
    } else {
        collector_names
            .iter()
            .flat_map(|c| c.split(','))
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(|c| {
                if COLLECTORS.contains(&c) {
                    Ok(c.to_string())
                } else {
                    Err(bad_args(format!(
                        "--collectors takes {}",
                        COLLECTORS.join(", ")
                    )))
                }
            })
            .collect::<Result<_, _>>()?
    };
    let mut limits = Limits::default();
    if let Some(l) = &request.limits {
        if let Some(v) = l.max_pairs {
            limits.max_pairs = bounded(v, 1, 100_000, "limits.max_pairs")?;
        }
        if let Some(v) = l.max_partners_per_root {
            limits.max_partners_per_root = bounded(v, 1, 1000, "limits.max_partners_per_root")?;
        }
        if let Some(v) = l.max_readers_per_root {
            limits.max_readers_per_root = bounded(v, 1, 1000, "limits.max_readers_per_root")?;
        }
        if let Some(v) = l.max_merge_proofs {
            limits.max_merge_proofs = bounded(v, 0, 10_000, "limits.max_merge_proofs")?;
        }
        if let Some(v) = l.max_folds {
            limits.max_folds = bounded(v, 0, 10_000, "limits.max_folds")?;
        }
    }
    Ok(Settled {
        top,
        kinds,
        min_confidence,
        discover_stand_ins: args
            .discover_stand_ins
            .or(request.discover_stand_ins)
            .unwrap_or(true),
        max_seconds,
        timeout,
        min_nodes,
        collectors,
        limits,
    })
}

/// Below this much remaining time after `plan-refactor` stages, skip `suggest-tests` immediately
/// so reloading the pipeline does not overrun `--max-seconds`.
const PLAN_SUGGEST_MIN_REMAINING: std::time::Duration = std::time::Duration::from_millis(10);

fn skipped_plan_section(note: &str) -> Value {
    json!({
        "executed": false, "recommendations": [], "shown": 0, "total": 0,
        "unverifiable": [], "prerequisites": [], "collected": {}, "skipped": {},
        "partial": true, "notes": [note], "evidence": EVIDENCE,
    })
}

/// Rank the read-only checks that would unlock the most refactors of a project.
pub fn suggest_tests(
    project: &Path,
    args: &SuggestTestsArgs,
    schema: Option<&Path>,
) -> Result<Envelope<SuggestTestsOutput>, CliError> {
    suggest_tests_with_schema(project, args, load_schema(schema)?.as_ref())
}

pub(crate) fn suggest_tests_with_schema(
    project: &Path,
    args: &SuggestTestsArgs,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<SuggestTestsOutput>, CliError> {
    let settled = settle(args)?;
    let budget = Budget::from_max_seconds(settled.max_seconds);
    let anchors = Anchors::new(args.repo.as_deref(), &[project]);
    let side = load_side(project, &anchors, schema, args.compiled.as_deref())?;
    let files: BTreeMap<String, String> = match (&side.root, &side.texts) {
        (Some(root), _) => read_project_files(root),
        (None, Some(texts)) => texts
            .iter()
            .filter(|(path, _)| is_project_file(path))
            .map(|(p, t)| (p.clone(), t.clone()))
            .collect(),
        (None, None) => BTreeMap::new(),
    };
    let contracts = crate::stand_ins::load_stand_ins(&args.stand_ins)?;
    let usage = crate::usage_input::load_usage_opt(&args.usage)?;
    let cost = args.cost.context()?;
    let consumers = usage.as_ref().map(|usage| {
        move |table: &str| -> Vec<(String, f64)> {
            usage
                .readers_of(table)
                .into_iter()
                .map(|r| {
                    (
                        format!("{}\0{}", r.consumer.kind, r.consumer.name),
                        r.read.frequency.unwrap_or(1) as f64,
                    )
                })
                .collect()
        }
    });
    let bytes = cost
        .as_ref()
        .map(|cost| move |table: &str| cost.stats.get(table).and_then(|s| s.bytes));
    let defaults = SuggestTestsOptions::default();
    let options = SuggestTestsOptions {
        top: settled.top,
        kinds: settled.kinds,
        min_confidence: settled.min_confidence,
        discover_stand_ins: settled.discover_stand_ins,
        stand_ins: &contracts,
        collectors: settled.collectors,
        min_nodes: settled.min_nodes,
        timeout: settled.timeout,
        budget,
        schema,
        limits: settled.limits,
        consumers: consumers
            .as_ref()
            .map(|f| f as &dyn Fn(&str) -> Vec<(String, f64)>),
        bytes: bytes.as_ref().map(|f| f as &dyn Fn(&str) -> Option<u64>),
        admission: defaults.admission,
    };
    let result = test_advice::suggest_tests(&side.pipeline, &files, &options);
    let mut body = output_with_budget(side.source, result, schema, budget);
    restore_masked(&side.pipeline, &mut body);
    Ok(Envelope::new(Command::SuggestTests, body))
}

/// Name masked Dataform expressions by their text in every part of the body, after the extra
/// checks have been built from the names the pipeline uses.
fn restore_masked(pipeline: &Pipeline, body: &mut SuggestTestsOutput) {
    use std::mem::take;
    body.recommendations = pipeline.restore_masked(take(&mut body.recommendations));
    body.unverifiable = pipeline.restore_masked(take(&mut body.unverifiable));
    body.prerequisites = pipeline.restore_masked(take(&mut body.prerequisites));
    body.collected = pipeline.restore_masked(take(&mut body.collected));
    body.notes = pipeline.restore_masked(take(&mut body.notes));
    body.stand_in_discovery = pipeline.restore_masked(take(&mut body.stand_in_discovery));
    body.model_overlap = pipeline.restore_masked(take(&mut body.model_overlap));
}

/// The command's body from a library result, with the `extra_checks` a schema allows.
pub(crate) fn output_with_budget(
    source: SnapshotSource,
    result: SuggestTests,
    schema: Option<&SchemaFile>,
    budget: Budget,
) -> SuggestTestsOutput {
    let mut notes = result.notes;
    let mut recommendations = result.recommendations;
    let mut skipped = result.skipped;
    let mut partial = result.partial;
    if let Some(schema) = schema {
        let total_recs = recommendations.len();
        for (i, recommendation) in recommendations.iter_mut().enumerate() {
            if budget.expired() {
                if !partial {
                    partial = true;
                    notes.push(test_advice::PARTIAL_NOTE.into());
                }
                *skipped.entry("extra_checks_deadline".into()).or_default() += total_recs - i;
                break;
            }
            if add_extra_checks(recommendation, schema, &mut notes, &budget) {
                if !partial {
                    partial = true;
                    notes.push(test_advice::PARTIAL_NOTE.into());
                }
                *skipped.entry("extra_checks_deadline".into()).or_default() += 1;
            }
        }
    }
    SuggestTestsOutput {
        source,
        executed: false,
        shown: recommendations.len(),
        recommendations,
        total: result.total,
        unverifiable: result.unverifiable,
        prerequisites: result.prerequisites,
        collected: result.collected,
        skipped,
        partial,
        notes,
        stand_in_discovery: result.stand_in_discovery,
        model_overlap: result.model_overlap,
        evidence: EVIDENCE.to_string(),
    }
}

/// The body of `plan-refactor`'s `suggested_tests`: the command's body without its envelope
/// and source.
pub(crate) fn plan_section_with_budget(
    result: SuggestTests,
    schema: Option<&SchemaFile>,
    budget: Budget,
) -> Value {
    let body = output_with_budget(SnapshotSource::folder(), result, schema, budget);
    let mut value = serde_json::to_value(&body).unwrap_or(Value::Null);
    if let Some(map) = value.as_object_mut() {
        map.remove("source");
    }
    value
}

fn key_check(table: &str, keys: &[String], schema: &SchemaFile) -> Result<String, CliError> {
    key_check_sql_with_schema(table, keys, None, &[], None, false, 5, Some(schema))
        .map(|e| e.report.sql)
}

fn reconcile(
    left: &str,
    right: &str,
    keys: &[String],
    schema: &SchemaFile,
) -> Result<String, CliError> {
    reconcile_sql_with_schema(
        left,
        right,
        keys,
        &[],
        false,
        5,
        false,
        FloatArg::from_f64(1e-12)?,
        FloatArg::from_f64(1e-9)?,
        None,
        None,
        None,
        &ReconcileMapping::default(),
        Some(schema),
    )
    .map(|e| e.report.sql)
}

/// Add reconcile and key-check SQL to a recommendation. A failure drops only that check, with a
/// note that names the recommendation, never a table or a value. Returns `true` if `budget`
/// expired before all checks for this recommendation were built.
fn add_extra_checks(
    recommendation: &mut Recommendation,
    schema: &SchemaFile,
    notes: &mut Vec<String>,
    budget: &Budget,
) -> bool {
    let mut planned: Vec<(&'static str, Result<String, CliError>)> = Vec::new();
    let mut expired = false;
    match (&recommendation.kind, &recommendation.premise) {
        (RecommendationKind::UniquenessCheck, Some(PremiseKey::Unique { table, columns })) => {
            if budget.expired() {
                return true;
            }
            planned.push(("key_check_sql", key_check(table, columns, schema)));
        }
        (RecommendationKind::StandInCandidate, _) => {
            let evidence = &recommendation.evidence;
            let stand_in = evidence["stand_in"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let canonical = evidence["canonical"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let keys: Vec<String> = evidence["keys"]["columns"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|k| k.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            if stand_in.is_empty() || canonical.is_empty() || keys.is_empty() {
                return false;
            }
            if budget.expired() {
                return true;
            }
            planned.push((
                "reconcile_sql",
                reconcile(&stand_in, &canonical, &keys, schema),
            ));
            if keys.iter().all(|k| !k.contains('=')) {
                if budget.expired() {
                    expired = true;
                } else {
                    planned.push(("key_check_sql", key_check(&stand_in, &keys, schema)));
                }
                if !expired && budget.expired() {
                    expired = true;
                } else if !expired {
                    planned.push((
                        "key_check_sql_canonical",
                        key_check(&canonical, &keys, schema),
                    ));
                }
            }
        }
        (RecommendationKind::ModelOverlapCandidate, _) => {
            let evidence = &recommendation.evidence;
            let models: Vec<String> = evidence["models"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|m| m.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let keys: Vec<String> = evidence["keys"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|k| k.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            if models.len() != 2 || keys.is_empty() {
                return false;
            }
            if budget.expired() {
                return true;
            }
            planned.push((
                "reconcile_sql",
                reconcile(&models[0], &models[1], &keys, schema),
            ));
            if keys.iter().all(|k| !k.contains('=')) {
                if budget.expired() {
                    expired = true;
                } else {
                    planned.push(("key_check_sql", key_check(&models[0], &keys, schema)));
                }
                if !expired && budget.expired() {
                    expired = true;
                } else if !expired {
                    planned.push((
                        "key_check_sql_canonical",
                        key_check(&models[1], &keys, schema),
                    ));
                }
            }
        }
        _ => {}
    }
    for (name, sql) in planned {
        match sql {
            Ok(sql) => recommendation
                .extra_checks
                .push(json!({"name": name, "sql": sql})),
            Err(error) => notes.push(format!(
                "{name} of {} was left out: {}",
                recommendation.id, error.message
            )),
        }
    }
    expired
}

/// `plan-refactor --suggest-tests`: rank the checks for the original project `files` in the time
/// the stages left under the run's deadline, adding the stand-in moves the stand-in stage refused
/// only for want of a passing check.
pub(crate) fn for_plan(
    files: BTreeMap<String, String>,
    args: &SuggestTestsArgs,
    stand_ins: &kumosql_refactor::project_reduction::stack::StandInContracts,
    stand_in_checks: &[Value],
    reduce: &kumosql_refactor::project_reduction::ReduceOptions,
    schema: Option<&SchemaFile>,
) -> Result<Value, CliError> {
    let settled = settle(&SuggestTestsArgs {
        request: None,
        max_seconds: None,
        ..args.clone()
    })?;
    let budget = Budget::until(reduce.deadline);
    if budget.expired()
        || budget
            .remaining()
            .is_some_and(|left| left < PLAN_SUGGEST_MIN_REMAINING)
    {
        return Ok(skipped_plan_section("no time left after the stages"));
    }
    let defaults = kumosql_pipeline::LoadOptions::default();
    let load = kumosql_pipeline::LoadOptions {
        source_schema: schema.map(SchemaFile::to_source_schema),
        compiled_graph: reduce.compiled_graph.clone(),
        generated_marker: reduce.generated_marker.clone(),
        generated_header_lines: reduce.generated_header_lines,
        compiled_targets: defaults.compiled_targets,
        limits: defaults.limits,
        warehouse_schema: defaults.warehouse_schema,
        cache: defaults.cache,
    };
    let pipeline = kumosql_pipeline::loader::load_from_files_with(&files, &load)
        .map_err(|_| bad_input("could not load the project to suggest tests"))?;
    if budget.expired() {
        return Ok(skipped_plan_section(
            "no time left after loading the project for test suggestions",
        ));
    }
    let mut contracts: Vec<kumosql_contracts::stand_in::StandInContract> = Vec::new();
    for contract in stand_ins
        .shared
        .iter()
        .chain(stand_ins.by_path.values().flatten())
    {
        if !contracts.iter().any(|c| c.id == contract.id) {
            contracts.push(contract.clone());
        }
    }
    let usage = crate::usage_input::load_usage_opt(&args.usage)?;
    let cost = args.cost.context()?;
    let consumers = usage.as_ref().map(|usage| {
        move |table: &str| -> Vec<(String, f64)> {
            usage
                .readers_of(table)
                .into_iter()
                .map(|r| {
                    (
                        format!("{}\0{}", r.consumer.kind, r.consumer.name),
                        r.read.frequency.unwrap_or(1) as f64,
                    )
                })
                .collect()
        }
    });
    let bytes = cost
        .as_ref()
        .map(|cost| move |table: &str| cost.stats.get(table).and_then(|s| s.bytes));
    let mut collectors = settled.collectors;
    // the plan's own stand-in stage already ran the contracts: its refusals are added below
    collectors.remove("supplied_stand_ins");
    let options = SuggestTestsOptions {
        top: settled.top,
        kinds: settled.kinds,
        min_confidence: settled.min_confidence,
        discover_stand_ins: settled.discover_stand_ins,
        stand_ins: &contracts,
        collectors,
        min_nodes: settled.min_nodes,
        timeout: settled.timeout.or(reduce.timeout),
        budget,
        schema,
        admission: reduce.admission,
        limits: settled.limits,
        consumers: consumers
            .as_ref()
            .map(|f| f as &dyn Fn(&str) -> Vec<(String, f64)>),
        bytes: bytes.as_ref().map(|f| f as &dyn Fn(&str) -> Option<u64>),
    };
    let result = test_advice::suggest_tests_for_plan(&pipeline, &files, stand_in_checks, &options);
    Ok(pipeline.restore_masked(plan_section_with_budget(result, schema, budget)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn for_plan_skips_immediately_when_budget_is_exhausted_or_near_zero() {
        let args = SuggestTestsArgs::default();
        let stand_ins = kumosql_refactor::project_reduction::stack::StandInContracts::default();
        for deadline in [
            Some(Instant::now()),
            Some(Instant::now() + Duration::from_millis(1)),
        ] {
            let reduce = kumosql_refactor::project_reduction::ReduceOptions {
                deadline,
                ..Default::default()
            };
            // Empty files would fail to load if for_plan did not short-circuit first.
            let out = for_plan(BTreeMap::new(), &args, &stand_ins, &[], &reduce, None)
                .expect("for_plan skips cleanly before reloading");
            assert_eq!(out["partial"], true);
            assert_eq!(out["executed"], false);
            assert_eq!(out["recommendations"], json!([]));
            assert_eq!(out["notes"], json!(["no time left after the stages"]));
        }
    }

    #[test]
    fn output_with_budget_stops_extra_checks_when_expired() {
        let schema: SchemaFile = serde_json::from_value(json!({
            "tables": {
                "p.raw.orders": [{"name": "id", "type": "INT64"}]
            }
        }))
        .unwrap();
        let premise = PremiseKey::Unique {
            table: "p.raw.orders".into(),
            columns: vec!["id".into()],
        };
        let rec = Recommendation {
            id: "t-0000000000000001".into(),
            kind: RecommendationKind::UniquenessCheck,
            title: premise.title(),
            score: 1.0,
            confidence: 1.0,
            score_breakdown: json!({}),
            evidence: json!({}),
            unlocks: test_advice::Unlocks::default(),
            check_sql: premise.check_sql().unwrap(),
            expect: "violations = 0".into(),
            extra_checks: Vec::new(),
            draft_contract: None,
            premise: Some(premise),
        };
        let result = SuggestTests {
            recommendations: vec![rec],
            total: 1,
            unverifiable: Vec::new(),
            prerequisites: Vec::new(),
            collected: BTreeMap::new(),
            skipped: BTreeMap::new(),
            partial: false,
            notes: Vec::new(),
            stand_in_discovery: None,
            model_overlap: None,
        };
        let expired = Budget::until(Some(Instant::now()));
        let out = output_with_budget(SnapshotSource::folder(), result, Some(&schema), expired);
        assert!(out.partial);
        assert!(out.recommendations[0].extra_checks.is_empty());
        assert_eq!(out.skipped.get("extra_checks_deadline"), Some(&1));
        assert!(out.notes.iter().any(|n| n == test_advice::PARTIAL_NOTE));
    }
}
