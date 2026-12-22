//! `report_map`: a SQL report model's columns mapped onto a Malloy model, with a draft `.malloy`
//! file and one comparison query ([`kumosql_refactor::report_mapping`]).
//!
//! Strictly offline (`open_world: false`): prints Malloy and SQL, never runs a query and never
//! writes a file.

use std::path::PathBuf;

use kumosql_analysis::report_map::{CandidateLabel, ColumnMap, DEFAULT_TOP};
use kumosql_refactor::report_mapping::{
    report_mapping, ReportMapping, ReportMappingOptions, DEFAULT_PROOF_TIMEOUT,
};
use serde_json::{json, Value};

use super::malloy::{inside_roots, malloy_folders};
use super::suggest_tests::load_schema;
use crate::answer::{clip, Answer, Listing, ToolError};
use crate::json::J;
use crate::project::Project;
use crate::registry::{boolean, integer, string, Args, Tool};
use crate::tools::PAGE;

/// The largest `top`.
const MAX_TOP: i64 = 20;

pub fn tool() -> Tool {
    Tool {
        name: "report_map",
        title: "Map a SQL report onto the Malloy model",
        description: "Which Malloy fields mean the same as the columns of a SQL report model? Returns per column a label \
(proven: the definitions are equal; likely: something differs or could not be read; no_measure_yet) with the ranked fields, \
differences and the check that settles each column that is not proven, a draft .malloy file that runs the report on the model \
(compiled and compared with the report), one read-only comparison query for your warehouse, and next steps. Proven is about \
definitions, not data. Pass include_sql=true and max_bytes=20000 for the compiled and comparison SQL. Never runs a query and \
never writes a file. Default folder: the server's --malloy folder.",
        properties: vec![
            ("report", string("The report model to map (its name or full key).")),
            (
                "models",
                string("A folder of .malloy files, relative to the project folder (or a --malloy folder). Default: the --malloy folder."),
            ),
            (
                "schema",
                string("Optional table schema file relative to the project folder (default: server schema snapshot). Needed for the comparison query."),
            ),
            (
                "top",
                integer("Ranked fields kept per column (1 to 20, default 3)."),
            ),
            (
                "include_sql",
                boolean("Include the draft's compiled SQL and the comparison query (default false)."),
            ),
        ],
        required: &["report"],
        open_world: false,
        run,
        assets: None,
    }
}

/// The model folder a call names, else the server's only `--malloy` folder.
fn model_folder(p: &Project, args: &Args) -> Result<PathBuf, ToolError> {
    let folders = malloy_folders(p);
    if let Some(given) = args.str("models") {
        if !p.load_saved_profiles_and_equivalences {
            return Err(
                ToolError::new("file paths are not available in offline mode")
                    .with_next("Start the server with --malloy DIR and leave models out."),
            );
        }
        return inside_roots(p, &folders, given)
            .filter(|path| path.is_dir())
            .ok_or_else(|| {
                ToolError::new("no such folder inside the project folder or a --malloy folder")
                    .with_next("Pass the folder of .malloy files relative to the project folder.")
            });
    }
    match folders.as_slice() {
        [one] => Ok(one.clone()),
        [] => p.inputs.semantic.models.clone().ok_or_else(|| {
            ToolError::new("no Malloy model folder").with_next(
                "Pass models=DIR (a folder inside the project), or start the server with --malloy DIR.",
            )
        }),
        _ => Err(ToolError::new("the server has several --malloy folders")
            .with_next("Pass models= with the one to map onto.")),
    }
}

/// One column as a row of the answer.
fn row(column: &ColumnMap) -> J {
    let mut map = serde_json::Map::new();
    map.insert("column".into(), json!(column.column));
    if let Some(branch) = column.branch {
        map.insert("branch".into(), json!(branch));
    }
    map.insert("label".into(), json!(column.label));
    let mut fields = column.candidates.iter();
    if let Some(first) = fields.next() {
        map.insert("field".into(), json!(first.field));
        if first.label != CandidateLabel::Proven && !first.differences.is_empty() {
            let shown: Vec<String> = first
                .differences
                .iter()
                .take(2)
                .map(|d| clip(d, 160))
                .collect();
            map.insert("differences".into(), json!(shown));
        }
    }
    let also: Vec<&str> = fields.map(|c| c.field.as_str()).collect();
    if !also.is_empty() {
        map.insert("also".into(), json!(also));
    }
    if let Some(suggested) = &column.suggested_malloy {
        map.insert("suggested_malloy".into(), json!(suggested.text));
    }
    if let Some(check) = &column.check {
        map.insert("check".into(), json!(clip(check, 400)));
    }
    J::from(Value::Object(map))
}

fn lines(items: &[String]) -> Vec<J> {
    items.iter().map(|s| J::from(json!(s))).collect()
}

fn run(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    if p.root().is_none() {
        let mut answer = Answer::new("report_map needs a project folder.");
        answer.unknown("report_map", "needs a project folder");
        answer.next("Start the server with a Dataform project folder, or run `kumosql report-map PROJECT_DIR`.");
        return Ok(answer);
    }
    let report = args
        .str("report")
        .ok_or_else(|| ToolError::new("report is required"))?;
    let top = args.int("top").unwrap_or(DEFAULT_TOP as i64);
    if !(1..=MAX_TOP).contains(&top) {
        return Err(ToolError::new("top must be between 1 and 20"));
    }
    let folder = model_folder(p, args)?;
    let schema = load_schema(p, args)?;
    let options = ReportMappingOptions {
        top: top as usize,
        schema: schema.as_ref(),
        malloy_ignore: &p.inputs.semantic.ignore,
        proof_timeout: DEFAULT_PROOF_TIMEOUT,
    };
    let mapping = report_mapping(&p.pipeline, report, &folder, &options)
        .map_err(|e| ToolError::new(clip(&e.to_string(), 300)))?;
    Ok(answer_of(&mapping, args))
}

fn answer_of(mapping: &ReportMapping, args: &Args) -> Answer {
    let include_sql = args.bool("include_sql").unwrap_or(false);
    let mut answer = Answer::new(mapping.headline.clone());
    answer.field("executed", json!(false));
    answer.field("report", json!(mapping.report));
    answer.count("proven", mapping.summary.proven);
    answer.count("likely", mapping.summary.likely);
    answer.count("no_measure_yet", mapping.summary.no_measure_yet);
    if !mapping.problems.is_empty() {
        let problems = lines(&mapping.problems);
        answer.list(
            "problems",
            Listing::page(&problems, 0, PAGE).must_show("problems"),
        );
    }
    let columns: Vec<J> = mapping.columns.iter().map(row).collect();
    answer.list(
        "columns",
        Listing::page(&columns, args.offset(), PAGE)
            .primary()
            .keep(1),
    );
    let draft = &mapping.draft;
    answer.field("draft_malloy", json!(mapping.draft_malloy));
    answer.field(
        "draft_check",
        json!({
            "compiles": draft.compiles,
            "grain": draft.grain.status,
            "equivalence": draft.equivalence.status,
            "equivalence_reason": clip(&draft.equivalence.reason, 200),
            "missing_columns": draft.columns.missing,
            "extra_columns": draft.columns.extra,
        }),
    );
    let reconciliation = &mapping.reconciliation;
    match &reconciliation.sql {
        Some(sql) => {
            let mut value = json!({
                "keys": reconciliation.keys,
                "left": reconciliation.left,
                "expect": reconciliation.expect,
                "notes": reconciliation.notes,
            });
            if include_sql {
                value["sql"] = json!(sql);
            }
            answer.field("reconciliation", value);
        }
        None => answer.field(
            "reconciliation",
            json!({
                "sql": null,
                "reason": reconciliation.reason,
                "missing_input": reconciliation.missing_input,
            }),
        ),
    }
    if include_sql {
        let compiled: Vec<J> = draft
            .runs
            .iter()
            .filter_map(|r| r.compiled_sql.as_ref())
            .map(|sql| J::from(json!(sql)))
            .collect();
        answer.list("draft_sql", Listing::page(&compiled, 0, PAGE).optional());
    }
    for warning in mapping.warnings.iter().take(3) {
        answer.unknown("part of the Malloy model", clip(warning, 160));
    }
    for step in &mapping.next_steps {
        answer.next(clip(step, 240));
    }
    if !include_sql {
        answer
            .next("Pass include_sql=true and max_bytes=20000 for the compiled and comparison SQL.");
    }
    answer
}
