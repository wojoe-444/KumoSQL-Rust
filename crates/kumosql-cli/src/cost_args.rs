//! The cost flags shared by `change-report`, `untangle` and `cube-plan`.

use std::path::PathBuf;

use clap::Args;
use kumosql_cli::{CostOptions, FloatArg};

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
