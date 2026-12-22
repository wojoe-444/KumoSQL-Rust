//! The cost flags shared by `change-report`, `ci-check`, `untangle`, `cube-plan` and `query-cost`,
//! and the prices shared by `advisor`, `model-costs` and `repeated-work`.

use std::path::PathBuf;

use clap::{Args, ValueEnum};
use kumosql_cli::{CostOptions, FloatArg, JobHistory, ModelCostsArgs, PricingArgs};

/// Inputs for estimating bytes, slot time and money. Everything is read from local files; no
/// command here runs a query or contacts BigQuery.
#[derive(Args, Debug, Clone, Default)]
pub struct CostArgs {
    /// A table statistics export: `bq show --format=json` output, or INFORMATION_SCHEMA
    /// TABLE_STORAGE / TABLES / PARTITIONS rows (CSV, a JSON array or JSON lines), or key
    /// profiles (table, column, approx_count_distinct). Repeatable. With it, each model or plan
    /// gets estimated bytes, slot time and money, each with its source or the missing input.
    #[arg(long = "stats", value_name = "FILE")]
    pub stats: Vec<PathBuf>,
    /// A file mapping an action key or a query hash (`sql_hash`) to the bytes a dry run
    /// reported; it replaces the estimate from statistics.
    #[arg(long = "dry-run-bytes", value_name = "FILE")]
    pub dry_run_bytes: Option<PathBuf>,
    /// Slot milliseconds per GB (2^30 bytes) scanned (default: `cost_rates.slot_ms_per_gb` of
    /// kumosql.yaml).
    #[arg(long = "slot-ms-per-gb", value_name = "N", value_parser = parse_rate)]
    pub slot_ms_per_gb: Option<f64>,
    /// Money per TB (2^40 bytes) scanned (default: `cost_rates.usd_per_tb`).
    #[arg(long = "usd-per-tb", value_name = "N", value_parser = parse_rate)]
    pub usd_per_tb: Option<f64>,
    /// Money per slot hour, used when --usd-per-tb is not set (default:
    /// `cost_rates.usd_per_slot_hour`).
    #[arg(long = "usd-per-slot-hour", value_name = "N", value_parser = parse_rate)]
    pub usd_per_slot_hour: Option<f64>,
}

/// What BigQuery charges a job by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Compute {
    /// The bytes it billed.
    OnDemand,
    /// Its slot time.
    Editions,
}

/// The prices of measured jobs. Without one the figures stay bytes or slot milliseconds.
#[derive(Args, Debug, Clone)]
pub struct PricingFlags {
    /// What a job is charged by: the bytes it billed (on-demand) or its slot time (editions).
    #[arg(long, value_enum, default_value = "on-demand")]
    pub compute: Compute,
    /// Money per TB (2^40 bytes) billed, with --compute on-demand (default:
    /// `cost_rates.usd_per_tb` of kumosql.yaml).
    #[arg(long = "usd-per-tb", value_name = "N", value_parser = parse_price)]
    pub usd_per_tb: Option<f64>,
    /// Money per slot hour, with --compute editions (default: `cost_rates.usd_per_slot_hour`).
    #[arg(long = "usd-per-slot-hour", value_name = "N", value_parser = parse_price, requires = "compute")]
    pub usd_per_slot_hour: Option<f64>,
}

impl PricingFlags {
    /// The prices, with the money per GB (2^30 bytes) stored for a month when the command has it.
    pub fn args(self, usd_per_gb_month: Option<f64>) -> PricingArgs {
        // `parse_price` accepted only finite numbers
        let price = |v: Option<f64>| v.and_then(|v| FloatArg::from_f64(v).ok());
        PricingArgs {
            editions: self.compute == Compute::Editions,
            usd_per_tb: price(self.usd_per_tb),
            usd_per_slot_hour: price(self.usd_per_slot_hour),
            usd_per_gb_month: price(usd_per_gb_month),
        }
    }
}

/// The part of a job history that a cost or usage report reads.
#[derive(Args, Debug, Clone, Default)]
pub struct JobWindow {
    /// Only the jobs of --jobs created at or after this time (a date, or a time such as
    /// 2026-11-01T06:00:00Z).
    #[arg(long, value_name = "TIME", requires = "jobs")]
    pub from: Option<String>,
    /// Only the jobs of --jobs created before this time.
    #[arg(long, value_name = "TIME", requires = "jobs")]
    pub to: Option<String>,
}

impl JobWindow {
    /// The history in `files`.
    pub fn history(self, files: Vec<PathBuf>) -> JobHistory {
        JobHistory {
            files,
            from: self.from,
            to: self.to,
        }
    }
}

/// A job history that adds measured costs to a report which does not need one.
#[derive(Args, Debug, Clone)]
pub struct OptionalJobCosts {
    /// A job history (JSON, JSON lines or CSV) with bytes and slot time: each finding gets the
    /// measured cost of building the models that repeat the work, the most expensive first.
    /// Repeatable; a job in two files counts once.
    #[arg(long, value_name = "FILE")]
    pub jobs: Vec<PathBuf>,
    #[command(flatten)]
    pub window: JobWindow,
    /// A job label whose value names the table a job is for; repeatable, the first one a job has
    /// wins (default: target, then action_target).
    #[arg(long = "label", value_name = "KEY", requires = "jobs")]
    pub labels: Vec<String>,
    /// What a job of --jobs is charged by: the bytes it billed (on-demand) or its slot time
    /// (editions).
    #[arg(long, value_enum, default_value = "on-demand", requires = "jobs")]
    pub compute: Compute,
    /// Money per TB (2^40 bytes) billed, with --compute on-demand (default:
    /// `cost_rates.usd_per_tb` of kumosql.yaml).
    #[arg(long = "usd-per-tb", value_name = "N", value_parser = parse_price, requires = "jobs")]
    pub usd_per_tb: Option<f64>,
    /// Money per slot hour, with --compute editions (default: `cost_rates.usd_per_slot_hour`).
    #[arg(long = "usd-per-slot-hour", value_name = "N", value_parser = parse_price, requires = "jobs")]
    pub usd_per_slot_hour: Option<f64>,
}

impl OptionalJobCosts {
    pub fn args(self) -> Option<ModelCostsArgs> {
        let pricing = PricingFlags {
            compute: self.compute,
            usd_per_tb: self.usd_per_tb,
            usd_per_slot_hour: self.usd_per_slot_hour,
        };
        if self.jobs.is_empty() {
            return None;
        }
        Some(ModelCostsArgs {
            jobs: self.window.history(self.jobs),
            pricing: pricing.args(None),
            labels: self.labels,
            list_unattributed: 0,
        })
    }
}

/// Cost figures the caller already has.
#[derive(Args, Debug, Clone, Default)]
pub struct SuppliedCosts {
    /// Cost figures you have for the changed models, as JSON: {"schema.name": {"basis":
    /// "measured", "before": 5, "after": 2}}. The basis is measured, estimate or upper_bound.
    /// They become the `cost` of each change.
    #[arg(long, value_name = "FILE")]
    pub costs: Option<PathBuf>,
}

pub fn parse_price(text: &str) -> Result<f64, String> {
    match text.parse::<f64>() {
        Ok(v) if v.is_finite() && v > 0.0 => Ok(v),
        _ => Err("expected a number above 0".into()),
    }
}

fn parse_rate(text: &str) -> Result<f64, String> {
    match text.parse::<f64>() {
        Ok(v) if v.is_finite() && v >= 0.0 => Ok(v),
        _ => Err("expected a finite number, not below 0".into()),
    }
}

impl CostArgs {
    pub fn options(self) -> CostOptions {
        // `parse_rate` accepted only finite numbers
        let rate = |v: Option<f64>| v.and_then(|v| FloatArg::from_f64(v).ok());
        CostOptions {
            stats: self.stats,
            dry_run_bytes: self.dry_run_bytes,
            slot_ms_per_gb: rate(self.slot_ms_per_gb),
            usd_per_tb: rate(self.usd_per_tb),
            usd_per_slot_hour: rate(self.usd_per_slot_hour),
        }
    }
}
