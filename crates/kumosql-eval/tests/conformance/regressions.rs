//! Minimized regressions from the real disagreements of the first full run, as synthetic
//! compliance blocks scored through the same pipeline as the corpus.
//!
//! Each block keeps the reference behaviour of the upstream case it was cut from (named in
//! `from`). `tracked` is the outcome the evaluator gets today. An unresolved disagreement is
//! tracked here, in the baseline and in `docs/googlesql-conformance.md`, so it can neither
//! disappear quietly nor be mistaken for a pass. When a fix changes an outcome, this test fails:
//! update `tracked`, the baseline and the document together.

use crate::conformance::score::{score_files, Config};
use crate::synthetic_file;

struct Regression {
    name: &'static str,
    /// The upstream case or cases it was minimized from.
    from: &'static str,
    /// The outcome label today.
    tracked: &'static str,
    text: &'static str,
}

const REGRESSIONS: &[Regression] = &[
    // --- unresolved evaluator disagreements -----------------------------------------------------
    Regression {
        name: "rand_calls_are_independent",
        from: "rand/different_columns, rand/join",
        tracked: "disagreement:rows",
        text: "[name=rand_calls_are_independent]\n\
               SELECT RAND() = RAND() AS same\n\
               --\n\
               ARRAY<STRUCT<same BOOL>>[{false}]\n",
    },
    Regression {
        name: "generate_uuid_per_row",
        from: "generate_uuid/different_rows",
        tracked: "disagreement:rows",
        text: "[name=generate_uuid_per_row]\n\
               SELECT COUNT(DISTINCT GENERATE_UUID()) AS cnt FROM UNNEST([1, 2, 3])\n\
               --\n\
               ARRAY<STRUCT<cnt INT64>>[{3}]\n",
    },
    Regression {
        name: "corr_with_a_constant_is_nan",
        from: "analytic_stat_aggregation/analytic_stats_double_column_corr_return_nan_value_1",
        tracked: "disagreement:rows",
        text: "[name=corr_with_a_constant_is_nan]\n\
               SELECT a, CORR(a, -942.24663687266877) OVER () AS c\n\
               FROM UNNEST([1, 2, 3, 4, 5, 6, 7, 8]) AS a\n\
               ORDER BY a\n\
               --\n\
               ARRAY<STRUCT<a INT64, c DOUBLE>>[known order:\n\
               \x20 {1, nan}, {2, nan}, {3, nan}, {4, nan}, {5, nan}, {6, nan}, {7, nan}, {8, nan}\n\
               ]\n",
    },
    Regression {
        name: "var_pop_numeric_keeps_precision",
        from: "stat_aggregation/var_pop_numeric_high_prec_values (and the var_samp and stddev forms)",
        tracked: "disagreement:rows",
        text: "[prepare_database]\n\
               CREATE TABLE TableNumericHighPrecValues AS\n\
               SELECT CAST(1 as int64) as row_id, CAST(\"1000000000000000000000000.1\" AS NUMERIC) as x UNION ALL\n\
               SELECT CAST(2 as int64)          , CAST(\"1000000000000000000000000.2\" AS NUMERIC)\n\
               --\n\
               ARRAY<STRUCT<row_id INT64, x NUMERIC>>[\n\
               \x20 {1, 1000000000000000000000000.1},\n\
               \x20 {2, 1000000000000000000000000.2}\n\
               ]\n\
               ==\n\
               [name=var_pop_numeric_keeps_precision]\n\
               SELECT VAR_POP(x) FROM TableNumericHighPrecValues\n\
               --\n\
               ARRAY<STRUCT<DOUBLE>>[{0.0025}]\n",
    },
    Regression {
        name: "stddev_pop_double_does_not_overflow",
        from: "stat_aggregation/stddev_pop_double_extreme (and stddev_samp_double_extreme)",
        tracked: "disagreement:rows",
        text: "[name=stddev_pop_double_does_not_overflow]\n\
               SELECT STDDEV_POP(x)\n\
               FROM UNNEST([1.0, 2.2e+304,-2.2e+304]) x\n\
               --\n\
               ARRAY<STRUCT<DOUBLE>>[{1.7962924780409973e+304}]\n",
    },
    Regression {
        name: "var_pop_accepts_bignumeric",
        from: "stat_aggregation/*_bignumeric_* (VAR_*, STDDEV_*, COVAR_*, CORR: 52 cases)",
        tracked: "unexpected_error",
        text: "[required_features=BIGNUMERIC_TYPE]\n\
               [name=var_pop_accepts_bignumeric]\n\
               SELECT VAR_POP(x) AS v FROM UNNEST([BIGNUMERIC '1', BIGNUMERIC '1']) AS x\n\
               --\n\
               ARRAY<STRUCT<v DOUBLE>>[{0}]\n",
    },
    Regression {
        name: "percentile_cont_accepts_bignumeric",
        from: "analytic_percentile_cont/analytic_percentile_cont_bignumeric",
        tracked: "unexpected_error",
        text: "[required_features=BIGNUMERIC_TYPE,ANALYTIC_FUNCTIONS]\n\
               [name=percentile_cont_accepts_bignumeric]\n\
               SELECT PERCENTILE_CONT(x, BIGNUMERIC '0.5') OVER () AS p\n\
               FROM UNNEST([BIGNUMERIC '1', BIGNUMERIC '3']) AS x\n\
               --\n\
               ARRAY<STRUCT<p BIGNUMERIC>>[unknown order:{2}, {2}]\n",
    },
    Regression {
        name: "numeric_range_frame_at_the_limits",
        from: "analytic_numeric_range_window_frames/numeric_range_window_asc_with_special_values_17",
        tracked: "crash",
        text: "[prepare_database]\n\
               CREATE TABLE T AS\n\
               SELECT 3 AS row_id, NUMERIC '-99999999999999999999999999999.999999999' AS v UNION ALL\n\
               SELECT 7, NUMERIC '10'\n\
               --\n\
               ARRAY<STRUCT<row_id INT64, v NUMERIC>>[unknown order:\n\
               \x20 {3, -99999999999999999999999999999.999999999},\n\
               \x20 {7, 10}\n\
               ]\n\
               ==\n\
               [required_features=ANALYTIC_FUNCTIONS]\n\
               [name=numeric_range_frame_at_the_limits]\n\
               SELECT row_id, MIN(row_id) OVER w AS first_row, MAX(row_id) OVER w AS last_row\n\
               FROM T\n\
               WINDOW w AS (ORDER BY v ASC\n\
               \x20            RANGE BETWEEN NUMERIC '99999999999999999999999999999.999999999' PRECEDING AND\n\
               \x20                          NUMERIC '99999999999999999999999999999.999999999' FOLLOWING)\n\
               --\n\
               ARRAY<STRUCT<row_id INT64, first_row INT64, last_row INT64>>[unknown order:\n\
               \x20 {3, 3, 3},\n\
               \x20 {7, 7, 7}\n\
               ]\n",
    },
    Regression {
        name: "qualify_ranks_by_an_aggregate",
        from: "qualify/qualify_group_by",
        tracked: "unexpected_error",
        text: "[required_features=ANALYTIC_FUNCTIONS,QUALIFY]\n\
               [name=qualify_ranks_by_an_aggregate]\n\
               SELECT o\n\
               FROM UNNEST([STRUCT(1 AS i, 1 AS o), (2, 2), (3, 3)])\n\
               GROUP BY o\n\
               QUALIFY RANK() OVER (ORDER BY SUM(i)) > 1\n\
               --\n\
               ARRAY<STRUCT<o INT64>>[unknown order:{2}, {3}]\n",
    },
    Regression {
        name: "pipe_where_with_a_window_function",
        from: "pipe_operators/pipe_window_in_where (and 4 more pipe_* window cases)",
        tracked: "unexpected_error",
        text: "[prepare_database]\n\
               CREATE TABLE KeyValue AS\n\
               SELECT 1 AS key, \"a\" AS value UNION ALL SELECT 2, \"b\" UNION ALL SELECT 3, \"c\"\n\
               --\n\
               ARRAY<STRUCT<key INT64, value STRING>>[unknown order:{1, \"a\"}, {2, \"b\"}, {3, \"c\"}]\n\
               ==\n\
               [required_features=PIPES,ANALYTIC_FUNCTIONS]\n\
               [name=pipe_where_with_a_window_function]\n\
               FROM KeyValue\n\
               |> WHERE RANK() OVER (ORDER BY key) = 3\n\
               --\n\
               ARRAY<STRUCT<key INT64, value STRING>>[{3, \"c\"}]\n",
    },
    Regression {
        name: "pipe_from_unnest_is_a_value_table",
        from: "pipe_syntax/from_unnest, pipe_syntax/from_subquery_value_table_scalar",
        tracked: "disagreement:value_table",
        text: "[required_features=PIPES]\n\
               [name=pipe_from_unnest_is_a_value_table]\n\
               FROM UNNEST([1, 2])\n\
               --\n\
               ARRAY<INT64>[unknown order:1, 2]\n",
    },
    Regression {
        name: "not_of_a_literal_null",
        from: "logical_functions/logical_not_null, logical_not_not_null, arithmetic_functions/arithmetic_functions_3",
        tracked: "disagreement:rows_instead_of_error",
        text: "[name=not_of_a_literal_null]\n\
               SELECT NOT NULL\n\
               --\n\
               ERROR: generic::invalid_argument: Operands of NOT cannot be literal NULL [at 1:12]\n",
    },
    // --- scorer regressions: inputs the printed rows cannot carry, and the documented divergence --
    Regression {
        name: "column_collation_is_not_in_the_printed_rows",
        from: "collation/comparison_with_column_collation_ci_eq (14 held-out disagreements before the fix)",
        tracked: "skipped:input_unconvertible",
        text: "[prepare_database]\n\
               CREATE TABLE StringTable(primary_key INT64, col_ci STRING COLLATE 'und:ci') AS\n\
               SELECT 1 primary_key, \"a\" col_ci UNION ALL SELECT 2, \"A\"\n\
               --\n\
               ARRAY<STRUCT<primary_key INT64, col_ci STRING>>[unknown order:{1, \"a\"}, {2, \"A\"}]\n\
               ==\n\
               [name=column_collation_is_not_in_the_printed_rows]\n\
               SELECT primary_key FROM StringTable WHERE col_ci = \"a\"\n\
               --\n\
               ARRAY<STRUCT<primary_key INT64>>[unknown order:{1}, {2}]\n",
    },
    Regression {
        name: "a_prepared_view_is_not_a_table",
        from: "invoke_view/invoke_trival_view, call_sql_objects/reference_constants",
        tracked: "skipped:uses_prepared_object",
        text: "[prepare_database]\n\
               CREATE VIEW SelectOne AS SELECT 1 AS a\n\
               --\n\
               ARRAY<STRUCT<a INT64>>[{1}]\n\
               ==\n\
               [name=a_prepared_view_is_not_a_table]\n\
               SELECT a FROM SelectOne\n\
               --\n\
               ARRAY<STRUCT<a INT64>>[{1}]\n",
    },
    Regression {
        name: "null_array_element_divergence",
        from: "array_constructors/construct_INT64_array_with_null (52 cases)",
        tracked: "divergence:null_array_element",
        text: "[name=null_array_element_divergence]\n\
               SELECT [1, NULL] AS a\n\
               --\n\
               ARRAY<STRUCT<a ARRAY<>>>[{ARRAY<INT64>[known order:1, NULL]}]\n",
    },
];

#[test]
fn minimized_regressions_keep_their_tracked_outcomes() {
    let mut changed = Vec::new();
    for r in REGRESSIONS {
        let file = synthetic_file(r.text);
        let run = score_files(std::slice::from_ref(&file), &Config::default());
        let id = format!("synthetic/{}", r.name);
        let result = run
            .results
            .iter()
            .find(|c| c.id == id)
            .unwrap_or_else(|| panic!("{id} is not in the synthetic block"));
        let label = result.outcome.label();
        // Overflow checks are off in release builds, so the crash there is some other outcome.
        let release_overflow = r.tracked == "crash" && !cfg!(debug_assertions);
        if label != r.tracked && !release_overflow {
            changed.push(format!(
                "{id} (from {}): tracked {}, now {label}: {}",
                r.from, r.tracked, result.detail
            ));
        }
    }
    assert!(
        changed.is_empty(),
        "update the tracked outcomes, the baseline and docs/googlesql-conformance.md:\n{}",
        changed.join("\n")
    );
}
