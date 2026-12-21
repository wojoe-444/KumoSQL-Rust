//! `suggest_tests`: rank read-only BigQuery checks that unlock conditional refactors.
//!
//! Strictly offline (`open_world: false`): prints SQL and draft contracts, never runs a query,
//! never writes a file, and never admits a recommendation into a proof.

use std::collections::BTreeSet;
use std::path::PathBuf;

use kumosql_contracts::contract_files::read_stand_in_document;
use kumosql_contracts::stand_in::{StandInContract, STAND_IN_SCHEMA};
use kumosql_pipeline::SchemaFile;
use kumosql_refactor::shared_models::read_project_files;
use kumosql_refactor::test_advice::{
    self, Budget, Recommendation, RecommendationKind, SuggestTestsOptions,
};
use serde_json::{json, Map, Value};

use super::semantic_files as files;
use crate::answer::{plural, Answer, Listing, ToolError};
use crate::json::J;
use crate::project::Project;
use crate::registry::{boolean, integer, number, string, strings, Args, Tool};
use crate::tools::PAGE;

/// Default wall-clock budget for an MCP call, in seconds.
pub const DEFAULT_MAX_SECONDS: f64 = 20.0;

/// Hard cap on `max_seconds` inside the MCP tool.
pub const MAX_SECONDS_CAP: f64 = 120.0;

/// Default recommendation limit for an MCP call.
pub const DEFAULT_TOP: usize = 10;

/// Hard cap on `top` inside the MCP tool.
pub const MAX_TOP: usize = 100;

pub fn tool() -> Tool {
    Tool {
        name: "suggest_tests",
        title: "Rank read-only checks that unlock refactors",
        description: "Ranks read-only BigQuery checks by how many conditional refactors they would unlock \
in the loaded project (model merges, shared-model extractions, near-duplicate supersets, folds, \
supplied stand-in contracts, discovered root/wrapper stand-in hypotheses, and model-level overlap \
hypotheses). Strictly offline: returns SQL and draft contracts, never runs a query, never writes a \
file, and never admits a hypothesis into a proof.",
        properties: vec![
            (
                "top",
                integer("Most recommendations to return (1 to 100, default 10)."),
            ),
            (
                "kinds",
                strings("Only these kinds: stand_in_candidate, model_overlap_candidate, uniqueness_check, not_null_check, fd_check, scope_check."),
            ),
            (
                "min_confidence",
                number("Minimum confidence for discovered stand-in and model-overlap hypotheses, from 0 to 1 (default 0.5)."),
            ),
            (
                "discover_stand_ins",
                boolean("Discover stand-in hypotheses between root tables and thin wrappers (default true)."),
            ),
            (
                "max_seconds",
                number("Wall-clock budget in seconds (default 20, capped at 120)."),
            ),
            (
                "min_nodes",
                integer("Smallest SELECT (in AST nodes) compared for near duplicates (default 12)."),
            ),
            (
                "include_sql",
                boolean("Include check_sql and draft_contract in each item (default true)."),
            ),
            (
                "stand_ins",
                strings("Stand-in contract files or folders relative to the project folder (default: configured semantic.contracts)."),
            ),
            (
                "schema",
                string("Optional table schema file relative to the project folder (default: server schema snapshot)."),
            ),
        ],
        required: &[],
        open_world: false,
        run,
        assets: None,
    }
}

pub(crate) fn load_contracts(p: &Project, args: &Args) -> Result<Vec<StandInContract>, ToolError> {
    let paths: Vec<PathBuf> = match args.strings("stand_ins") {
        Some(given) if !given.is_empty() => files::resolve_all(p, &given)?,
        _ => files::defaults(p).contracts.clone(),
    };
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let listed = files::list_documents(&paths)?;
    let mut contracts = Vec::new();
    for entry in listed {
        let text = files::read_text(&entry.path)?;
        let source = entry.path.to_string_lossy();
        if entry.in_folder {
            let declared = files::declared(&source, &text, "schema");
            if let Some(schema) = declared.as_deref() {
                if schema != STAND_IN_SCHEMA {
                    continue;
                }
            } else {
                continue;
            }
        }
        if let Ok(loaded) = read_stand_in_document(&source, &text) {
            for item in loaded {
                contracts.push(item.contract);
            }
        }
    }
    Ok(contracts)
}

pub(crate) fn load_schema(p: &Project, args: &Args) -> Result<Option<SchemaFile>, ToolError> {
    let path = match args.str("schema") {
        Some(given) => Some(files::resolve(p, given)?),
        None => p.settings.schema_snapshot.clone(),
    };
    match path {
        Some(path) => SchemaFile::load(&path)
            .map(Some)
            .map_err(|_| ToolError::new("could not read the schema file")),
        None => Ok(None),
    }
}

fn parse_kinds(args: &Args) -> Result<BTreeSet<RecommendationKind>, ToolError> {
    let Some(names) = args.strings("kinds") else {
        return Ok(RecommendationKind::ALL.into_iter().collect());
    };
    if names.is_empty() {
        return Ok(RecommendationKind::ALL.into_iter().collect());
    }
    let mut out = BTreeSet::new();
    for name in names {
        for part in name.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let kind = RecommendationKind::parse(part).ok_or_else(|| {
                ToolError::new(format!("unknown kind {part:?}")).with_next(
                    "Use stand_in_candidate, model_overlap_candidate, uniqueness_check, not_null_check, fd_check, or scope_check.",
                )
            })?;
            out.insert(kind);
        }
    }
    Ok(out)
}

fn recommendation_item(rec: &Recommendation, include_sql: bool) -> J {
    let mut map = Map::new();
    map.insert("id".into(), json!(rec.id));
    map.insert("kind".into(), json!(rec.kind));
    if let Some(premise) = &rec.premise {
        map.insert(
            "premise".into(),
            serde_json::to_value(premise).unwrap_or(Value::Null),
        );
    }
    map.insert("title".into(), json!(rec.title));
    map.insert("score".into(), json!(rec.score));
    map.insert("confidence".into(), json!(rec.confidence));
    map.insert(
        "unlocks".into(),
        serde_json::to_value(&rec.unlocks).unwrap_or(Value::Null),
    );
    map.insert("expect".into(), json!(rec.expect));
    if include_sql {
        map.insert("check_sql".into(), json!(rec.check_sql));
        if let Some(draft) = &rec.draft_contract {
            map.insert("draft_contract".into(), draft.clone());
        }
    }
    J::from(Value::Object(map))
}

fn run(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    let Some(root) = p.root() else {
        let mut answer = Answer::new("suggest_tests needs a project folder.");
        answer.unknown("suggest_tests", "needs a project folder");
        answer.next("Start the server with a Dataform project folder, or run `kumosql suggest-tests PROJECT_DIR`.");
        return Ok(answer);
    };
    let top = args
        .int("top")
        .map(|v| v.clamp(1, MAX_TOP as i64) as usize)
        .unwrap_or(DEFAULT_TOP);
    let kinds = parse_kinds(args)?;
    let min_confidence = args.num("min_confidence").unwrap_or(0.5);
    if !(0.0..=1.0).contains(&min_confidence) || !min_confidence.is_finite() {
        return Err(ToolError::new("min_confidence must be between 0 and 1"));
    }
    let discover_stand_ins = args.bool("discover_stand_ins").unwrap_or(true);
    let max_seconds = args.num("max_seconds").unwrap_or(DEFAULT_MAX_SECONDS);
    if !max_seconds.is_finite() || max_seconds <= 0.0 {
        return Err(ToolError::new("max_seconds must be a positive number"));
    }
    let max_seconds = max_seconds.min(MAX_SECONDS_CAP);
    let min_nodes = args
        .int("min_nodes")
        .map(|v| v.clamp(1, 100_000) as usize)
        .unwrap_or(12);
    let include_sql = args.bool("include_sql").unwrap_or(true);

    let contracts = load_contracts(p, args)?;
    let schema = load_schema(p, args)?;
    let project_files = read_project_files(root);
    let options = SuggestTestsOptions {
        top,
        kinds,
        min_confidence,
        discover_stand_ins,
        stand_ins: &contracts,
        min_nodes,
        budget: Budget::from_max_seconds(Some(max_seconds)),
        schema: schema.as_ref(),
        ..SuggestTestsOptions::default()
    };
    let report = test_advice::suggest_tests(&p.pipeline, &project_files, &options);
    let items: Vec<J> = report
        .recommendations
        .iter()
        .map(|rec| recommendation_item(rec, include_sql))
        .collect();
    let mut answer = Answer::new(format!(
        "Found {} check{} ({} shown){}.",
        report.total,
        plural(report.total),
        report.recommendations.len(),
        if report.partial {
            " (partial: time budget ran out)"
        } else {
            ""
        }
    ));
    answer.field("executed", json!(false));
    answer.count("total", report.total);
    answer.count("shown", report.recommendations.len());
    answer.field("partial", json!(report.partial));
    answer.list(
        "recommendations",
        Listing::page(&items, args.offset(), PAGE).primary(),
    );
    if !report.unverifiable.is_empty() {
        let unverifiable: Vec<J> = report.unverifiable.iter().cloned().map(J::from).collect();
        answer.list(
            "unverifiable",
            Listing::page(&unverifiable, 0, PAGE).cut_first(),
        );
    }
    if !report.prerequisites.is_empty() {
        let prerequisites: Vec<J> = report.prerequisites.iter().cloned().map(J::from).collect();
        answer.list(
            "prerequisites",
            Listing::page(&prerequisites, 0, PAGE).cut_first(),
        );
    }
    if !report.notes.is_empty() {
        let notes: Vec<J> = report.notes.iter().map(|n| J::from(json!(n))).collect();
        answer.list("notes", Listing::page(&notes, 0, PAGE).cut_first());
    }
    answer.next(
        "Run check_sql in your own BigQuery project (zero violations means it passes), then save draft_contract.document if it applies and pass it with --stand-ins and --admit data.",
    );
    Ok(answer)
}
