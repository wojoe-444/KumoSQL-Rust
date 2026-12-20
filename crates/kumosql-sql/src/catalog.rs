//! Canonical BigQuery / GoogleSQL function and date-part vocabularies.
//!
//! Keeping these sorted tables in `kumosql-sql` prevents silent drift between `kumosql-pipeline`,
//! `kumosql-types`, `kumosql-eval`, and `kumosql-analysis`. Note that `kumosql-prover` maintains
//! a Lean-verified proof-kernel subset (`volatile.rs` / `gate_kernel.rs`) that is intentionally
//! pinned separately by `experiments/proof-coverage`.

/// BigQuery aggregate function names recognized across pipeline, lineage, and analysis crates.
/// Sorted ascending (ASCII uppercase) for binary search.
pub const BIGQUERY_AGGREGATES: &[&str] = &[
    "ANY_VALUE",
    "APPROX_COUNT_DISTINCT",
    "APPROX_QUANTILES",
    "APPROX_TOP_COUNT",
    "APPROX_TOP_SUM",
    "ARRAY_AGG",
    "ARRAY_CONCAT_AGG",
    "ARRAY_UNION_AGG",
    "AVG",
    "AVG_DISTINCT",
    "BIT_AND",
    "BIT_OR",
    "BIT_XOR",
    "CORR",
    "COUNT",
    "COUNTIF",
    "COUNT_IF",
    "COVAR_POP",
    "COVAR_SAMP",
    "GROUPING",
    "HLL_COUNT.INIT",
    "HLL_COUNT.MERGE",
    "HLL_COUNT.MERGE_PARTIAL",
    "JSON_AGG",
    "KLL_QUANTILES.MERGE_PARTIAL",
    "LOGICAL_AND",
    "LOGICAL_OR",
    "MAX",
    "MAX_BY",
    "MIN",
    "MIN_BY",
    "STDDEV",
    "STDDEV_POP",
    "STDDEV_SAMP",
    "STRING_AGG",
    "ST_CENTROID_AGG",
    "ST_EXTENT",
    "ST_UNION_AGG",
    "SUM",
    "VARIANCE",
    "VAR_POP",
    "VAR_SAMP",
];

/// BigQuery analytic/window-only function names (sorted ASCII uppercase).
pub const BIGQUERY_WINDOW_FUNCTIONS: &[&str] = &[
    "CUME_DIST",
    "DENSE_RANK",
    "FIRST_VALUE",
    "LAG",
    "LAST_VALUE",
    "LEAD",
    "NTH_VALUE",
    "NTILE",
    "PERCENTILE_CONT",
    "PERCENTILE_DISC",
    "PERCENT_RANK",
    "RANK",
    "ROW_NUMBER",
];

/// BigQuery date/time part identifiers used in `EXTRACT`, `DATE_TRUNC`, `DATE_DIFF`, etc.
/// Sorted ascending (ASCII uppercase).
pub const DATE_PARTS: &[&str] = &[
    "CENTURY",
    "DATE",
    "DATETIME",
    "DAY",
    "DAYOFWEEK",
    "DAYOFYEAR",
    "DECADE",
    "HOUR",
    "ISOWEEK",
    "ISOYEAR",
    "MICROSECOND",
    "MILLENNIUM",
    "MILLISECOND",
    "MINUTE",
    "MONTH",
    "NANOSECOND",
    "QUARTER",
    "SECOND",
    "TIME",
    "WEEK",
    "WEEK(FRIDAY)",
    "WEEK(MONDAY)",
    "WEEK(SATURDAY)",
    "WEEK(SUNDAY)",
    "WEEK(THURSDAY)",
    "WEEK(TUESDAY)",
    "WEEK(WEDNESDAY)",
    "YEAR",
];

/// Strip an optional leading `SAFE.` prefix (case-insensitive) and uppercase a dotted SQL name.
fn canonical_upper(name: &str) -> String {
    let upper = name.to_ascii_uppercase();
    upper.strip_prefix("SAFE.").unwrap_or(&upper).to_string()
}

/// Whether `name` is a recognized BigQuery aggregate function (case-insensitive; ignores `SAFE.`).
pub fn is_aggregate_name(name: &str) -> bool {
    let key = canonical_upper(name);
    BIGQUERY_AGGREGATES.binary_search(&key.as_str()).is_ok()
}

/// Whether `name` is a recognized BigQuery window-only function (case-insensitive; ignores `SAFE.`).
pub fn is_window_name(name: &str) -> bool {
    let key = canonical_upper(name);
    BIGQUERY_WINDOW_FUNCTIONS
        .binary_search(&key.as_str())
        .is_ok()
}

/// Whether `name` is a BigQuery date/time part keyword (case-insensitive).
pub fn is_date_part(name: &str) -> bool {
    let key = name.to_ascii_uppercase();
    DATE_PARTS.binary_search(&key.as_str()).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogs_are_strictly_sorted() {
        for (label, list) in [
            ("BIGQUERY_AGGREGATES", BIGQUERY_AGGREGATES),
            ("BIGQUERY_WINDOW_FUNCTIONS", BIGQUERY_WINDOW_FUNCTIONS),
            ("DATE_PARTS", DATE_PARTS),
        ] {
            for w in list.windows(2) {
                assert!(
                    w[0] < w[1],
                    "{label} not strictly sorted: {} >= {}",
                    w[0],
                    w[1]
                );
            }
        }
    }

    #[test]
    fn lookups_are_case_insensitive_and_strip_safe_prefix() {
        assert!(is_aggregate_name("sum"));
        assert!(is_aggregate_name("SAFE.COUNTIF"));
        assert!(is_aggregate_name("st_union_agg"));
        assert!(is_aggregate_name("hll_count.merge"));
        assert!(!is_aggregate_name("COALESCE"));
        assert!(is_window_name("row_number"));
        assert!(is_window_name("PERCENTILE_CONT"));
        assert!(is_date_part("dayofweek"));
    }
}
