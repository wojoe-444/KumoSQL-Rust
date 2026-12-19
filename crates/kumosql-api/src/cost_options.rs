//! The cost inputs of `change-report`, `untangle` and `cube-plan`: statistics exports, a
//! dry-run file and rates (see [`kumosql_analysis::cost`]). Everything is read from local files
//! the caller names; nothing is fetched.

use std::path::PathBuf;

use kumosql_analysis::cost::{CostContext, CostRates, CostStats, DryRuns};

use crate::parity_analysis::FloatArg;
use crate::{display_name, require_file, CliError, ErrorKind};

/// `--stats`, `--dry-run-bytes` and the three rate flags (the `cost_rates` of `kumosql.yaml`
/// fill the rates the command line leaves out).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CostOptions {
    /// Statistics exports: `bq show --format=json`, `INFORMATION_SCHEMA.TABLE_STORAGE`, `TABLES`
    /// and `PARTITIONS` rows, and key profiles (`APPROX_COUNT_DISTINCT`); read together.
    pub stats: Vec<PathBuf>,
    /// A file mapping an action key or a query hash to dry-run bytes.
    pub dry_run_bytes: Option<PathBuf>,
    /// Slot milliseconds per GB (2^30 bytes) scanned.
    pub slot_ms_per_gb: Option<FloatArg>,
    /// Money per TB (2^40 bytes) scanned.
    pub usd_per_tb: Option<FloatArg>,
    /// Money per slot hour.
    pub usd_per_slot_hour: Option<FloatArg>,
}

impl CostOptions {
    /// Whether no input was given: the command adds no cost fields then.
    pub fn is_empty(&self) -> bool {
        *self == CostOptions::default()
    }

    /// Read the files and check the rates. `None` when no input was given.
    pub fn context(&self) -> Result<Option<CostContext>, CliError> {
        if self.is_empty() {
            return Ok(None);
        }
        let rates = CostRates {
            slot_ms_per_gb: self.slot_ms_per_gb.map(FloatArg::get),
            usd_per_tb: self.usd_per_tb.map(FloatArg::get),
            usd_per_slot_hour: self.usd_per_slot_hour.map(FloatArg::get),
        };
        rates
            .validate()
            .map_err(|m| CliError::new(ErrorKind::BadArguments, m))?;
        let mut stats = CostStats::default();
        for path in &self.stats {
            require_file(path, "stats file")?;
            let loaded = CostStats::load(path).map_err(|e| {
                CliError::new(
                    ErrorKind::BadInput,
                    format!(
                        "the stats file {} could not be read: {e}",
                        display_name(path)
                    ),
                )
            })?;
            stats.merge(loaded);
        }
        let dry_runs = match &self.dry_run_bytes {
            Some(path) => {
                require_file(path, "dry-run file")?;
                DryRuns::load(path).map_err(|e| {
                    CliError::new(
                        ErrorKind::BadInput,
                        format!(
                            "the dry-run file {} could not be read: {e}",
                            display_name(path)
                        ),
                    )
                })?
            }
            None => DryRuns::default(),
        };
        Ok(Some(CostContext::new(stats, dry_runs, rates)))
    }
}
