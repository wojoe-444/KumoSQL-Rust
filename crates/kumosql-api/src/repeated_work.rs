//! `kumosql repeated-work`: [`kumosql_analysis::repeated_work`] over a Dataform project.
//!
//! Detection only. Each finding says whether the repeated logic is identical text, similar, or
//! the same source scanned more than once. With a job history it also says what building the
//! models that repeat it cost; it never estimates a saving.

use std::collections::BTreeSet;
use std::path::Path;

use kumosql_analysis::repeated_work::{find_repeated_work, RepeatOptions, RepeatedWork};
use kumosql_pipeline::actions::{read_gaps, ActionUnknown};
use kumosql_pipeline::{build_query_graph, GraphOptions, InputResolution, Pipeline, SchemaFile};
use kumosql_refactor::costs::{attribute_costs, jobs_from_records, Cost};
use kumosql_refactor::opportunities::reach;
use serde::Serialize;
use serde_json::{json, Value};

use crate::job_usage::records;
use crate::{
    load_project_with, load_schema, CliError, Command, Envelope, ErrorKind, FloatArg, MeasuredCost,
    ModelCostsArgs,
};

/// The body of a `kumosql/repeated-work/v1` document.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RepeatedWorkOutput {
    /// One entry per repeated piece of work, in the order the library reports them. With a job
    /// history each entry has `measured`, and the most expensive come first.
    pub opportunities: Vec<Value>,
    /// With a job history: what the `measured` figures are.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub measured: Option<MeasuredBasis>,
    /// Actions the project loader could not read.
    pub unread: Vec<ActionUnknown>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// SQLX, SQL or JavaScript files.
    pub resolution: InputResolution,
}

/// The unit, prices and period of the measured costs.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MeasuredBasis {
    /// `bytes_billed`, `slot_ms` or `usd`.
    pub unit: &'static str,
    /// The rates used, as in `model-costs`.
    pub pricing: Value,
    /// `start` and `end` of the history.
    pub window: Value,
}

/// Find repeated logic and repeated scans across a Dataform project.
pub fn repeated_work(
    project_dir: &Path,
    min_nodes: usize,
    similarity: f64,
    min_readers: usize,
    schema: Option<&Path>,
) -> Result<Envelope<RepeatedWorkOutput>, CliError> {
    repeated_work_with_schema(
        project_dir,
        None,
        min_nodes,
        FloatArg::from_f64(similarity)?,
        min_readers,
        None,
        load_schema(schema)?.as_ref(),
    )
}

pub(crate) fn repeated_work_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    min_nodes: usize,
    similarity: FloatArg,
    min_readers: usize,
    jobs: Option<&ModelCostsArgs>,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<RepeatedWorkOutput>, CliError> {
    let similarity = similarity.get();
    if min_nodes < 1 {
        return Err(bad_args("--min-nodes must be at least 1"));
    }
    if min_readers < 2 {
        return Err(bad_args("--min-readers must be at least 2"));
    }
    if !(0.0..=1.0).contains(&similarity) {
        return Err(bad_args("--similarity must be between 0 and 1"));
    }
    let pipeline = load_project_with(project_dir, schema, compiled)?;
    let options = RepeatOptions {
        min_nodes,
        similarity,
        min_readers,
    };
    let mut opportunities: Vec<Value> = find_repeated_work(&pipeline, &options)
        .iter()
        .map(|work| pipeline.restore_masked_finding(RepeatedWork::to_json(work)))
        .collect();
    let measured = jobs
        .map(|args| measure(&pipeline, args, &mut opportunities))
        .transpose()?;
    Ok(Envelope::new(
        Command::RepeatedWork,
        RepeatedWorkOutput {
            opportunities,
            measured,
            unread: read_gaps(&pipeline),
            resolution: pipeline.input_resolution(),
        },
    ))
}

/// Add to each finding what the builds of its models cost in the history, how many of its models
/// have no build there, and how many other tables read those models, directly or through others.
/// The most expensive finding comes first.
fn measure(
    pipeline: &Pipeline,
    args: &ModelCostsArgs,
    findings: &mut [Value],
) -> Result<MeasuredBasis, CliError> {
    let pricing = args.checked_pricing()?;
    let mut jobs = jobs_from_records(&records(&args.jobs)?);
    for job in &mut jobs {
        // a query that only reads a model does not run the model's own logic again
        if job.destination_table.is_none() {
            job.referenced_tables.clear();
        }
    }
    let found = attribute_costs(pipeline, &jobs, &args.label_keys(), None);
    let graph = build_query_graph(pipeline, &[], &GraphOptions::default());
    for finding in findings.iter_mut() {
        let models: BTreeSet<String> = finding["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|name| pipeline.resolve(name).unwrap_or_else(|| name.to_string()))
            .collect();
        let mut total = Cost::default();
        let mut without_jobs = 0usize;
        for model in &models {
            match found.nodes.get(model) {
                // every cost of a history is measured, so the sum is never refused
                Some(cost) => total = total.try_add(*cost).unwrap_or(total),
                None => without_jobs += 1,
            }
        }
        let models: Vec<String> = models.into_iter().collect();
        let mut measured = json!(MeasuredCost::new(&total, &pricing));
        measured["models_without_jobs"] = json!(without_jobs);
        measured["downstream_tables"] = json!(reach(&graph, &models));
        finding["measured"] = measured;
    }
    let cost = |finding: &Value| finding["measured"]["cost"].as_f64().unwrap_or(0.0);
    findings.sort_by(|a, b| cost(b).total_cmp(&cost(a)));
    Ok(MeasuredBasis {
        unit: pricing.unit(),
        pricing: pricing.to_json(),
        window: json!({"start": found.window.0, "end": found.window.1}),
    })
}

fn bad_args(message: impl Into<String>) -> CliError {
    CliError::new(ErrorKind::BadArguments, message)
}
