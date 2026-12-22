//! `cube_plan`: plan shared intermediate cubes for the outputs of `kumosql/output-spec/v1` specs
//! over a Malloy model, the same plan as `kumosql cube-plan --outputs`.
//!
//! The planner itself lives above this crate ([`crate::CubePlanner`],
//! `kumosql_api::mcp_cube_planner`); this tool checks the arguments, resolves every path inside
//! the permitted folders ([`super::semantic_files`]), fills what the call leaves out from the
//! configured semantic paths (`semantic.output_specs`, `semantic.models`) and turns the plan into
//! a bounded answer. It reads local files only; nothing is run or written.

use std::path::PathBuf;

use serde_json::Value;

use super::semantic_files as files;
use crate::answer::{plural, Answer, Listing, ToolError};
use crate::json::J;
use crate::project::{CubePlanCall, Project};
use crate::registry::{choice, string, strings, Args, Tool};
use crate::tools::PAGE;

/// The contract admission policies `policy` accepts.
pub const POLICIES: [&str; 4] = ["strict", "analysis", "contractual", "exploratory"];

pub fn tool() -> Tool {
    Tool {
        name: "cube_plan",
        title: "Plan shared cubes for output specs",
        description: "Plans shared intermediate cubes for the outputs of kumosql/output-spec/v1 specs over a \
Malloy model, as `kumosql cube-plan --outputs` does: which cube each output rolls up from, the share of \
the specs' measures planned, and a typed reason for each measure that is not. A flat spec (measures that \
inherit their row family, dimensions and roles from their source) also gets its products: layout, row \
families, KPIs, checks, assertions and SQL. Output specs and the models \
folder default to the configured semantic.output_specs and semantic.models. Paths are relative to the \
project folder (or inside a configured semantic path). Reads local files only; nothing is run or written.",
        properties: vec![
            (
                "outputs",
                strings("Output-spec files or folders (default: the configured semantic.output_specs). In a folder, files that declare neither `spec: kumosql/output-spec/v1` nor `version: 1` with `measures` are skipped."),
            ),
            (
                "model",
                string("The folder of .malloy files the specs' sources come from (default: the configured semantic.models)."),
            ),
            (
                "request",
                string("A kumosql/cube-plan-request/v1 file planned together with the specs."),
            ),
            (
                "contracts",
                string("A contract manifest (JSON or YAML) supplying column-agreement join shortcuts."),
            ),
            (
                "policy",
                choice(&POLICIES, "Admission policy for contracts (default contractual)."),
            ),
            (
                "schema",
                string("A table schema snapshot telling nested STRUCT.field paths from join aliases."),
            ),
        ],
        required: &[],
        open_world: false,
        run,
        assets: None,
    }
}

/// The call the planner gets: every path resolved inside the permitted folders, the rest from
/// the configured semantic paths.
pub fn call_of(p: &Project, args: &Args) -> Result<CubePlanCall, ToolError> {
    let semantic = files::defaults(p);
    let given = args.strings("outputs").unwrap_or_default();
    let outputs: Vec<PathBuf> = if given.is_empty() {
        if semantic.output_specs.is_empty() {
            return Err(ToolError::new("no output spec to plan").with_next(
                "Pass outputs=[...] with output-spec files or folders, or set semantic.output_specs in kumosql.yaml.",
            ));
        }
        semantic.output_specs.clone()
    } else {
        files::resolve_all(p, &given)?
    };
    let model = match args.str("model") {
        Some(given) => files::resolve(p, given)?,
        None => semantic.models.clone().ok_or_else(|| {
            ToolError::new("no Malloy models folder to plan over").with_next(
                "Pass model=... (the folder of .malloy files), or set semantic.models in kumosql.yaml.",
            )
        })?,
    };
    let optional = |name: &str| -> Result<Option<PathBuf>, ToolError> {
        args.str(name)
            .map(|given| files::resolve(p, given))
            .transpose()
    };
    Ok(CubePlanCall {
        outputs,
        model,
        ignore: semantic.ignore.clone(),
        request: optional("request")?,
        contracts: optional("contracts")?,
        policy: args.str("policy").map(str::to_string),
        schema: optional("schema")?,
    })
}

fn run(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    let call = call_of(p, args)?;
    let Some(planner) = p.inputs.cube_planner else {
        let mut answer = Answer::new("Cube planning is not available in this server.");
        answer.unknown(
            "cube_plan",
            "the host did not install a cube planner (kumosql_api::mcp_cube_planner)",
        );
        answer.next("Run `kumosql cube-plan --outputs ...` or `kumosql mcp call PROJECT cube_plan` instead.");
        return Ok(answer);
    };
    let plan = planner(&call).map_err(|message| {
        ToolError::new(crate::answer::clip(&message, 300))
            .with_next("Fix the output spec or model named in the error and call cube_plan again.")
    })?;
    Ok(answer_of(&plan, call.outputs.len()))
}

fn items(plan: &Value, key: &str) -> Vec<Value> {
    plan.get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// A bounded answer from a `kumosql/cube-plan/v1` report. SQL sketches are left out (the CLI
/// document has them); everything else is listed, cut item by item.
pub fn answer_of(plan: &Value, spec_paths: usize) -> Answer {
    let semantic = plan.get("semantic").cloned().unwrap_or(Value::Null);
    let count = |v: &Value, key: &str| v.get(key).and_then(Value::as_u64).unwrap_or(0) as usize;
    let measures_total = count(&semantic, "measures_total");
    let measures_covered = count(&semantic, "measures_covered");
    // covered, but by a query over the base tables: no cube holds them
    let from_base = count(&semantic, "measures_from_base_table");
    let from_base_note = match from_base {
        0 => String::new(),
        n => format!(" {n} of those read from the base tables, not from a cube."),
    };
    let cubes = items(plan, "intermediates");
    let outputs = items(plan, "outputs");
    let mut answer = Answer::new(format!(
        "Planned {} shared cube{} for {} output{}; {measures_covered} of {measures_total} spec measure{} covered.{from_base_note}",
        cubes.len(),
        plural(cubes.len()),
        outputs.len(),
        plural(outputs.len()),
        plural(measures_total),
    ));
    answer.count("cubes", cubes.len());
    answer.count("outputs", outputs.len());
    answer.count("measures_total", measures_total);
    answer.count("measures_covered", measures_covered);
    if from_base > 0 {
        answer.count("measures_from_base_table", from_base);
    }
    if let Some(share) = semantic.get("share_covered") {
        answer.field("share_covered", share.clone());
    }
    answer.count("output_spec_paths", spec_paths);
    for key in ["naive_cost", "planned_cost", "savings"] {
        if let Some(value) = plan.get(key) {
            answer.field(key, value.clone());
        }
    }
    let fields = |item: &Value, keys: &[&str]| {
        let mut out = serde_json::Map::new();
        for key in keys {
            if let Some(value) = item.get(*key) {
                out.insert((*key).to_string(), value.clone());
            }
        }
        out
    };
    let pick = |item: &Value, keys: &[&str]| J::from(Value::Object(fields(item, keys)));
    let cube_items: Vec<J> = cubes
        .iter()
        .map(|c| {
            let mut item = serde_json::Map::new();
            if let Some(id) = c.get("spec").and_then(|s| s.get("id")) {
                item.insert("id".into(), id.clone());
            }
            item.extend(fields(
                c,
                &["kind", "source", "serves", "estimated_rows", "cost"],
            ));
            J::from(Value::Object(item))
        })
        .collect();
    answer.list("cubes", Listing::page(&cube_items, 0, PAGE).primary());
    let output_items: Vec<J> = outputs
        .iter()
        .map(|o| pick(o, &["id", "source", "late_joins", "cost", "naive_cost"]))
        .collect();
    if !output_items.is_empty() {
        answer.list("outputs", Listing::page(&output_items, 0, PAGE).cut_first());
    }
    let uncovered: Vec<J> = items(&semantic, "measures")
        .into_iter()
        .filter(|m| m.get("covered").and_then(Value::as_bool) == Some(false))
        .map(J::from)
        .collect();
    if !uncovered.is_empty() {
        answer.list(
            "uncovered_measures",
            Listing::page(&uncovered, 0, PAGE).cut_first(),
        );
    }
    let refusals: Vec<J> = items(plan, "refusals")
        .iter()
        .map(|r| pick(r, &["target", "source", "reason", "code"]))
        .collect();
    if !refusals.is_empty() {
        answer.list("refusals", Listing::page(&refusals, 0, PAGE).cut_first());
    }
    if !uncovered.is_empty() {
        answer.next(
            "Each uncovered measure has a typed reason; fix the spec or the model and plan again.",
        );
    } else {
        answer.next(
            "Get the SQL sketches, or SQLX with --project DIR --emit-sqlx, from `kumosql cube-plan --outputs ...`.",
        );
    }
    answer
}
