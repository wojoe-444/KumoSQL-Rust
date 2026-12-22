//! `kumosql asof-check`: how many period rows can one row of an as-of join match?
//!
//! An as-of join picks the version of an entity that was valid at a row's time. It returns at
//! most one version only when the periods of an entity do not overlap, and that is a fact about
//! the data. The command prints the query that checks it, and reads the caller's record of runs
//! of that query. It runs nothing itself.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use kumosql_analysis::baseline::GateResult;
use kumosql_checks::asof::{diagnose, AsOfContext, AsOfDiagnosis, MatchBound, OverlapRun};
use kumosql_checks::periods::PeriodOverlap;
use kumosql_facts::{SnapshotId, Timestamp};
use serde::Serialize;
use serde_json::Value;

use crate::gates::gated;
use crate::parity_analysis::{bad_args, bad_input};
use crate::{display_name, require_file, CliError, Command, Envelope, ErrorKind, Output};

/// The arguments of [`asof_check`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsOfCheckArgs {
    pub join: AsOfJoin,
    /// What a `NULL` start means in the overlap check.
    pub null_start: OverlapNullBound,
    /// What a `NULL` end means in the overlap check.
    pub null_end: OverlapNullBound,
    /// The recorded runs of the overlap check (JSON).
    pub runs: Option<PathBuf>,
    /// The snapshot the join reads; live data when absent.
    pub snapshot: Option<String>,
    /// The time to judge the age of a run by: RFC 3339 or seconds since 1970. The computer's
    /// clock when absent.
    pub now: Option<String>,
    /// The largest age of a run on live data, in seconds.
    pub max_age_seconds: i64,
    pub fail_on_unknown: bool,
}

/// The query to run, and the rule it checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OverlapCheck {
    /// The rule, as a run record's `check` states it.
    pub check: PeriodOverlap,
    pub description: String,
    /// Zero rows means that no two periods of an entity overlap.
    pub sql: String,
}

/// The report of [`asof_check`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AsOfCheckOutput {
    pub join: AsOfJoin,
    pub context: AsOfContext,
    /// The conclusion and its reasons. `coverage` is never established: a row can still match no
    /// period.
    pub diagnosis: AsOfDiagnosis,
    /// Whether a `LEFT` as-of join returns exactly one row per probe row.
    pub left_join_preserves_rows: bool,
    pub overlap_check: OverlapCheck,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<GateResult>,
}

fn seconds(text: &str) -> Option<Timestamp> {
    let text = text.trim();
    if let Ok(seconds) = text.parse::<i64>() {
        return Some(Timestamp(seconds));
    }
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|time| Timestamp(time.timestamp()))
}

/// The runs of a file: one record or a list. `observed_at` may be an RFC 3339 time.
fn read_runs(path: &Path) -> Result<Vec<OverlapRun>, CliError> {
    require_file(path, "--runs file")?;
    let name = display_name(path);
    let text = kumosql_pipeline::fs_paths::read_to_string(path).map_err(|_| {
        CliError::new(
            ErrorKind::NotReadable,
            format!("--runs {name} could not be read"),
        )
    })?;
    let parsed: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|_| bad_input(format!("--runs {name} is not JSON")))?;
    let records = match parsed {
        Value::Array(records) => records,
        one => vec![one],
    };
    records
        .into_iter()
        .enumerate()
        .map(|(index, mut record)| {
            let time = record["observed_at"].as_str().map(seconds);
            if let Some(time) = time {
                record["observed_at"] = time.map_or(Value::Null, |t| t.0.into());
            }
            serde_json::from_value(record).map_err(|_| {
                bad_input(format!(
                    "--runs {name}: record {index} is not a run: give check (as in overlap_check.check), result (passed, failed or inconclusive), snapshot (null for live data) and observed_at (RFC 3339 or seconds since 1970)"
                ))
            })
        })
        .collect()
}

fn clock() -> Timestamp {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    Timestamp(i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX))
}

/// `kumosql asof-check`: whether each row of an as-of join matches at most one period row, from
/// recorded runs of the period overlap check, and the query to run when there is none.
pub fn asof_check(args: &AsOfCheckArgs) -> Result<Envelope<AsOfCheckOutput>, CliError> {
    let now = match &args.now {
        Some(text) => seconds(text)
            .ok_or_else(|| bad_args("--now is not an RFC 3339 time or seconds since 1970"))?,
        None => clock(),
    };
    let context = AsOfContext {
        snapshot: args.snapshot.as_deref().map(SnapshotId::new),
        now,
        max_age_seconds: args.max_age_seconds,
    };
    let runs = match &args.runs {
        Some(path) => read_runs(path)?,
        None => Vec::new(),
    };
    // The library's messages name the field and the rule, never a value.
    let invalid = |e: kumosql_checks::TypedCheckError| bad_args(e.to_string());
    let diagnosis = diagnose(&args.join, &runs, &context).map_err(invalid)?;
    let check = PeriodOverlap {
        table: args.join.table.clone(),
        entity: args.join.keys.iter().map(|k| k.entity.clone()).collect(),
        start: args.join.start.clone(),
        end: args.join.end.clone(),
        null_start: args.null_start,
        null_end: args.null_end,
    };
    let generated = check.violation_sql().map_err(invalid)?;
    let known = diagnosis.matches == MatchBound::AtMostOne;
    let gates = args
        .fail_on_unknown
        .then(|| GateResult {
            gate: "unknown".into(),
            passed: known,
            measured: f64::from(u8::from(!known)),
            threshold: 0.0,
            offenders: Vec::new(),
            message: if known {
                "each row matches at most one period".into()
            } else {
                "a row may match several periods: see diagnosis.reasons".into()
            },
        })
        .into_iter()
        .collect();
    Ok(Envelope::new(
        Command::AsofCheck,
        AsOfCheckOutput {
            left_join_preserves_rows: diagnosis.left_join_preserves_probe_rows(),
            join: args.join.clone(),
            context,
            diagnosis,
            overlap_check: OverlapCheck {
                check,
                description: generated.description,
                sql: generated.sql,
            },
            gates,
        },
    ))
}

impl AsOfCheckArgs {
    pub(crate) fn run(&self, pretty: bool) -> Output {
        gated(asof_check(self), |r| &r.gates, pretty)
    }
}

/// The parts of [`AsOfCheckArgs`], for callers that build one.
pub use kumosql_checks::asof::{
    AsOfJoin, Edge as AsOfEdge, JoinNullBound as AsOfNullBound, KeyPair as AsOfKeyPair,
};
pub use kumosql_checks::periods::NullBound as OverlapNullBound;
