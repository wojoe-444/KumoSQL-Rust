//! Canonical BigQuery / GoogleSQL function and date-part vocabularies.
//!
//! Keeping these sorted tables in `kumosql-sql` prevents silent drift between `kumosql-pipeline`,
//! `kumosql-types`, `kumosql-eval`, and `kumosql-analysis`. Note that `kumosql-prover` maintains
//! a Lean-verified proof-kernel subset (`volatile.rs` / `gate_kernel.rs`) that is intentionally
//! pinned separately by `experiments/proof-coverage`; its tests hold it equal to this one.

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

/// Why a built-in function can give another value when the same query runs again: the classes of
/// the prover's proof-pinned catalog (`kumosql_prover::volatile`, whose tests hold the two equal).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Volatility {
    /// A new value for every row: random values, keys, ciphertexts, model output.
    PerRow,
    /// One value per query run, from the clock.
    Clock,
    /// One value per query run, from who runs it.
    User,
    /// An aggregate whose value depends on row order or ties.
    OrderDependent,
    Approximate,
}

pub const PER_ROW_FUNCTIONS: &[&str] = &[
    "RAND",
    "GENERATE_UUID",
    "NEWID",
    "UUID",
    "KEYS.NEW_KEYSET",
    "KEYS.NEW_WRAPPED_KEYSET",
    "KEYS.ROTATE_KEYSET",
    "KEYS.ROTATE_WRAPPED_KEYSET",
    "AEAD.ENCRYPT",
    "KEYS.REWRAP_KEYSET",
    "AI.GENERATE",
    "AI.GENERATE_BOOL",
    "AI.GENERATE_DOUBLE",
    "AI.GENERATE_INT",
    "AI.IF",
    "AI.SCORE",
    "AI.CLASSIFY",
    "AI.EMBED",
    "AI.SIMILARITY",
];
pub const CLOCK_FUNCTIONS: &[&str] = &[
    "CURRENT_DATE",
    "CURRENT_DATETIME",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
];
pub const USER_FUNCTIONS: &[&str] = &["SESSION_USER", "CURRENT_USER"];
pub const ORDER_DEPENDENT_AGGREGATES: &[&str] = &[
    "ANY_VALUE",
    "ARRAY_AGG",
    "STRING_AGG",
    "ARRAY_CONCAT_AGG",
    "MAX_BY",
    "MIN_BY",
];

/// The class of a function whose value can change (case-insensitive; ignores `SAFE.`).
pub fn volatility(name: &str) -> Option<Volatility> {
    let key = canonical_upper(name);
    let key = key.as_str();
    if PER_ROW_FUNCTIONS.contains(&key) {
        Some(Volatility::PerRow)
    } else if CLOCK_FUNCTIONS.contains(&key) {
        Some(Volatility::Clock)
    } else if USER_FUNCTIONS.contains(&key) {
        Some(Volatility::User)
    } else if ORDER_DEPENDENT_AGGREGATES.contains(&key) {
        Some(Volatility::OrderDependent)
    } else if key.starts_with("APPROX_") || key.starts_with("HLL_COUNT.") {
        Some(Volatility::Approximate)
    } else {
        None
    }
}

/// Whether the same arguments can give another value: per row, by the clock or by the user.
pub fn is_volatile_function(name: &str) -> bool {
    matches!(
        volatility(name),
        Some(Volatility::PerRow | Volatility::Clock | Volatility::User)
    )
}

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

/// The argument position of the date part of a function, when it has one.
pub fn date_part_position(upper_name: &str) -> Option<usize> {
    Some(match upper_name {
        "DATE_TRUNC" | "DATETIME_TRUNC" | "TIMESTAMP_TRUNC" | "TIME_TRUNC" | "LAST_DAY" => 1,
        "DATE_DIFF" | "DATETIME_DIFF" | "TIMESTAMP_DIFF" | "TIME_DIFF" => 2,
        _ => return None,
    })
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
