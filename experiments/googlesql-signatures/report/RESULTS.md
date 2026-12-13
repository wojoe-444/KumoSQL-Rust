# Generated signatures versus KumoSQL's rules

Written by `cargo run -- compare` from committed inputs only. Table: https://github.com/google/googlesql 2026.12.2 (2222014a4f44d99f2e2029f7fc315329ba451efd).

Verdicts compare each system with the truth of its set. The generated table is never the truth.

## Calls with a truth

| System and set | Calls | Correct | Wrong | False rejection | Missed rejection | Unknown | Failed |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Generated, #310 analyzer | 88 | 88 | 0 | 0 | 0 | 0 | 0 |
| KumoSQL, #310 analyzer | 88 | 86 | 0 | 0 | 0 | 2 | 0 |
| Generated, #305 fixtures, dev | 23 | 14 | 0 | 0 | 0 | 9 | 0 |
| KumoSQL, #305 fixtures, dev | 23 | 23 | 0 | 0 | 0 | 0 | 0 |
| Generated + override, #305 fixtures, dev | 23 | 14 | 0 | 0 | 0 | 9 | 0 |

| Change from KumoSQL to generated | Analyzer | Fixtures |
| --- | ---: | ---: |
| both_correct | 86 | 14 |
| generated_unknown_rust_correct | 0 | 9 |
| newly_correct | 2 | 0 |

### Every call where the two differ or either is not correct (11)

| Case | Inputs | Truth | Generated | KumoSQL | Change |
| --- | --- | --- | --- | --- | --- |
| `bigquery:coerce/numeric_plus_float_literal#1` | $add(NUMERIC, DOUBLE literal) | NUMERIC from (NUMERIC, NUMERIC) | NUMERIC (FN_ADD_NUMERIC) | unknown | newly_correct |
| `maximum:coerce/numeric_plus_float_literal#1` | $add(NUMERIC, DOUBLE literal) | NUMERIC from (NUMERIC, NUMERIC) | NUMERIC (FN_ADD_NUMERIC) | unknown | newly_correct |
| `round/round_numeric_with_round_half_even` | round(NUMERIC, INT64 literal, STRING literal) | NUMERIC | unsupported: no represented signature matches and round has 2 signature(s) not represented | NUMERIC | generated_unknown_rust_correct |
| `round/round_numeric_with_round_half_even_unaffected` | round(NUMERIC, INT64 literal, STRING literal) | NUMERIC | unsupported: no represented signature matches and round has 2 signature(s) not represented | NUMERIC | generated_unknown_rust_correct |
| `round/round_numeric_with_round_half_away_from_zero` | round(NUMERIC, INT64 literal, STRING literal) | NUMERIC | unsupported: no represented signature matches and round has 2 signature(s) not represented | NUMERIC | generated_unknown_rust_correct |
| `round/round_numeric_with_round_half_away_from_zero_unaffected` | round(NUMERIC, INT64 literal, STRING literal) | NUMERIC | unsupported: no represented signature matches and round has 2 signature(s) not represented | NUMERIC | generated_unknown_rust_correct |
| `round/round_numeric_with_null_rounding_mode` | round(NUMERIC, INT64 literal, NULL) | NUMERIC | unsupported: no represented signature matches and round has 2 signature(s) not represented | NUMERIC | generated_unknown_rust_correct |
| `round/round_bignumeric_with_round_half_even` | round(BIGNUMERIC, INT64 literal, STRING literal) | BIGNUMERIC | unsupported: no represented signature matches and round has 2 signature(s) not represented | BIGNUMERIC | generated_unknown_rust_correct |
| `round/round_bignumeric_with_round_half_even_unaffected` | round(BIGNUMERIC, INT64 literal, STRING literal) | BIGNUMERIC | unsupported: no represented signature matches and round has 2 signature(s) not represented | BIGNUMERIC | generated_unknown_rust_correct |
| `round/round_bignumeric_with_round_half_away_from_zero` | round(BIGNUMERIC, INT64 literal, STRING literal) | BIGNUMERIC | unsupported: no represented signature matches and round has 2 signature(s) not represented | BIGNUMERIC | generated_unknown_rust_correct |
| `round/round_bignumeric_with_round_half_away_from_zero_unaffected` | round(BIGNUMERIC, INT64 literal, STRING literal) | BIGNUMERIC | unsupported: no represented signature matches and round has 2 signature(s) not represented | BIGNUMERIC | generated_unknown_rust_correct |

### Calls the BigQuery override changes (1)

Profile `bigquery` is #310's flag list. The override adds `FEATURE_DISABLE_FLOAT32`, because BigQuery has no FLOAT32 type.

| Case | Inputs | Truth | `bigquery` | With override | KumoSQL |
| --- | --- | --- | --- | --- | --- |
| `null/round_null` | round(NULL) | - | FLOAT32 (FN_ROUND_FLOAT) | FLOAT64 (FN_ROUND_DOUBLE) | unknown |

## Spec probes without a truth

39 of 51 agree. Disagreements are unresolved until a fixture, the analyzer or BigQuery documentation settles them.

| Probe | Tags | Inputs | Generated | With override | KumoSQL | |
| --- | --- | --- | --- | --- | --- | --- |
| `num/int_plus_int` | overloaded_numeric | $add(INT64, INT64) | INT64 (FN_ADD_INT64) | same | INT64 | agree |
| `num/int_plus_numeric` | overloaded_numeric,implicit_coercion | $add(INT64, NUMERIC) | NUMERIC (FN_ADD_NUMERIC) | same | NUMERIC | agree |
| `num/numeric_plus_bignumeric` | overloaded_numeric,implicit_coercion | $add(NUMERIC, BIGNUMERIC) | BIGNUMERIC (FN_ADD_BIGNUMERIC) | same | BIGNUMERIC | agree |
| `num/numeric_plus_float64` | overloaded_numeric,implicit_coercion | $add(NUMERIC, DOUBLE) | FLOAT64 (FN_ADD_DOUBLE) | same | FLOAT64 | agree |
| `num/numeric_plus_float_literal` | overloaded_numeric,literal | $add(NUMERIC, DOUBLE literal) | NUMERIC (FN_ADD_NUMERIC) | same | unknown | disagree |
| `num/int_plus_float_literal` | overloaded_numeric,literal | $add(INT64, DOUBLE literal) | FLOAT64 (FN_ADD_DOUBLE) | same | FLOAT64 | agree |
| `num/bignumeric_times_int_literal` | overloaded_numeric,literal | $multiply(BIGNUMERIC, INT64 literal) | BIGNUMERIC (FN_MULTIPLY_BIGNUMERIC) | same | BIGNUMERIC | agree |
| `num/int_div_int` | overloaded_numeric | $divide(INT64, INT64) | FLOAT64 (FN_DIVIDE_DOUBLE) | same | FLOAT64 | agree |
| `num/int_literal_div_int_literal` | overloaded_numeric,literal | $divide(INT64 literal, INT64 literal) | FLOAT64 (FN_DIVIDE_DOUBLE) | same | FLOAT64 | agree |
| `num/div_int_numeric` | overloaded_numeric | div(INT64, NUMERIC) | NUMERIC (FN_DIV_NUMERIC) | same | NUMERIC | agree |
| `num/mod_float64` | overloaded_numeric,invalid_call | mod(DOUBLE, INT64 literal) | no matching signature | same | rejected (operand) | agree |
| `num/pow_int_int` | overloaded_numeric | pow(INT64, INT64) | FLOAT64 (FN_POW_DOUBLE) | same | FLOAT64 | agree |
| `num/sqrt_bignumeric` | overloaded_numeric | sqrt(BIGNUMERIC) | BIGNUMERIC (FN_SQRT_BIGNUMERIC) | same | BIGNUMERIC | agree |
| `num/round_int` | overloaded_numeric | round(INT64) | FLOAT64 (FN_ROUND_DOUBLE) | same | FLOAT64 | agree |
| `num/round_int_literal` | overloaded_numeric,literal | round(INT64 literal) | FLOAT64 (FN_ROUND_DOUBLE) | same | FLOAT64 | agree |
| `num/avg_int` | overloaded_numeric | avg(INT64) | FLOAT64 (FN_AVG_INT64) | same | FLOAT64 | agree |
| `num/sum_numeric` | overloaded_numeric | sum(NUMERIC) | NUMERIC (FN_SUM_NUMERIC) | same | NUMERIC | agree |
| `num/ieee_divide_int` | overloaded_numeric | ieee_divide(INT64, INT64) | FLOAT64 (FN_IEEE_DIVIDE_DOUBLE) | same | FLOAT64 | agree |
| `num/negate_numeric` | overloaded_numeric | $unary_minus(NUMERIC) | NUMERIC (FN_UNARY_MINUS_NUMERIC) | same | NUMERIC | agree |
| `date/date_minus_date` | overloaded_temporal | $subtract(DATE, DATE) | INTERVAL (FN_SUBTRACT_DATE) | same | INTERVAL | agree |
| `date/date_plus_int` | overloaded_temporal,feature_flag | $add(DATE, INT64) | no matching signature | same | DATE | disagree |
| `date/timestamp_plus_interval` | overloaded_temporal | $add(TIMESTAMP, INTERVAL) | TIMESTAMP (FN_ADD_TIMESTAMP_INTERVAL) | same | TIMESTAMP | agree |
| `date/interval_times_float64` | overloaded_temporal | $multiply(INTERVAL, DOUBLE) | INTERVAL (FN_MULTIPLY_INTERVAL_DOUBLE) | same | INTERVAL | agree |
| `poly/coalesce_int_float64` | polymorphic,supertype | coalesce(INT64, DOUBLE) | FLOAT64 (FN_COALESCE) | same | FLOAT64 | agree |
| `poly/coalesce_int_numeric_literal_float` | polymorphic,supertype,literal | coalesce(INT64, NUMERIC, DOUBLE literal) | NUMERIC (FN_COALESCE) | same | NUMERIC | agree |
| `poly/coalesce_date_string_literal` | polymorphic,supertype,literal | coalesce(DATE, STRING literal) | DATE (FN_COALESCE) | same | DATE | agree |
| `poly/ifnull_date_datetime` | polymorphic,supertype | ifnull(DATE, DATETIME) | DATETIME (FN_IFNULL) | same | DATETIME | agree |
| `poly/if_int_float_literal` | polymorphic,supertype,literal | if(BOOL, INT64, DOUBLE literal) | FLOAT64 (FN_IF) | same | FLOAT64 | agree |
| `poly/greatest_int_numeric_float64` | polymorphic,supertype | greatest(INT64, NUMERIC, DOUBLE) | FLOAT64 (FN_GREATEST) | same | FLOAT64 | agree |
| `poly/least_literals` | polymorphic,supertype,literal | least(INT64 literal, DOUBLE literal) | FLOAT64 (FN_LEAST) | same | FLOAT64 | agree |
| `poly/coalesce_string_int` | polymorphic,invalid_call | coalesce(STRING, INT64) | no matching signature | same | unknown | disagree |
| `poly/coalesce_timestamp_datetime` | polymorphic,invalid_call | coalesce(TIMESTAMP, DATETIME) | no matching signature | same | unknown | disagree |
| `array/make_int_float_literals` | array,supertype,literal | $make_array(INT64 literal, DOUBLE literal) | ARRAY<FLOAT64> (FN_MAKE_ARRAY) | same | ARRAY<FLOAT64> | agree |
| `array/make_numeric_int_literal` | array,supertype,literal | $make_array(NUMERIC, INT64 literal) | ARRAY<NUMERIC> (FN_MAKE_ARRAY) | same | ARRAY<NUMERIC> | agree |
| `array/length_empty` | array,untyped_null | array_length([]) | INT64 (FN_ARRAY_LENGTH) | same | INT64 | agree |
| `array/reverse_strings` | array | array_reverse(ARRAY<STRING>) | ARRAY<STRING> (FN_ARRAY_REVERSE) | same | ARRAY<STRING> | agree |
| `array/concat_same` | array | array_concat(ARRAY<INT64>, ARRAY<INT64>) | ARRAY<INT64> (FN_ARRAY_CONCAT) | same | ARRAY<INT64> | agree |
| `array/concat_int_float64` | array,invalid_call | array_concat(ARRAY<INT64>, ARRAY<DOUBLE>) | unsupported: supertype of different ARRAY types is not modelled | same | unknown | disagree |
| `array/concat_empty_typed` | array,untyped_null | array_concat([], ARRAY<STRING>) | ARRAY<STRING> (FN_ARRAY_CONCAT) | same | ARRAY<STRING> | agree |
| `null/abs_null` | untyped_null | abs(NULL) | INT64 (FN_ABS_INT64) | same | unknown | disagree |
| `null/round_null` | untyped_null,bigquery_override | round(NULL) | FLOAT32 (FN_ROUND_FLOAT) | FLOAT64 (FN_ROUND_DOUBLE) | unknown | disagree |
| `null/ieee_divide_nulls` | untyped_null,bigquery_override | ieee_divide(NULL, NULL) | FLOAT64 (FN_IEEE_DIVIDE_DOUBLE) | same | FLOAT64 | agree |
| `null/add_null_null` | untyped_null | $add(NULL, NULL) | INT64 (FN_ADD_INT64) | same | unknown | disagree |
| `null/coalesce_nulls` | untyped_null,polymorphic | coalesce(NULL, NULL) | INT64 (FN_COALESCE) | same | INT64 | agree |
| `null/sum_null` | untyped_null | sum(NULL) | INT64 (FN_SUM_INT64) | same | unknown | disagree |
| `null/negate_null` | untyped_null | $unary_minus(NULL) | INT64 (FN_UNARY_MINUS_INT64) | same | unknown | disagree |
| `invalid/string_plus_int_literal` | invalid_call | $add(STRING, INT64 literal) | no matching signature | same | rejected (operand) | agree |
| `invalid/sum_string` | invalid_call | sum(STRING) | no matching signature | same | rejected (operand) | agree |
| `invalid/avg_date` | invalid_call | avg(DATE) | no matching signature | same | rejected (operand) | agree |
| `invalid/sqrt_string_literal` | invalid_call,literal | sqrt(STRING literal) | no matching signature | same | unknown | disagree |
| `invalid/abs_arity` | invalid_call | abs(INT64, INT64) | no matching signature | same | INT64 | disagree |

## Rule tables

| Rule | Pairs | Agree | Differ |
| --- | ---: | ---: | ---: |
| implicit coercion of a value | 306 | 306 | 0 |
| coercion of an untyped literal | 68 | 67 | 1 |
| common supertype of two values | 91 | 91 | 0 |
| common supertype of a value and an untyped literal | 39 | 39 | 0 |

In the profile `bigquery`. The generated rules come straight from `cast.cc` and `GetCommonSuperTypeImpl`; KumoSQL's from `kumosql_types::{can_coerce, literal_can_coerce, common_supertype, gtype::supertype}`.

**coercion of an untyped literal**

| Case | Generated | KumoSQL |
| --- | --- | --- |
| INT64 literal -> FLOAT32 | true | false |

Explicit casts between the 14 BigQuery kinds (182 ordered pairs), by cast-table entry: Explicit 44, ExplicitOrLiteral 2, ExplicitOrLiteralOrParameter 4, Implicit 7, none 125. KumoSQL has no table of valid explicit casts to compare with.

## Inputs left out

Analyzer calls to sample functions not reconstructed: {"SAFE error mode": 4, "argument not reconstructed: literal of type ARRAY not reconstructed": 2, "argument not reconstructed: node GetStructField not reconstructed": 2, "call with field children": 2}.

Fixture candidates (one call to a sample function, 222 development files) left out: {"case reason non_bigquery_type": 7, "complex argument": 50, "complex operator expression": 82}.

## Not represented as data

- cast.cc: duplicate ADD_TO_MAP(RANGE, JSON) ignored, as InsertIfNotPresent does
- cast.cc: the universal VARIANT casts are added by a loop over every TypeKind; not represented (VARIANT needs FEATURE_VARIANT_TYPE, off in both profiles)
- cast.cc: GetCastProperty gates non-identity VARIANT casts on FEATURE_VARIANT_TYPE in code
- round: registered 2 times under code conditions; occurrence 0 taken (FEATURE_ROUND_WITH_ROUNDING_MODE is enabled in both profiles)
- round: signature dropped, FN_ROUND_WITH_ROUNDING_MODE_NUMERIC: argument type OPAQUE<RoundingModeEnumType> is not modelled
- round: signature dropped, FN_ROUND_WITH_ROUNDING_MODE_BIGNUMERIC: argument type OPAQUE<RoundingModeEnumType> is not modelled
- greatest: set_pre_resolution_argument_constraint(absl::bind_front(&CheckGreatestLeastArguments, "GREATEST")) runs C++ code before or after matching; not applied
- least: set_pre_resolution_argument_constraint(absl::bind_front(&CheckGreatestLeastArguments, "LEAST")) runs C++ code before or after matching; not applied
- array_concat: set_pre_resolution_argument_constraint(&CheckArrayConcatArguments) runs C++ code before or after matching; not applied
- coercer.cc: signature matching, cost ranking, templated-type inference and supertype selection are code; the resolver re-implements them by hand
