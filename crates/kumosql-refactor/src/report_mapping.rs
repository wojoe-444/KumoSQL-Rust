//! `report-map`: the whole answer for one SQL report and a Malloy model.
//!
//! [`kumosql_analysis::report_map::map_report`] maps the report's columns. This module adds what
//! a reader needs to act on it: the draft compiled by `serve`'s checker
//! ([`kumosql_analysis::malloy_serving::check_serving`]), the one read-only query that compares
//! the report with the draft (the `reconcile-sql` planner) and a short list of next steps.
//!
//! Everything is read from the caller's project and files. Nothing is run or written.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use kumosql_analysis::malloy_serving::{
    check_serving, EquivalenceLevel, EquivalenceReport, RunReport, RunStatus, ServingInput,
    ServingReport, TypeMismatch, UnknownItem,
};
use kumosql_analysis::reconcile::{
    plan_reconcile_inputs, InputSpec, ReconcileOptions, SchemaExecutor,
};
use kumosql_analysis::report_map::{
    map_report, CandidateLabel, ColumnLabel, ColumnMap, ColumnRole, ReportMap, ReportMapError,
    ReportMapOptions, ReportMapSummary, Unmapped,
};
use kumosql_pipeline::malloy_check::import_loader;
use kumosql_pipeline::malloy_model::read_malloy_dir_ignoring;
use kumosql_pipeline::{Pipeline, SchemaFile};
use kumosql_sql::{Expr, GroupBy, GroupByItem, Literal, Query, SetExpr, Statement};
use serde::{Deserialize, Serialize};

use crate::pipeline_equivalence::inlined;

/// The name the draft is compiled under: its imports are relative to the Malloy folder.
const DRAFT_NAME: &str = "draft.malloy";
/// The time limit of the static equivalence attempt, when the caller gives none.
pub const DEFAULT_PROOF_TIMEOUT: Duration = Duration::from_secs(10);

/// How to answer.
#[derive(Debug, Clone, Copy)]
pub struct ReportMappingOptions<'a> {
    /// Ranked candidates kept per column (at least 1).
    pub top: usize,
    /// Column types and columns of the warehouse tables.
    pub schema: Option<&'a SchemaFile>,
    /// Globs of Malloy files left out of the model folder.
    pub malloy_ignore: &'a [String],
    /// The time limit of the static equivalence attempt.
    pub proof_timeout: Duration,
}

impl Default for ReportMappingOptions<'_> {
    fn default() -> Self {
        ReportMappingOptions {
            top: kumosql_analysis::report_map::DEFAULT_TOP,
            schema: None,
            malloy_ignore: &[],
            proof_timeout: DEFAULT_PROOF_TIMEOUT,
        }
    }
}

/// Why no answer can be given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportMappingError {
    Map(ReportMapError),
    /// The Malloy folder holds no source.
    NoSources,
}

impl std::fmt::Display for ReportMappingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReportMappingError::Map(e) => e.fmt(f),
            ReportMappingError::NoSources => f.write_str(
                "the Malloy folder holds no source: give the folder of the .malloy model files",
            ),
        }
    }
}

impl std::error::Error for ReportMappingError {}

/// The report's columns the draft does not produce, and the other way round.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DraftColumns {
    /// Report columns the draft does not produce.
    pub missing: Vec<String>,
    /// Columns the draft produces that the report does not output (group keys it hides).
    pub extra: Vec<String>,
    pub type_mismatches: Vec<TypeMismatch>,
}

/// The grain of the draft against the report's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DraftGrain {
    /// `matches`, `differs` or `unknown`.
    pub status: String,
    pub draft_keys: Vec<String>,
    pub report_keys: Option<Vec<String>>,
    /// Why the status is `unknown`.
    pub reason: Option<String>,
}

/// The static comparison of the whole draft with the report. It never changes a column label
/// upwards.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DraftEquivalence {
    /// `proved`, `proved_on_shared_columns`, `refuted`, `unknown` or `not_run`.
    pub status: String,
    pub reason: String,
    /// The refutation found is only the NULL a SQL `SUM` gives for a group with no values where
    /// Malloy gives 0: with that set aside, no difference was found. Column labels keep it as a
    /// note.
    pub only_null_sums: bool,
}

/// What `serve`'s checker makes of the draft `.malloy` file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Draft {
    /// Every `run:` statement compiled.
    pub compiles: bool,
    pub runs: Vec<RunReport>,
    pub columns: DraftColumns,
    pub grain: DraftGrain,
    pub equivalence: DraftEquivalence,
    pub assumptions: Vec<String>,
    /// What the checker could not read.
    pub unknown: Vec<UnknownItem>,
}

/// A report column the comparison leaves out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotCompared {
    pub column: String,
    pub reason: String,
}

/// The one query that compares the report with the draft, or why it cannot be written.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Reconciliation {
    /// One read-only BigQuery query; `None` when it cannot be written.
    pub sql: Option<String>,
    /// Why there is no query.
    pub reason: Option<String>,
    /// What to give for the query to be written.
    pub missing_input: Option<String>,
    /// The command that writes it once the input is given.
    pub command: Option<String>,
    /// The left side: `report_sql` (the report's own SQL over base tables) or
    /// `deployed_table`.
    pub left: Option<String>,
    pub keys: Vec<String>,
    pub compared: Vec<String>,
    pub not_compared: Vec<NotCompared>,
    /// What the result should show.
    pub expect: Option<String>,
    pub notes: Vec<String>,
}

/// The whole answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReportMapping {
    /// Always false: nothing ran against a warehouse.
    pub executed: bool,
    /// The report's model key.
    pub report: String,
    /// One sentence for the whole report.
    pub headline: String,
    /// What must be settled before the draft is used.
    pub problems: Vec<String>,
    pub summary: ReportMapSummary,
    /// The sources the draft runs.
    pub primary_sources: Vec<String>,
    pub columns: Vec<ColumnMap>,
    /// A thin `.malloy` file that imports the model and queries it as the report does. Its
    /// imports are relative to the Malloy folder, so save it there.
    pub draft_malloy: String,
    pub unmapped: Vec<Unmapped>,
    /// Parts of the report the draft does not express.
    pub not_carried_over: Vec<String>,
    pub draft: Draft,
    pub reconciliation: Reconciliation,
    pub next_steps: Vec<String>,
    /// Parts of the Malloy files that could not be read.
    pub warnings: Vec<String>,
}

/// Maps `report` onto the model in `malloy_dir`, compiles the draft, and writes the comparison.
pub fn report_mapping(
    pipeline: &Pipeline,
    report: &str,
    malloy_dir: &Path,
    options: &ReportMappingOptions<'_>,
) -> Result<ReportMapping, ReportMappingError> {
    let malloy = read_malloy_dir_ignoring(malloy_dir, options.malloy_ignore);
    let mut mapped = map_report(
        pipeline,
        report,
        &malloy,
        &ReportMapOptions {
            top: options.top,
            schema: options.schema,
        },
    )
    .map_err(ReportMappingError::Map)?;
    if malloy.sources.is_empty() {
        return Err(ReportMappingError::NoSources);
    }

    let loader = import_loader(malloy_dir);
    let serve = |target: &Pipeline, equivalence: bool| {
        let mut input = ServingInput::new(DRAFT_NAME, mapped.draft_malloy.clone(), &mapped.report);
        input.load_import = Some(&loader);
        input.pipeline = Some(target);
        input.schema = options.schema;
        input.options.equivalence = equivalence;
        input.options.timeout = Some(options.proof_timeout);
        check_serving(&input)
    };
    let served = serve(pipeline, false);
    let compiles = !served.runs.is_empty()
        && served.stacked_sql.is_some()
        && served.runs.iter().all(|r| r.status == RunStatus::Compiled);
    let equivalence = equivalence_of(pipeline, &mapped, &served, compiles, &serve);

    let draft = draft_of(&mapped, served, compiles, equivalence);
    let mut problems = problems_of(&mapped, &draft);
    if draft.equivalence.status == "refuted" && !draft.equivalence.only_null_sums {
        distrust(&mut mapped);
        problems.push(
            "every column that was proven is now only likely, because the comparison of the whole draft refutes it"
                .to_string(),
        );
    }
    let reconciliation = reconcile(pipeline, &mapped, &draft, options.schema);
    let headline = headline(&mapped, &draft);
    let next_steps = next_steps(&mapped, &problems, &reconciliation);
    Ok(ReportMapping {
        executed: false,
        report: mapped.report,
        headline,
        problems,
        summary: mapped.summary,
        primary_sources: mapped.primary_sources,
        columns: mapped.columns,
        draft_malloy: mapped.draft_malloy,
        unmapped: mapped.unmapped,
        not_carried_over: mapped.not_carried_over,
        draft,
        reconciliation,
        next_steps,
        warnings: mapped.warnings,
    })
}

// ------------------------------------------------------------------ the draft

/// The query models of the project that `sql` reads.
fn models_read(pipeline: &Pipeline, sql: &str) -> Option<Vec<String>> {
    let parsed = kumosql_sql::parse_query(sql).ok()?;
    Some(
        parsed
            .referenced_tables()
            .iter()
            .filter_map(|t| pipeline.resolve(&t.dotted()))
            .filter(|k| pipeline.models.get(k).is_some_and(|m| m.is_query()))
            .collect(),
    )
}

fn not_run(reason: &str) -> DraftEquivalence {
    DraftEquivalence {
        status: "not_run".into(),
        reason: reason.into(),
        only_null_sums: false,
    }
}

/// The static comparison, only when both sides can be read over the same tables: a report that
/// reads other models is compared with them inlined, so a view is not mistaken for another table.
fn equivalence_of(
    pipeline: &Pipeline,
    mapped: &ReportMap,
    served: &ServingReport,
    compiles: bool,
    serve: &dyn Fn(&Pipeline, bool) -> ServingReport,
) -> DraftEquivalence {
    let report = mapped.report.as_str();
    if !compiles {
        return not_run("the draft does not compile");
    }
    let draft_reads = served
        .stacked_sql
        .as_deref()
        .and_then(|sql| models_read(pipeline, sql));
    if draft_reads.is_none_or(|m| !m.is_empty()) {
        return not_run(
            "the draft reads tables the project builds, which the report computes itself",
        );
    }
    let with_sql = |sql: String| {
        let mut patched = pipeline.clone();
        if let Some(model) = patched.models.get_mut(report) {
            model.sql = sql;
        }
        patched.invalidate();
        patched
    };
    let sql = match inlined(pipeline, report, &[]) {
        Some((sql, _)) => Some(sql),
        None => pipeline
            .models
            .get(report)
            .filter(|m| models_read(pipeline, &m.sql).is_some_and(|read| read.is_empty()))
            .map(|m| m.sql.clone()),
    };
    let Some(sql) = sql else {
        return not_run("the models the report reads could not be inlined");
    };
    let compare = |sql: String| {
        let found = serve(&with_sql(sql), true).equivalence;
        found.map(|e: EquivalenceReport| {
            let why = e
                .stacked
                .as_ref()
                .and_then(|c| c.prover.as_ref())
                .map(|p| p.reason.clone());
            (e.status, e.reason, why)
        })
    };
    let Some((status, mut reason, why)) = compare(sql.clone()) else {
        return not_run("the comparison gave no result");
    };
    if status == EquivalenceLevel::Unknown {
        if let Some(why) = why {
            reason = format!("{reason} ({why})");
        }
    }
    // A SUM with no values is NULL in SQL and 0 in Malloy, which the labels already say. Ask
    // again with that set aside.
    let mut only_null_sums = false;
    if status == EquivalenceLevel::Refuted {
        if let Some(padded) = without_null_sums(mapped, &sql) {
            only_null_sums =
                compare(padded).is_some_and(|(second, ..)| second != EquivalenceLevel::Refuted);
        }
    }
    if only_null_sums {
        reason = "where a group has no values to sum, the report gives NULL and Malloy gives 0; no other difference was found"
            .to_string();
    }
    DraftEquivalence {
        status: match status {
            EquivalenceLevel::Proved => "proved",
            EquivalenceLevel::ProvedOnSharedColumns => "proved_on_shared_columns",
            EquivalenceLevel::Refuted => "refuted",
            EquivalenceLevel::Unknown => "unknown",
        }
        .into(),
        reason,
        only_null_sums,
    }
}

/// The report's query with its summed columns giving 0 where they give NULL; `None` when it
/// sums nothing.
fn without_null_sums(mapped: &ReportMap, sql: &str) -> Option<String> {
    let sums = |name: &str| {
        mapped
            .columns
            .iter()
            .any(|c| c.column == name && c.formula.aggregate.as_deref() == Some("SUM"))
    };
    let columns = report_columns(mapped);
    if !columns.iter().any(|c| sums(c)) {
        return None;
    }
    let select = columns
        .iter()
        .map(|c| {
            let name = ident(c).ok()?;
            Some(if sums(c) {
                format!("COALESCE({name}, 0) AS {name}")
            } else {
                name
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let sql = sql.trim().trim_end_matches(';');
    Some(format!(
        "SELECT {} FROM (\n{sql}\n) AS report_side",
        select.join(", ")
    ))
}

/// The compiled SQL without string (or other non-numeric) literals in `GROUP BY`, which BigQuery
/// refuses; `None` when there is nothing to remove.
fn without_literal_keys(sql: &str) -> Option<String> {
    let mut query = kumosql_sql::parse_query(sql).ok()?;
    let mut removed = false;
    strip_query(&mut query, &mut removed);
    removed.then(|| kumosql_sql::to_sql(&Statement::Query(Box::new(query))))
}

fn strip_query(query: &mut Query, removed: &mut bool) {
    strip_body(&mut query.body, removed);
}

fn strip_body(body: &mut SetExpr, removed: &mut bool) {
    match body {
        SetExpr::Select(select) => {
            if let Some(GroupBy::Items(items)) = &mut select.group_by {
                let before = items.len();
                items.retain(|i| {
                    !matches!(
                        i,
                        GroupByItem::Expr(Expr::Literal(l)) if !matches!(l, Literal::Int(_))
                    )
                });
                if items.len() != before {
                    *removed = true;
                    if items.is_empty() {
                        select.group_by = None;
                    }
                }
            }
        }
        SetExpr::Query(q) => strip_query(q, removed),
        SetExpr::SetOperation { left, right, .. } => {
            strip_body(left, removed);
            strip_body(right, removed);
        }
        SetExpr::From(_) => {}
    }
}

fn draft_of(
    mapped: &ReportMap,
    mut served: ServingReport,
    compiles: bool,
    equivalence: DraftEquivalence,
) -> Draft {
    let mut stripped = false;
    for run in &mut served.runs {
        if let Some(sql) = run.compiled_sql.as_deref().and_then(without_literal_keys) {
            run.compiled_sql = Some(sql);
            stripped = true;
        }
    }
    let produced: BTreeSet<String> = served
        .runs
        .iter()
        .flat_map(|r| r.output_columns.iter().map(|c| c.name.to_lowercase()))
        .collect();
    let report_columns = report_columns(mapped);
    let missing: Vec<String> = report_columns
        .iter()
        .filter(|c| !produced.contains(&c.to_lowercase()))
        .cloned()
        .collect();
    let extra: Vec<String> = served
        .runs
        .iter()
        .flat_map(|r| r.output_columns.iter().map(|c| c.name.clone()))
        .filter(|n| !report_columns.iter().any(|c| c.eq_ignore_ascii_case(n)))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let fold =
        |keys: &[String]| -> BTreeSet<String> { keys.iter().map(|k| k.to_lowercase()).collect() };
    let draft_keys = served.grain.union_keys.clone();
    let report_keys = served.grain.target.clone();
    let (status, reason) = match &report_keys {
        _ if !compiles => ("unknown", Some("the draft does not compile".to_string())),
        Some(keys) if fold(keys) == fold(&draft_keys) => ("matches", None),
        Some(_) => ("differs", None),
        None => (
            "unknown",
            Some(match served.grain.target_reason.as_deref() {
                Some("union_mixed_grain") => {
                    "the report is a union, whose grain is not read".to_string()
                }
                Some(other) => other.replace('_', " "),
                None => "the report's grain is not known".to_string(),
            }),
        ),
    };
    let mut assumptions = served.assumptions;
    if stripped {
        assumptions.push(
            "constant group keys are left out of `GROUP BY` in the compiled SQL, which BigQuery requires"
                .to_string(),
        );
    }
    Draft {
        compiles,
        runs: served.runs,
        columns: DraftColumns {
            missing,
            extra,
            type_mismatches: served.columns.type_mismatches,
        },
        grain: DraftGrain {
            status: status.into(),
            draft_keys,
            report_keys,
            reason,
        },
        equivalence,
        assumptions,
        unknown: served.unknown,
    }
}

/// The report's columns in order, once each.
fn report_columns(mapped: &ReportMap) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for c in &mapped.columns {
        if !out.contains(&c.column) {
            out.push(c.column.clone());
        }
    }
    out
}

fn quoted(names: &[String]) -> String {
    names
        .iter()
        .map(|n| format!("`{n}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn problems_of(mapped: &ReportMap, draft: &Draft) -> Vec<String> {
    let mut out = Vec::new();
    if !draft.compiles {
        let mut reasons: Vec<String> = draft
            .runs
            .iter()
            .filter_map(|r| r.reason.clone())
            .chain(
                draft
                    .unknown
                    .iter()
                    .map(|u| format!("{}: {}", u.what, u.reason)),
            )
            .collect();
        reasons.dedup();
        let why = if reasons.is_empty() {
            "it has no run: statement".to_string()
        } else {
            reasons.join("; ")
        };
        out.push(format!(
            "THE DRAFT DOES NOT COMPILE, do not use it as it is: {why}"
        ));
    }
    if draft.equivalence.only_null_sums {
        out.push(format!(
            "the draft and the report are not identical: {}",
            draft.equivalence.reason
        ));
    } else if draft.equivalence.status == "refuted" {
        out.push(format!(
            "THE DRAFT IS REFUTED: it returns different rows than the report ({})",
            draft.equivalence.reason
        ));
    }
    if draft.grain.status == "differs" {
        out.push(format!(
            "the draft groups by ({}) and the report by ({}): their rows are not the same",
            quoted(&draft.grain.draft_keys),
            quoted(draft.grain.report_keys.as_deref().unwrap_or_default())
        ));
    }
    let claimed: Vec<String> = draft
        .columns
        .missing
        .iter()
        .filter(|name| {
            mapped
                .columns
                .iter()
                .any(|c| &c.column == *name && c.label != ColumnLabel::NoMeasureYet)
        })
        .cloned()
        .collect();
    if !claimed.is_empty() {
        out.push(format!(
            "the draft does not produce {}, although a field matches",
            quoted(&claimed)
        ));
    }
    let not_mapped: Vec<String> = draft
        .columns
        .missing
        .iter()
        .filter(|n| !claimed.contains(n))
        .cloned()
        .collect();
    if !not_mapped.is_empty() {
        out.push(format!(
            "the draft leaves out the column(s) {}: see their `check`",
            quoted(&not_mapped)
        ));
    }
    if !mapped.not_carried_over.is_empty() {
        out.push(format!(
            "the draft does not express {}, so its rows can differ from the report's",
            mapped.not_carried_over.join("; ")
        ));
    }
    for m in &draft.columns.type_mismatches {
        out.push(format!(
            "`{}` is {} in the draft and {} in the report",
            m.column, m.run_type, m.target_type
        ));
    }
    out
}

/// After a refutation no column may still be called proven.
fn distrust(mapped: &mut ReportMap) {
    let difference = "the comparison of the whole draft with the report refutes it".to_string();
    for c in &mut mapped.columns {
        for candidate in &mut c.candidates {
            if candidate.label == CandidateLabel::Proven {
                candidate.label = CandidateLabel::Likely;
                candidate.differences.push(difference.clone());
            }
        }
        if c.label == ColumnLabel::Proven {
            c.label = ColumnLabel::Likely;
            c.check = Some(
                "read draft.equivalence for the difference, then run reconciliation.sql"
                    .to_string(),
            );
            mapped.summary.proven -= 1;
            mapped.summary.likely += 1;
        }
    }
}

fn headline(mapped: &ReportMap, draft: &Draft) -> String {
    let s = &mapped.summary;
    let total = s.proven + s.likely + s.no_measure_yet;
    let draft_text = if !draft.compiles {
        "The draft does NOT compile."
    } else {
        match draft.equivalence.status.as_str() {
            "refuted" if draft.equivalence.only_null_sums => {
                "The draft compiles; it differs from the report only where a sum has no values (NULL in the report, 0 in Malloy)."
            }
            "refuted" => "The draft compiles but is REFUTED: it does not return the report's rows.",
            "proved" => "The draft compiles and is proved equal to the report.",
            "proved_on_shared_columns" => {
                "The draft compiles and is proved equal to the report on the columns both have."
            }
            _ => "The draft compiles; whether it returns the report's rows is not proved.",
        }
    };
    let constants = mapped
        .columns
        .iter()
        .filter(|c| c.role == ColumnRole::Constant)
        .count();
    let note = if constants == 0 {
        String::new()
    } else {
        format!(" ({constants} of them constants, which need no field)")
    };
    format!(
        "{} of {total} columns proven, {} likely, {} with no measure yet{note}. {draft_text}",
        s.proven, s.likely, s.no_measure_yet
    )
}

fn next_steps(
    mapped: &ReportMap,
    problems: &[String],
    reconciliation: &Reconciliation,
) -> Vec<String> {
    let mut out = Vec::new();
    if !problems.is_empty() {
        out.push("Settle the problems listed above before using the draft.".to_string());
    }
    let open: Vec<String> = mapped
        .columns
        .iter()
        .filter(|c| c.label != ColumnLabel::Proven && c.role != ColumnRole::Constant)
        .map(|c| c.column.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if !open.is_empty() {
        out.push(format!("Settle {}: each has a `check`.", quoted(&open)));
    }
    let suggested: Vec<String> = mapped
        .columns
        .iter()
        .filter(|c| c.suggested_malloy.is_some() && c.role == ColumnRole::Measure)
        .map(|c| c.column.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if !suggested.is_empty() {
        out.push(format!(
            "Once checked, move the suggested definition(s) of {} into the model (columns[].suggested_malloy).",
            quoted(&suggested)
        ));
    }
    if reconciliation.sql.is_some() {
        out.push(
            "Run reconciliation.sql in your own warehouse and read it as reconciliation.expect says."
                .to_string(),
        );
    } else if let Some(command) = &reconciliation.command {
        out.push(format!("For the comparison query, run: {command}"));
    } else if let Some(reason) = &reconciliation.reason {
        out.push(format!("No comparison query was written: {reason}"));
    }
    out.push(
        "Save draft_malloy as a .malloy file in the Malloy folder and run it with your Malloy tool.".to_string(),
    );
    out
}

// ------------------------------------------------------------------ reconciliation

fn refuse(reason: impl Into<String>) -> Reconciliation {
    Reconciliation {
        reason: Some(reason.into()),
        ..Reconciliation::default()
    }
}

fn ident(name: &str) -> Result<String, String> {
    kumosql_sql::quote_backtick_ident_strict(name)
        .map_err(|_| "a column name cannot be quoted in SQL".to_string())
}

/// The report's own query with every model it reads inlined, when all it then reads are tables
/// of `schema`.
fn own_sql(pipeline: &Pipeline, report: &str, schema: &SchemaFile) -> Option<String> {
    let known = |sql: &str| {
        kumosql_sql::parse_query(sql).is_ok_and(|q| {
            q.referenced_tables()
                .iter()
                .all(|t| schema.resolve(&t.dotted()).is_some())
        })
    };
    let inline = inlined(pipeline, report, &[]).map(|(sql, _)| sql);
    let own = pipeline.models.get(report).map(|m| m.sql.clone());
    inline
        .into_iter()
        .chain(own)
        .find(|sql| known(sql))
        .map(|sql| sql.trim().trim_end_matches(';').trim_end().to_string())
}

fn reconcile(
    pipeline: &Pipeline,
    mapped: &ReportMap,
    draft: &Draft,
    schema: Option<&SchemaFile>,
) -> Reconciliation {
    let Some(schema) = schema else {
        return Reconciliation {
            missing_input: Some("--schema SCHEMA.json (the warehouse tables and their column types)".into()),
            command: Some(format!(
                "kumosql report-map PROJECT_DIR --report {} --models MALLOY_DIR --schema SCHEMA.json",
                mapped.report
            )),
            ..refuse("the comparison query needs the warehouse tables and column types, and no schema was given")
        };
    };
    if !draft.compiles {
        return refuse("the draft does not compile, so there is no SQL to compare the report with");
    }
    match write_reconciliation(pipeline, mapped, draft, schema) {
        Ok(found) => found,
        Err(reason) => refuse(reason),
    }
}

fn write_reconciliation(
    pipeline: &Pipeline,
    mapped: &ReportMap,
    draft: &Draft,
    schema: &SchemaFile,
) -> Result<Reconciliation, String> {
    let columns = report_columns(mapped);
    let role = |name: &str| {
        mapped
            .columns
            .iter()
            .find(|c| c.column == name)
            .map(|c| c.role)
    };
    let produced = |name: &str| {
        !draft
            .columns
            .missing
            .iter()
            .any(|m| m.eq_ignore_ascii_case(name))
    };
    let grouping: Vec<String> = columns
        .iter()
        .filter(|c| role(c) != Some(ColumnRole::Measure))
        .cloned()
        .collect();
    let aggregated = columns.len() > grouping.len();
    if !draft.columns.extra.is_empty() {
        return Err(format!(
            "the report groups by {}, which it does not output, so its rows cannot be matched by key: add it to the report's SELECT",
            quoted(&draft.columns.extra)
        ));
    }
    if let Some(missing) = grouping.iter().find(|c| !produced(c)) {
        return Err(format!(
            "the draft does not express the group column `{missing}`, so its rows cannot be matched by key"
        ));
    }
    let same_keys = draft.runs.windows(2).all(|pair| {
        let fold = |r: &RunReport| -> BTreeSet<String> {
            r.group_by.iter().map(|k| k.to_lowercase()).collect()
        };
        fold(&pair[0]) == fold(&pair[1])
    });
    if !same_keys {
        return Err("the branches of the draft group by different columns".into());
    }
    let keys: Vec<String> = if aggregated {
        grouping.clone()
    } else {
        let grain = draft.grain.report_keys.clone().unwrap_or_default();
        if grain.is_empty()
            || !grain
                .iter()
                .all(|k| columns.iter().any(|c| c.eq_ignore_ascii_case(k)) && produced(k))
        {
            return Err(
                "the report returns rows without an aggregate and no key of them is known, so rows cannot be matched: run `kumosql reconcile-sql` with --key"
                    .into(),
            );
        }
        grain
    };
    let is_key = |name: &str| keys.iter().any(|k| k.eq_ignore_ascii_case(name));
    let compared: Vec<String> = columns
        .iter()
        .filter(|c| !is_key(c) && produced(c))
        .cloned()
        .collect();
    let not_compared: Vec<NotCompared> = columns
        .iter()
        .filter(|c| !produced(c))
        .map(|column| NotCompared {
            column: column.clone(),
            reason: mapped
                .unmapped
                .iter()
                .find(|u| &u.column == column)
                .map(|u| u.reason.clone())
                .unwrap_or_else(|| "the draft does not produce it".to_string()),
        })
        .collect();

    let mut notes = Vec::new();
    let own = own_sql(pipeline, &mapped.report, schema);
    let listed: Vec<String> = keys
        .iter()
        .chain(&compared)
        .map(|c| ident(c))
        .collect::<Result<_, _>>()?;
    let (left, left_kind) = match own {
        Some(sql) => {
            notes.push(
                "the left side is the report's own SQL with the models it reads inlined".into(),
            );
            (sql, "report_sql")
        }
        None => {
            notes.push(
                "the left side is the deployed report table, because its SQL reads tables the schema does not list; it must be up to date"
                    .into(),
            );
            (
                format!(
                    "SELECT {} FROM `{}`",
                    listed.join(", "),
                    mapped.report.replace('`', "")
                ),
                "deployed_table",
            )
        }
    };
    let right = draft
        .runs
        .iter()
        .filter_map(|r| r.compiled_sql.clone())
        .collect::<Vec<_>>();
    let right = match right.as_slice() {
        [one] => one.clone(),
        many => many
            .iter()
            .map(|sql| format!("(\n{sql}\n)"))
            .collect::<Vec<_>>()
            .join("\nUNION ALL BY NAME\n"),
    };

    // A constant key column when the report has one row; NULL group keys compared as text.
    let mut keys = keys;
    let constant_key = keys.is_empty();
    let mut marker = "report_row".to_string();
    while columns.iter().any(|c| c.eq_ignore_ascii_case(&marker)) {
        marker.push('_');
    }
    let constant = |name: &str| role(name) == Some(ColumnRole::Constant);
    let mut wrapped_key = false;
    let mut select = Vec::new();
    if constant_key {
        select.push(format!("1 AS {}", ident(&marker)?));
    }
    for name in keys.iter().chain(&compared) {
        let quoted_name = ident(name)?;
        if is_key_of(&keys, name) && !constant(name) {
            wrapped_key = true;
            select.push(format!("TO_JSON_STRING({quoted_name}) AS {quoted_name}"));
        } else {
            select.push(quoted_name);
        }
    }
    let wrap = |sql: &str, alias: &str| {
        format!("SELECT {} FROM (\n{sql}\n) AS {alias}", select.join(", "))
    };
    let left = wrap(&left, "report_side");
    let right = wrap(&right, "draft_side");
    if constant_key {
        keys.push(marker.clone());
        notes.push(format!(
            "the report has one row: `{marker}` is a constant added to match it"
        ));
    }
    if wrapped_key {
        notes.push(
            "group keys are compared as JSON text, so a NULL group matches a NULL group".into(),
        );
    }

    let key_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    let mut executor = SchemaExecutor::new(schema);
    let plan = plan_reconcile_inputs(
        InputSpec::Query(&left),
        InputSpec::Query(&right),
        &key_refs,
        &mut executor,
        &ReconcileOptions::default(),
    )
    .map_err(|e| format!("the comparison query could not be written: {e}"))?;

    let compared: Vec<String> = plan.compared.iter().map(|(a, _)| a.name.clone()).collect();
    let mut not_compared = not_compared;
    not_compared.sort_by(|a, b| a.column.cmp(&b.column));
    not_compared.dedup_by(|a, b| a.column == b.column);
    notes.extend(value_notes(mapped, &compared));
    if !mapped.not_carried_over.is_empty() {
        notes.push("the draft leaves parts of the report out (see not_carried_over): rows may differ for that reason".into());
    }
    let order = compared
        .iter()
        .enumerate()
        .map(|(i, c)| format!("c{i} = `{c}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut expect = "one row of counts: only_left, only_right, mismatched, dup_left and dup_right are all 0 when the two agree".to_string();
    if !order.is_empty() {
        expect.push_str(&format!("; rows that differ per column: {order}"));
    }
    Ok(Reconciliation {
        sql: Some(plan.sql),
        reason: None,
        missing_input: None,
        command: None,
        left: Some(left_kind.to_string()),
        keys,
        compared,
        not_compared,
        expect: Some(expect),
        notes,
    })
}

fn is_key_of(keys: &[String], name: &str) -> bool {
    keys.iter().any(|k| k.eq_ignore_ascii_case(name))
}

/// Differences that are expected although the definitions agree.
fn value_notes(mapped: &ReportMap, compared: &[String]) -> Vec<String> {
    let columns_where = |test: &dyn Fn(&ColumnMap) -> bool| -> Vec<String> {
        compared
            .iter()
            .filter(|name| mapped.columns.iter().any(|c| &c.column == *name && test(c)))
            .cloned()
            .collect()
    };
    let mut out = Vec::new();
    let sums = columns_where(&|c| {
        c.formula
            .text
            .split(';')
            .next()
            .unwrap_or("")
            .contains("SUM(")
    });
    if !sums.is_empty() {
        out.push(format!(
            "{}: where a group has no values to sum, the report's SUM gives NULL and Malloy's gives 0, so those rows count as mismatched; that difference is expected",
            quoted(&sums)
        ));
    }
    let divided = columns_where(&|c| {
        let value = c.formula.text.split(';').next().unwrap_or("");
        value.contains("AVG(") || value.contains(" / ")
    });
    if !divided.is_empty() {
        out.push(format!(
            "{}: averages and divisions of FLOAT values can differ in the last digits; treat such rows as rounding",
            quoted(&divided)
        ));
    }
    out
}
