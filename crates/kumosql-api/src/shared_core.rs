//! `kumosql shared-core`: [`kumosql_refactor::shared_core_advice`] over a Dataform project.
//!
//! Finds the models that repeat one core of joins and derived columns, the base they could share
//! and what each keeps. Strictly offline: it prints SQL, never runs a query, never writes a file,
//! and never admits a rewrite into a proof.

use std::path::{Path, PathBuf};

use kumosql_pipeline::SchemaFile;
use kumosql_refactor::shared_core_advice::{self, SharedCores, SharedCoresOptions};
use kumosql_refactor::test_advice::Budget;
use serde::Serialize;

use crate::git_input::{load_side, Anchors, SnapshotSource};
use crate::parity_analysis::{bad_args, parse_timeout, FloatArg};
use crate::{load_schema, CliError, Command, Envelope};

/// The largest `--top`.
pub const MAX_TOP: usize = 200;

/// The largest `--min-models`.
pub const MAX_MIN_MODELS: usize = 100;

const EVIDENCE: &str = "static: clusters come from the project's own SQL; every cluster, rewrite and check is an unverified hypothesis; nothing was run, written or admitted into a proof";

/// What `shared-core` takes besides the project.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SharedCoreArgs {
    /// A folder inside the git repository that a revision is read from.
    pub repo: Option<PathBuf>,
    /// A compiled Dataform graph of the project.
    pub compiled: Option<PathBuf>,
    /// `kumosql/stand-in/v1` contracts: each pair is read as one table.
    pub stand_ins: Vec<PathBuf>,
    /// How many clusters to show (default 20, 1 to 200).
    pub top: Option<usize>,
    /// The fewest models that make a cluster (default 2, 2 to 100).
    pub min_models: Option<usize>,
    /// Whether confident discovered stand-ins also serve as hints (default true).
    pub discover_stand_ins: Option<bool>,
    /// The wall-clock budget, in seconds: past it the result is `partial`.
    pub max_seconds: Option<FloatArg>,
    /// A time limit for each proof, in seconds.
    pub timeout_seconds: Option<FloatArg>,
}

/// The body of a `kumosql/shared-core/v1` document.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SharedCoreOutput {
    pub source: SnapshotSource,
    /// Always false: nothing ran against a warehouse.
    pub executed: bool,
    #[serde(flatten)]
    pub shared: SharedCores,
    pub evidence: String,
}

fn bounded(value: usize, low: usize, high: usize, name: &str) -> Result<usize, CliError> {
    if value < low || value > high {
        return Err(bad_args(format!("{name} must be between {low} and {high}")));
    }
    Ok(value)
}

/// Find the shared cores of a project.
pub fn shared_core(
    project: &Path,
    args: &SharedCoreArgs,
    schema: Option<&Path>,
) -> Result<Envelope<SharedCoreOutput>, CliError> {
    shared_core_with_schema(project, args, load_schema(schema)?.as_ref())
}

pub(crate) fn shared_core_with_schema(
    project: &Path,
    args: &SharedCoreArgs,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<SharedCoreOutput>, CliError> {
    let top = bounded(args.top.unwrap_or(20), 1, MAX_TOP, "--top")?;
    let min_models = bounded(
        args.min_models.unwrap_or(2),
        2,
        MAX_MIN_MODELS,
        "--min-models",
    )?;
    let max_seconds = args.max_seconds.map(FloatArg::get);
    if let Some(max) = max_seconds {
        if !max.is_finite() || max <= 0.0 || max > 3600.0 {
            return Err(bad_args(
                "--max-seconds must be a positive number up to 3600",
            ));
        }
    }
    let timeout = parse_timeout(args.timeout_seconds, "--timeout-seconds")?;
    let budget = Budget::from_max_seconds(max_seconds);
    let anchors = Anchors::new(args.repo.as_deref(), &[project]);
    let side = load_side(project, &anchors, schema, args.compiled.as_deref())?;
    let contracts = crate::stand_ins::load_stand_ins(&args.stand_ins)?;
    let options = SharedCoresOptions {
        top,
        min_models,
        stand_ins: &contracts,
        discover_stand_ins: args.discover_stand_ins.unwrap_or(true),
        timeout,
        budget,
        schema,
    };
    let shared = shared_core_advice::suggest_shared_cores(&side.pipeline, &options);
    Ok(Envelope::new(
        Command::SharedCore,
        SharedCoreOutput {
            source: side.source,
            executed: false,
            shared,
            evidence: EVIDENCE.to_string(),
        },
    ))
}
