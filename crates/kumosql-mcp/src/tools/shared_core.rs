//! `shared_core`: models that repeat one core of joins and derived columns, and the base they
//! could share.
//!
//! Strictly offline (`open_world: false`): prints SQL, never runs a query, never writes a file,
//! and never admits a rewrite into a proof. Every cluster is an unverified hypothesis.

use kumosql_refactor::shared_core_advice::{self, SharedCoresOptions};
use kumosql_refactor::test_advice::Budget;
use serde_json::{json, Value};

use super::suggest_tests::{
    load_contracts, load_schema, DEFAULT_MAX_SECONDS, MAX_SECONDS_CAP, MAX_TOP,
};
use crate::answer::{plural, Answer, Listing, ToolError};
use crate::json::J;
use crate::project::Project;
use crate::registry::{boolean, integer, number, string, strings, Args, Tool};
use crate::tools::PAGE;

/// Default cluster limit for an MCP call.
pub const DEFAULT_TOP: usize = 10;

pub fn tool() -> Tool {
    Tool {
        name: "shared_core",
        title: "Find models that repeat one core",
        description: "Finds models of the loaded project that repeat the same joins and derived columns, \
and proposes per group the one base they could read instead (an existing model, or a new unfiltered \
core), what each consumer keeps on top (filters, date ranges, grain and extra columns are residuals, \
never blockers), and a check that compares each rewrite with that model's own old query. Actionable clusters \
rank first, then by repeated logic removed. Every cluster is an unverified hypothesis. Strictly offline: returns SQL, \
never runs a query and never writes a file.",
        properties: vec![
            (
                "top",
                integer("Most clusters to return (1 to 100, default 10)."),
            ),
            (
                "min_models",
                integer("The fewest models that make a cluster (2 to 100, default 2)."),
            ),
            (
                "discover_stand_ins",
                boolean("Also read confident discovered stand-in pairs as one table (default true)."),
            ),
            (
                "max_seconds",
                number("Wall-clock budget in seconds (default 20, capped at 120)."),
            ),
            (
                "include_sql",
                boolean("Include base sql, rewrite_sql and check_sql (default true)."),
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

/// Drop the generated SQL from a cluster, keeping everything else.
fn strip_sql(cluster: &mut Value) {
    if let Some(base) = cluster.get_mut("base").and_then(Value::as_object_mut) {
        base.remove("sql");
    }
    if let Some(consumers) = cluster.get_mut("consumers").and_then(Value::as_array_mut) {
        for consumer in consumers.iter_mut().filter_map(Value::as_object_mut) {
            consumer.remove("rewrite_sql");
            consumer.remove("check_sql");
        }
    }
}

fn run(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    if p.root().is_none() {
        let mut answer = Answer::new("shared_core needs a project folder.");
        answer.unknown("shared_core", "needs a project folder");
        answer.next("Start the server with a Dataform project folder, or run `kumosql shared-core PROJECT_DIR`.");
        return Ok(answer);
    }
    let top = args
        .int("top")
        .map(|v| v.clamp(1, MAX_TOP as i64) as usize)
        .unwrap_or(DEFAULT_TOP);
    let min_models = args
        .int("min_models")
        .map(|v| v.clamp(2, 100) as usize)
        .unwrap_or(2);
    let max_seconds = args.num("max_seconds").unwrap_or(DEFAULT_MAX_SECONDS);
    if !max_seconds.is_finite() || max_seconds <= 0.0 {
        return Err(ToolError::new("max_seconds must be a positive number"));
    }
    let max_seconds = max_seconds.min(MAX_SECONDS_CAP);
    let include_sql = args.bool("include_sql").unwrap_or(true);
    let contracts = load_contracts(p, args)?;
    let schema = load_schema(p, args)?;
    let options = SharedCoresOptions {
        top,
        min_models,
        stand_ins: &contracts,
        discover_stand_ins: args.bool("discover_stand_ins").unwrap_or(true),
        budget: Budget::from_max_seconds(Some(max_seconds)),
        schema: schema.as_ref(),
        ..SharedCoresOptions::default()
    };
    let report = shared_core_advice::suggest_shared_cores(&p.pipeline, &options);
    let items: Vec<J> = report
        .clusters
        .iter()
        .map(|cluster| {
            let mut value = serde_json::to_value(cluster).unwrap_or(Value::Null);
            if !include_sql {
                strip_sql(&mut value);
            }
            J::from(value)
        })
        .collect();
    let mut answer = Answer::new(format!(
        "Found {} shared core{} ({} shown){}.",
        report.total,
        plural(report.total),
        report.shown,
        if report.partial {
            " (partial: time budget ran out)"
        } else {
            ""
        }
    ));
    answer.field("executed", json!(false));
    answer.count("total", report.total);
    answer.count("shown", report.shown);
    answer.count("models_analyzed", report.models_analyzed);
    answer.field("partial", json!(report.partial));
    answer.list(
        "clusters",
        Listing::page(&items, args.offset(), PAGE).primary(),
    );
    if !report.pass_through_ctes.is_empty() {
        let ctes: Vec<J> = report
            .pass_through_ctes
            .iter()
            .map(|c| J::from(serde_json::to_value(c).unwrap_or(Value::Null)))
            .collect();
        answer.list(
            "pass_through_ctes",
            Listing::page(&ctes, 0, PAGE).cut_first(),
        );
    }
    if !report.notes.is_empty() {
        let notes: Vec<J> = report.notes.iter().map(|n| J::from(json!(n))).collect();
        answer.list("notes", Listing::page(&notes, 0, PAGE).cut_first());
    }
    answer.next(
        "Run each consumer's check_sql in your own BigQuery project (zero violations means the rewrite matches that model's own old query); until then every cluster is a hypothesis.",
    );
    Ok(answer)
}
