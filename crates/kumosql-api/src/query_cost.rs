//! `query-cost`: what one query reads and costs, from saved statistics or a saved dry run.

use kumosql_analysis::baseline::GateResult;
use kumosql_analysis::cost::{sql_hash, CostEstimate};
use kumosql_sql::parse_query;
use serde::Serialize;

use crate::sql::unparsed;
use crate::{CliError, Command, CostOptions, Envelope, ErrorKind, TypeSources};

/// The arguments of [`query_cost`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueryCostArgs {
    pub sql: String,
    /// How the tables are partitioned, and what `ref()` names. Declared functions change nothing.
    pub sources: TypeSources,
    /// The statistics or dry runs (one is required) and the rates.
    pub cost: CostOptions,
    /// The gate `max-bytes`: the most bytes that the query may read.
    pub max_bytes: Option<u64>,
}

/// The report of [`query_cost`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QueryCostReport {
    /// The key of this query in a dry-run file.
    pub sql_hash: String,
    #[serde(flatten)]
    pub cost: CostEstimate,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<GateResult>,
}

/// `kumosql query-cost`: the bytes, slot time and money of one query. A figure that the files do
/// not settle names the missing input. Nothing is run and BigQuery is not asked.
pub fn query_cost(args: &QueryCostArgs) -> Result<Envelope<QueryCostReport>, CliError> {
    if args.cost.stats.is_empty() && args.cost.dry_run_bytes.is_none() {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "give --stats (table sizes) or --dry-run-bytes (the result of a dry run)",
        ));
    }
    let mut context = args.cost.context()?.unwrap_or_default();
    let reading = args.sources.read(&args.sql)?;
    if let Some(project) = &reading.project {
        context = context.with_partition_hints(&project.pipeline);
    }
    for (table, layout) in &reading.known.partitioning {
        let column = layout.column.to_lowercase();
        context.partition_hints.insert(table.clone(), column);
    }
    if context.dry_runs.lookup("", &reading.body).is_none() {
        parse_query(&reading.body).map_err(|_| unparsed(&args.sql))?;
    }
    let cost = context.estimate_query("", &reading.body);
    let gates = args
        .max_bytes
        .map(|most| max_bytes_gate(&cost, most))
        .into_iter()
        .collect();
    Ok(Envelope::new(
        Command::QueryCost,
        QueryCostReport {
            sql_hash: sql_hash(&reading.body),
            cost,
            gates,
        },
    ))
}

fn max_bytes_gate(cost: &CostEstimate, most: u64) -> GateResult {
    let bytes = cost.bytes.value();
    GateResult {
        gate: "max-bytes".into(),
        passed: bytes.is_some_and(|bytes| bytes <= most),
        measured: bytes.unwrap_or_default() as f64,
        threshold: most as f64,
        offenders: Vec::new(),
        message: match bytes {
            Some(bytes) => format!("the query reads up to {bytes} bytes; the limit is {most}"),
            None => "the bytes that the query reads are not known".into(),
        },
    }
}
