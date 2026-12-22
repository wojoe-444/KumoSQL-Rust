//! Argument parsing for `asof-check`.

use std::path::PathBuf;

use clap::{Args, ValueEnum};
use kumosql_cli::{
    AsOfCheckArgs, AsOfEdge, AsOfJoin, AsOfKeyPair, AsOfNullBound, OverlapNullBound, Request,
};

/// How the join reads a NULL start or end.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum NullBounds {
    /// Plain comparisons: a NULL bound never matches.
    NoMatch,
    /// 'p.valid_to IS NULL OR t < p.valid_to': a NULL bound is open.
    Unbounded,
}

/// What a NULL bound means in the overlap check.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum NullMeans {
    /// A data error: the row is reported.
    Invalid,
    /// An open bound.
    Unbounded,
}

impl From<NullMeans> for OverlapNullBound {
    fn from(value: NullMeans) -> Self {
        match value {
            NullMeans::Invalid => OverlapNullBound::Invalid,
            NullMeans::Unbounded => OverlapNullBound::Unbounded,
        }
    }
}

/// The gates of `asof-check --fail-on`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FailOn {
    /// A row may match several periods.
    Unknown,
}

fn key(text: &str) -> Result<AsOfKeyPair, String> {
    let (probe, entity) = text.split_once('=').unwrap_or((text, text));
    let (probe, entity) = (probe.trim(), entity.trim());
    if probe.is_empty() || entity.is_empty() {
        return Err("give PROBE=ENTITY, or one name when both sides use it".into());
    }
    Ok(AsOfKeyPair {
        probe: probe.into(),
        entity: entity.into(),
    })
}

/// `kumosql asof-check`.
#[derive(Debug, Args)]
pub struct AsOfCheck {
    /// The table with one row per period, such as proj.pricing.prices.
    #[arg(long, value_name = "TABLE")]
    table: String,
    /// A key equality of the join: PROBE=ENTITY, the column of the joined rows and the column of
    /// --table, or one name when both use it; repeatable.
    #[arg(long = "key", value_name = "PROBE=ENTITY", required = true, value_parser = key)]
    keys: Vec<AsOfKeyPair>,
    /// The start column of a period.
    #[arg(long, value_name = "COLUMN")]
    start: String,
    /// The end column of a period.
    #[arg(long, value_name = "COLUMN")]
    end: String,
    /// The time column that is compared with the period.
    #[arg(long, value_name = "COLUMN")]
    probe_time: String,
    /// The join tests start < time (default: start <= time).
    #[arg(long)]
    exclusive_start: bool,
    /// The join tests time <= end (default: time < end).
    #[arg(long)]
    inclusive_end: bool,
    /// How the join reads a NULL start or end.
    #[arg(long, value_enum, value_name = "READING", default_value = "unbounded")]
    null_bounds: NullBounds,
    /// What a NULL start means in the overlap check.
    #[arg(long, value_enum, value_name = "MEANING", default_value = "invalid")]
    null_start: NullMeans,
    /// What a NULL end means in the overlap check.
    #[arg(long, value_enum, value_name = "MEANING", default_value = "unbounded")]
    null_end: NullMeans,
    /// Your record of runs of the overlap check (JSON): objects with check, result, snapshot and
    /// observed_at.
    #[arg(long, value_name = "FILE")]
    runs: Option<PathBuf>,
    /// The snapshot the join reads. Then only runs on that snapshot count.
    #[arg(long, value_name = "ID")]
    snapshot: Option<String>,
    /// The time to judge the age of a run by: RFC 3339 or seconds since 1970 (default: now).
    #[arg(long, value_name = "TIME")]
    now: Option<String>,
    /// The largest age of a run on live data.
    #[arg(long, value_name = "SECONDS", default_value_t = 86_400)]
    max_age_seconds: i64,
    /// Exit with status 3 on this.
    #[arg(long = "fail-on", value_enum, value_name = "GATE")]
    fail_on: Vec<FailOn>,
    /// Read local files only (the only mode).
    #[arg(long)]
    offline: bool,
    /// Indent the JSON.
    #[arg(long)]
    pretty: bool,
}

impl AsOfCheck {
    pub fn request(self) -> (Request, bool) {
        let request = Request::AsofCheck(AsOfCheckArgs {
            join: AsOfJoin {
                table: self.table,
                keys: self.keys,
                start: self.start,
                end: self.end,
                probe_time: self.probe_time,
                lower: if self.exclusive_start {
                    AsOfEdge::Exclusive
                } else {
                    AsOfEdge::Inclusive
                },
                upper: if self.inclusive_end {
                    AsOfEdge::Inclusive
                } else {
                    AsOfEdge::Exclusive
                },
                null_bounds: match self.null_bounds {
                    NullBounds::NoMatch => AsOfNullBound::NoMatch,
                    NullBounds::Unbounded => AsOfNullBound::Unbounded,
                },
            },
            null_start: self.null_start.into(),
            null_end: self.null_end.into(),
            runs: self.runs,
            snapshot: self.snapshot,
            now: self.now,
            max_age_seconds: self.max_age_seconds,
            fail_on_unknown: self.fail_on.contains(&FailOn::Unknown),
        });
        (request, self.pretty)
    }
}
