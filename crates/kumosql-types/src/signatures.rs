//! Result types of GoogleSQL operators and built-in functions.
//!
//! Each rule maps a call's argument types to its result type, or to unknown when the arguments do not
//! fix one. The tables follow the GoogleSQL function reference (`docs/*_functions.md` and
//! `docs/operators.md` in google/googlesql): the "Return type" of each function and, for numeric
//! functions, their input-to-output tables. Polymorphic signatures resolve their type variables from
//! the arguments: `T` (MIN, MAX, ANY_VALUE, LAG, ...), `ARRAY<T>` (ARRAY_AGG, ARRAY_REVERSE, the element
//! of ARRAY_FIRST, ...) and the numeric supertype (COALESCE, IFNULL, GREATEST, `+`, ...).
//!
//! `SAFE.f(...)` has the type of `f(...)`: only the error becomes NULL.
//!
//! The entry points take [`ExprType`]s so literal coercion applies (`1 + numeric_col` is NUMERIC). A
//! name that is not a built-in, or arguments no signature accepts, give an unknown type.

use std::collections::{BTreeSet, HashMap};
use std::sync::OnceLock;

use crate::gtype::{supertype, ExprType, GType, LiteralKind, StructField};

const F64: &str = "FLOAT64";
const NUM: [&str; 8] = [
    "INT32",
    "INT64",
    "UINT32",
    "UINT64",
    "NUMERIC",
    "BIGNUMERIC",
    "FLOAT32",
    "FLOAT64",
];

type Unary = HashMap<&'static str, &'static str>;
type Binary = HashMap<(&'static str, &'static str), &'static str>;

fn row(outputs: [&'static str; 8]) -> Unary {
    NUM.iter()
        .zip(outputs)
        .filter(|(_, o)| *o != "ERROR")
        .map(|(i, o)| (*i, o))
        .collect()
}

fn table(rows: &[(&'static str, &[&'static str])], columns: &[&'static str]) -> Binary {
    let mut out = HashMap::new();
    for (left, outputs) in rows {
        for (right, result) in columns.iter().zip(outputs.iter()) {
            if *result != "ERROR" {
                out.insert((*left, *right), *result);
            }
        }
    }
    out
}

struct Tables {
    unary: HashMap<&'static str, Unary>,
    binary: HashMap<&'static str, Binary>,
    fixed: HashMap<String, GType>,
}

fn tables() -> &'static Tables {
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(build_tables)
}

fn build_tables() -> Tables {
    let to_double = row([F64, F64, F64, F64, "NUMERIC", "BIGNUMERIC", F64, F64]);
    let same: Unary = NUM.iter().map(|k| (*k, *k)).collect();
    let with_interval = |mut m: Unary| {
        m.insert("INTERVAL", "INTERVAL");
        m
    };
    let sum = row([
        "INT64",
        "INT64",
        "UINT64",
        "UINT64",
        "NUMERIC",
        "BIGNUMERIC",
        F64,
        F64,
    ]);
    let mut unary: HashMap<&'static str, Unary> = HashMap::new();
    unary.insert("ABS", same.clone());
    unary.insert("SIGN", same);
    for name in [
        "CEIL", "CEILING", "FLOOR", "ROUND", "TRUNC", "EXP", "RADIANS", "DEGREES", "LN", "LOG10",
        "SQRT",
    ] {
        unary.insert(name, to_double.clone());
    }
    unary.insert(
        "SAFE_NEGATE",
        row([
            "INT32",
            "INT64",
            "ERROR",
            "ERROR",
            "NUMERIC",
            "BIGNUMERIC",
            "FLOAT32",
            F64,
        ]),
    );
    unary.insert("AVG", with_interval(to_double.clone()));
    unary.insert("ARRAY_AVG", with_interval(to_double));
    unary.insert("SUM", with_interval(sum.clone()));
    unary.insert("ARRAY_SUM", with_interval(sum));

    let add_rows: Vec<(&'static str, &[&'static str])> = vec![
        (
            "INT32",
            &[
                "INT64",
                "INT64",
                "INT64",
                "ERROR",
                "NUMERIC",
                "BIGNUMERIC",
                F64,
                F64,
            ],
        ),
        (
            "INT64",
            &[
                "INT64",
                "INT64",
                "INT64",
                "ERROR",
                "NUMERIC",
                "BIGNUMERIC",
                F64,
                F64,
            ],
        ),
        (
            "UINT32",
            &[
                "INT64",
                "INT64",
                "UINT64",
                "UINT64",
                "NUMERIC",
                "BIGNUMERIC",
                F64,
                F64,
            ],
        ),
        (
            "UINT64",
            &[
                "ERROR",
                "ERROR",
                "UINT64",
                "UINT64",
                "NUMERIC",
                "BIGNUMERIC",
                F64,
                F64,
            ],
        ),
        (
            "NUMERIC",
            &[
                "NUMERIC",
                "NUMERIC",
                "NUMERIC",
                "NUMERIC",
                "NUMERIC",
                "BIGNUMERIC",
                F64,
                F64,
            ],
        ),
        (
            "BIGNUMERIC",
            &[
                "BIGNUMERIC",
                "BIGNUMERIC",
                "BIGNUMERIC",
                "BIGNUMERIC",
                "BIGNUMERIC",
                "BIGNUMERIC",
                F64,
                F64,
            ],
        ),
        ("FLOAT32", &[F64; 8]),
        ("FLOAT64", &[F64; 8]),
    ];
    let mut sub_rows = add_rows.clone();
    for (k, v) in sub_rows.iter_mut() {
        if *k == "UINT32" {
            *v = &[
                "INT64",
                "INT64",
                "INT64",
                "INT64",
                "NUMERIC",
                "BIGNUMERIC",
                F64,
                F64,
            ];
        } else if *k == "UINT64" {
            *v = &[
                "ERROR",
                "ERROR",
                "INT64",
                "INT64",
                "NUMERIC",
                "BIGNUMERIC",
                F64,
                F64,
            ];
        }
    }
    const INT_TO_DOUBLE: &[&str] = &[F64, F64, F64, F64, "NUMERIC", "BIGNUMERIC", F64, F64];
    let divide_rows: Vec<(&'static str, &[&'static str])> = vec![
        ("INT32", INT_TO_DOUBLE),
        ("INT64", INT_TO_DOUBLE),
        ("UINT32", INT_TO_DOUBLE),
        ("UINT64", INT_TO_DOUBLE),
        (
            "NUMERIC",
            &[
                "NUMERIC",
                "NUMERIC",
                "NUMERIC",
                "NUMERIC",
                "NUMERIC",
                "BIGNUMERIC",
                F64,
                F64,
            ],
        ),
        (
            "BIGNUMERIC",
            &[
                "BIGNUMERIC",
                "BIGNUMERIC",
                "BIGNUMERIC",
                "BIGNUMERIC",
                "BIGNUMERIC",
                "BIGNUMERIC",
                F64,
                F64,
            ],
        ),
        ("FLOAT32", &[F64; 8]),
        ("FLOAT64", &[F64; 8]),
    ];
    let int_div_rows: Vec<(&'static str, &[&'static str])> = vec![
        (
            "INT32",
            &["INT64", "INT64", "INT64", "ERROR", "NUMERIC", "BIGNUMERIC"],
        ),
        (
            "INT64",
            &["INT64", "INT64", "INT64", "ERROR", "NUMERIC", "BIGNUMERIC"],
        ),
        (
            "UINT32",
            &[
                "INT64",
                "INT64",
                "UINT64",
                "UINT64",
                "NUMERIC",
                "BIGNUMERIC",
            ],
        ),
        (
            "UINT64",
            &[
                "ERROR",
                "ERROR",
                "UINT64",
                "UINT64",
                "NUMERIC",
                "BIGNUMERIC",
            ],
        ),
        (
            "NUMERIC",
            &[
                "NUMERIC",
                "NUMERIC",
                "NUMERIC",
                "NUMERIC",
                "NUMERIC",
                "BIGNUMERIC",
            ],
        ),
        (
            "BIGNUMERIC",
            &[
                "BIGNUMERIC",
                "BIGNUMERIC",
                "BIGNUMERIC",
                "BIGNUMERIC",
                "BIGNUMERIC",
                "BIGNUMERIC",
            ],
        ),
    ];
    let pow_rows = divide_rows.clone();
    let mut binary: HashMap<&'static str, Binary> = HashMap::new();
    for name in ["+", "SAFE_ADD", "*", "SAFE_MULTIPLY"] {
        binary.insert(name, table(&add_rows, &NUM));
    }
    for name in ["-", "SAFE_SUBTRACT"] {
        binary.insert(name, table(&sub_rows, &NUM));
    }
    for name in ["/", "SAFE_DIVIDE"] {
        binary.insert(name, table(&divide_rows, &NUM));
    }
    for name in ["DIV", "MOD"] {
        binary.insert(name, table(&int_div_rows, &NUM[..6]));
    }
    for name in ["POW", "POWER", "LOG"] {
        binary.insert(name, table(&pow_rows, &NUM));
    }

    Tables {
        unary,
        binary,
        fixed: build_fixed(),
    }
}

fn build_fixed() -> HashMap<String, GType> {
    let mut fixed: HashMap<String, GType> = HashMap::new();
    let mut put = |t: GType, names: &[&str]| {
        for name in names {
            fixed.insert((*name).to_string(), t.clone());
        }
    };
    put(
        GType::Int64,
        &[
            "COUNT",
            "COUNTIF",
            "COUNT_IF",
            "APPROX_COUNT_DISTINCT",
            "ROW_NUMBER",
            "RANK",
            "DENSE_RANK",
            "NTILE",
            "GROUPING",
            "LENGTH",
            "CHAR_LENGTH",
            "CHARACTER_LENGTH",
            "BYTE_LENGTH",
            "OCTET_LENGTH",
            "STRPOS",
            "INSTR",
            "ASCII",
            "UNICODE",
            "REGEXP_INSTR",
            "EDIT_DISTANCE",
            "FARM_FINGERPRINT",
            "ARRAY_LENGTH",
            "BIT_COUNT",
            "DATE_DIFF",
            "DATETIME_DIFF",
            "TIMESTAMP_DIFF",
            "TIME_DIFF",
            "UNIX_DATE",
            "UNIX_SECONDS",
            "UNIX_MILLIS",
            "UNIX_MICROS",
            "RANGE_BUCKET",
            "ARRAY_OFFSET",
            "HLL_COUNT.EXTRACT",
            "HLL_COUNT.MERGE",
            "S2_CELLIDFROMPOINT",
            "ST_DIMENSION",
            "ST_NUMGEOMETRIES",
            "ST_NUMPOINTS",
            "ST_CLUSTERDBSCAN",
            "NET.IPV4_TO_INT64",
            "LAX_INT64",
            "BIT_CAST_TO_INT64",
            "KEYS.KEYSET_LENGTH",
        ],
    );
    put(
        GType::Float64,
        &[
            "PERCENT_RANK",
            "CUME_DIST",
            "CORR",
            "COVAR_POP",
            "COVAR_SAMP",
            "STDDEV",
            "STDDEV_POP",
            "STDDEV_SAMP",
            "VARIANCE",
            "VAR_POP",
            "VAR_SAMP",
            "IEEE_DIVIDE",
            "RAND",
            "PI",
            "COS",
            "SIN",
            "TAN",
            "ACOS",
            "ASIN",
            "ATAN",
            "ATAN2",
            "COSH",
            "SINH",
            "TANH",
            "ACOSH",
            "ASINH",
            "ATANH",
            "COT",
            "COTH",
            "CSC",
            "CSCH",
            "SEC",
            "SECH",
            "CBRT",
            "COSINE_DISTANCE",
            "EUCLIDEAN_DISTANCE",
            "MONTHS_BETWEEN",
            "ST_AREA",
            "ST_DISTANCE",
            "ST_LENGTH",
            "ST_PERIMETER",
            "ST_MAXDISTANCE",
            "ST_X",
            "ST_Y",
            "ST_AZIMUTH",
            "ST_ANGLE",
            "ST_LINELOCATEPOINT",
            "ST_HAUSDORFFDISTANCE",
            "LAX_DOUBLE",
            "FLOAT64",
            "DOUBLE",
            "LAX_FLOAT64",
            "AI.SCORE",
        ],
    );
    put(
        GType::Bool,
        &[
            "LOGICAL_AND",
            "LOGICAL_OR",
            "STARTS_WITH",
            "ENDS_WITH",
            "REGEXP_CONTAINS",
            "CONTAINS_SUBSTR",
            "IS_INF",
            "IS_NAN",
            "ARRAY_INCLUDES",
            "ARRAY_INCLUDES_ALL",
            "ARRAY_INCLUDES_ANY",
            "ARRAY_IS_DISTINCT",
            "RANGE_CONTAINS",
            "RANGE_OVERLAPS",
            "RANGE_IS_START_UNBOUNDED",
            "RANGE_IS_END_UNBOUNDED",
            "IS_FIRST",
            "IS_LAST",
            "ISERROR",
            "JSON_CONTAINS",
            "LAX_BOOL",
            "NET.IP_IN_NET",
            "ST_CONTAINS",
            "ST_COVEREDBY",
            "ST_COVERS",
            "ST_DISJOINT",
            "ST_DWITHIN",
            "ST_EQUALS",
            "ST_INTERSECTS",
            "ST_INTERSECTSBOX",
            "ST_ISCLOSED",
            "ST_ISCOLLECTION",
            "ST_ISEMPTY",
            "ST_ISRING",
            "ST_TOUCHES",
            "ST_WITHIN",
            "ST_HAUSDORFFDWITHIN",
            "AI.IF",
            "REGEXP_MATCH",
        ],
    );
    put(
        GType::String,
        &[
            "FORMAT",
            "TO_HEX",
            "TO_BASE64",
            "TO_BASE32",
            "INITCAP",
            "SOUNDEX",
            "CHR",
            "CODE_POINTS_TO_STRING",
            "SAFE_CONVERT_BYTES_TO_STRING",
            "NORMALIZE",
            "NORMALIZE_AND_CASEFOLD",
            "SPLIT_SUBSTR",
            "COLLATE",
            "GENERATE_UUID",
            "SESSION_USER",
            "TYPEOF",
            "FORMAT_DATE",
            "FORMAT_DATETIME",
            "FORMAT_TIME",
            "FORMAT_TIMESTAMP",
            "JSON_EXTRACT_SCALAR",
            "JSON_VALUE",
            "TO_JSON_STRING",
            "JSON_TYPE",
            "LAX_STRING",
            "NET.HOST",
            "NET.PUBLIC_SUFFIX",
            "NET.REG_DOMAIN",
            "NET.IP_TO_STRING",
            "NET.MAKE_NET",
            "ST_ASGEOJSON",
            "ST_ASKML",
            "ST_ASTEXT",
            "ST_GEOHASH",
            "ST_GEOMETRYTYPE",
            "AEAD.DECRYPT_STRING",
            "DETERMINISTIC_DECRYPT_STRING",
            "ZSTD_DECOMPRESS_TO_STRING",
        ],
    );
    put(
        GType::Bytes,
        &[
            "FROM_HEX",
            "FROM_BASE64",
            "FROM_BASE32",
            "CODE_POINTS_TO_BYTES",
            "MD5",
            "SHA1",
            "SHA256",
            "SHA512",
            "HLL_COUNT.INIT",
            "HLL_COUNT.MERGE_PARTIAL",
            "NET.IPV4_FROM_INT64",
            "NET.IP_FROM_STRING",
            "NET.SAFE_IP_FROM_STRING",
            "NET.IP_NET_MASK",
            "NET.IP_TRUNC",
            "ST_ASBINARY",
            "KEYS.NEW_KEYSET",
            "KEYS.ADD_KEY_FROM_RAW_BYTES",
            "KEYS.ROTATE_KEYSET",
            "KEYS.KEYSET_CHAIN",
            "KEYS.KEYSET_FROM_JSON",
            "AEAD.ENCRYPT",
            "AEAD.DECRYPT_BYTES",
            "DETERMINISTIC_ENCRYPT",
            "DETERMINISTIC_DECRYPT_BYTES",
            "HIGHWAY_FINGERPRINT128",
            "BIT_CAST_TO_BYTES",
            "ZSTD_COMPRESS",
            "ZSTD_DECOMPRESS_TO_BYTES",
        ],
    );
    put(
        GType::Date,
        &[
            "CURRENT_DATE",
            "DATE",
            "DATE_FROM_UNIX_DATE",
            "PARSE_DATE",
            "LAST_DAY",
            "NEXT_DAY",
        ],
    );
    put(
        GType::Datetime,
        &["CURRENT_DATETIME", "DATETIME", "PARSE_DATETIME"],
    );
    put(GType::Time, &["CURRENT_TIME", "TIME", "PARSE_TIME"]);
    put(
        GType::Timestamp,
        &[
            "CURRENT_TIMESTAMP",
            "TIMESTAMP",
            "PARSE_TIMESTAMP",
            "TIMESTAMP_SECONDS",
            "TIMESTAMP_MILLIS",
            "TIMESTAMP_MICROS",
            "TIMESTAMP_FROM_UNIX_SECONDS",
            "TIMESTAMP_FROM_UNIX_MILLIS",
            "TIMESTAMP_FROM_UNIX_MICROS",
        ],
    );
    put(
        GType::Interval,
        &[
            "MAKE_INTERVAL",
            "JUSTIFY_DAYS",
            "JUSTIFY_HOURS",
            "JUSTIFY_INTERVAL",
        ],
    );
    put(
        GType::Json,
        &[
            "TO_JSON",
            "SAFE_TO_JSON",
            "PARSE_JSON",
            "JSON_ARRAY",
            "JSON_OBJECT",
            "JSON_SET",
            "JSON_REMOVE",
            "JSON_STRIP_NULLS",
            "JSON_ARRAY_APPEND",
            "JSON_ARRAY_INSERT",
        ],
    );
    put(GType::Numeric, &["PARSE_NUMERIC", "PI_NUMERIC"]);
    put(GType::BigNumeric, &["PARSE_BIGNUMERIC", "PI_BIGNUMERIC"]);
    put(
        GType::Geography,
        &[
            "ST_GEOGPOINT",
            "ST_GEOGFROM",
            "ST_GEOGFROMTEXT",
            "ST_GEOGFROMGEOJSON",
            "ST_GEOGFROMWKB",
            "ST_GEOGPOINTFROMGEOHASH",
            "ST_MAKELINE",
            "ST_MAKEPOLYGON",
            "ST_MAKEPOLYGONORIENTED",
            "ST_BOUNDARY",
            "ST_BUFFER",
            "ST_BUFFERWITHTOLERANCE",
            "ST_CENTROID",
            "ST_CLOSESTPOINT",
            "ST_CONVEXHULL",
            "ST_DIFFERENCE",
            "ST_ENDPOINT",
            "ST_STARTPOINT",
            "ST_POINTN",
            "ST_EXTERIORRING",
            "ST_INTERSECTION",
            "ST_SIMPLIFY",
            "ST_SNAPTOGRID",
            "ST_UNION",
            "ST_UNION_AGG",
            "ST_LINEINTERPOLATEPOINT",
            "ST_LINESUBSTRING",
        ],
    );
    put(
        GType::array(GType::String),
        &[
            "JSON_EXTRACT_STRING_ARRAY",
            "JSON_VALUE_ARRAY",
            "JSON_KEYS",
            "LAX_STRING_ARRAY",
        ],
    );
    put(
        GType::array(GType::Int64),
        &[
            "TO_CODE_POINTS",
            "ARRAY_OFFSETS",
            "S2_COVERINGCELLIDS",
            "LAX_INT64_ARRAY",
        ],
    );
    put(GType::array(GType::Json), &["JSON_FLATTEN"]);
    put(GType::array(GType::Date), &["GENERATE_DATE_ARRAY"]);
    put(
        GType::array(GType::Timestamp),
        &["GENERATE_TIMESTAMP_ARRAY"],
    );
    put(GType::array(GType::Bool), &["LAX_BOOL_ARRAY", "BOOL_ARRAY"]);
    put(
        GType::array(GType::Float64),
        &[
            "LAX_DOUBLE_ARRAY",
            "DOUBLE_ARRAY",
            "FLOAT64_ARRAY",
            "LAX_FLOAT64_ARRAY",
        ],
    );
    put(
        GType::array(GType::Geography),
        &["ST_DUMP", "ST_DUMPPOINTS", "ST_INTERIORRINGS"],
    );
    put(
        GType::struct_of([
            ("xmin", GType::Float64),
            ("ymin", GType::Float64),
            ("xmax", GType::Float64),
            ("ymax", GType::Float64),
        ]),
        &["ST_BOUNDINGBOX", "ST_EXTENT"],
    );
    // KLL sketches: INIT and MERGE_PARTIAL give the sketch, MERGE and EXTRACT the quantiles or one point.
    for (kind, t) in [
        ("INT64", GType::Int64),
        ("DOUBLE", GType::Float64),
        ("FLOAT64", GType::Float64),
    ] {
        fixed.insert(format!("KLL_QUANTILES.INIT_{kind}"), GType::Bytes);
        for verb in ["MERGE", "EXTRACT"] {
            fixed.insert(
                format!("KLL_QUANTILES.{verb}_{kind}"),
                GType::array(t.clone()),
            );
            fixed.insert(format!("KLL_QUANTILES.{verb}_POINT_{kind}"), t.clone());
        }
    }
    fixed.insert("KLL_QUANTILES.INIT_UINT64".into(), GType::Bytes);
    fixed.insert("KLL_QUANTILES.MERGE_PARTIAL".into(), GType::Bytes);
    for verb in ["MERGE", "EXTRACT"] {
        fixed.insert(
            format!("KLL_QUANTILES.{verb}_UINT64"),
            GType::array(GType::Uint64),
        );
        fixed.insert(format!("KLL_QUANTILES.{verb}_POINT_UINT64"), GType::Uint64);
        for kind in ["INT64", "UINT64", "DOUBLE", "FLOAT64"] {
            fixed.insert(
                format!("KLL_QUANTILES.{verb}_RELATIVE_RANK_{kind}"),
                GType::Float64,
            );
        }
    }
    // GoogleSQL-only types, exact as documented (json_functions.md, bit_functions.md).
    for (name, t) in [
        ("INT32", GType::Int32),
        ("UINT32", GType::Uint32),
        ("UINT64", GType::Uint64),
        ("FLOAT", GType::Float32),
        ("LAX_INT32", GType::Int32),
        ("LAX_UINT32", GType::Uint32),
        ("LAX_UINT64", GType::Uint64),
        ("LAX_FLOAT", GType::Float32),
        ("BIT_CAST_TO_INT32", GType::Int32),
        ("BIT_CAST_TO_UINT32", GType::Uint32),
        ("BIT_CAST_TO_UINT64", GType::Uint64),
    ] {
        fixed.insert(name.into(), t);
    }
    for (name, t) in [
        ("INT32_ARRAY", GType::Int32),
        ("UINT32_ARRAY", GType::Uint32),
        ("UINT64_ARRAY", GType::Uint64),
        ("FLOAT_ARRAY", GType::Float32),
        ("LAX_INT32_ARRAY", GType::Int32),
        ("LAX_UINT32_ARRAY", GType::Uint32),
        ("LAX_UINT64_ARRAY", GType::Uint64),
        ("LAX_FLOAT_ARRAY", GType::Float32),
        ("INT64_ARRAY", GType::Int64),
        ("STRING_ARRAY", GType::String),
    ] {
        fixed.insert(name.into(), GType::array(t));
    }
    fixed
}

/// Functions whose result has the type of their first argument.
pub const SAME_AS_FIRST: &[&str] = &[
    "MIN",
    "MAX",
    "ANY_VALUE",
    "LAG",
    "LEAD",
    "FIRST_VALUE",
    "LAST_VALUE",
    "NTH_VALUE",
    "PERCENTILE_DISC",
    "ARRAY_CONCAT_AGG",
    "ARRAY_REVERSE",
    "ARRAY_SLICE",
    "ARRAY_FILTER",
    "ARRAY_FIND_ALL",
    "NULLIFZERO",
    "ZEROIFNULL",
    "NULLIFERROR",
    "BIT_AND",
    "BIT_OR",
    "BIT_XOR",
    "RANGE_INTERSECT",
    "HAVING_MAX",
    "HAVING_MIN",
];
/// Functions whose result is the element type of their first argument (an ARRAY or RANGE).
pub const ELEMENT_OF_FIRST: &[&str] = &[
    "ARRAY_FIRST",
    "ARRAY_LAST",
    "ARRAY_MIN",
    "ARRAY_MAX",
    "ARRAY_FIND",
    "RANGE_START",
    "RANGE_END",
    "OFFSET",
    "ORDINAL",
    "SAFE_OFFSET",
    "SAFE_ORDINAL",
];
/// Functions whose result is an ARRAY of their first argument's type.
pub const ARRAY_OF_FIRST: &[&str] = &["ARRAY_AGG", "APPROX_QUANTILES"];
/// STRING in, STRING out; BYTES in, BYTES out (the first argument decides).
pub const STRING_OR_BYTES: &[&str] = &[
    "LOWER",
    "UPPER",
    "LCASE",
    "UCASE",
    "LTRIM",
    "RTRIM",
    "TRIM",
    "LPAD",
    "RPAD",
    "LEFT",
    "RIGHT",
    "REPEAT",
    "REPLACE",
    "REVERSE",
    "SUBSTR",
    "SUBSTRING",
    "TRANSLATE",
    "REGEXP_EXTRACT",
    "REGEXP_REPLACE",
    "REGEXP_SUBSTR",
    "STRING_AGG",
];
/// ARRAY<STRING> in for STRING, ARRAY<BYTES> for BYTES.
pub const ARRAY_OF_STRING_OR_BYTES: &[&str] = &["SPLIT", "REGEXP_EXTRACT_ALL"];
/// Functions whose result is the supertype of all their arguments.
pub const SUPERTYPE_OF_ALL: &[&str] = &[
    "COALESCE", "IFNULL", "GREATEST", "LEAST", "IFERROR", "NULLIF",
];
/// Functions taking a predicate lambda whose result depends on the array argument only.
pub const ARRAY_LAMBDA_RESULTS: &[&str] = &[
    "ARRAY_FIND",
    "ARRAY_FIND_ALL",
    "ARRAY_OFFSET",
    "ARRAY_OFFSETS",
    "ARRAY_INCLUDES",
];
/// Aggregate functions (for the checks that need to know a call aggregates).
pub const AGGREGATE_FUNCTIONS: &[&str] = &[
    "ANY_VALUE",
    "APPROX_COUNT_DISTINCT",
    "APPROX_QUANTILES",
    "APPROX_TOP_COUNT",
    "APPROX_TOP_SUM",
    "ARRAY_AGG",
    "ARRAY_CONCAT_AGG",
    "AVG",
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
    "LOGICAL_AND",
    "LOGICAL_OR",
    "MAX",
    "MAX_BY",
    "MIN",
    "MIN_BY",
    "PERCENTILE_CONT",
    "PERCENTILE_DISC",
    "ST_EXTENT",
    "ST_UNION_AGG",
    "STDDEV",
    "STDDEV_POP",
    "STDDEV_SAMP",
    "STRING_AGG",
    "SUM",
    "VARIANCE",
    "VAR_POP",
    "VAR_SAMP",
    "KLL_QUANTILES.MERGE_PARTIAL",
];

/// The functions whose first argument keeps its type only for some input types (date part
/// functions), with those types.
fn date_part_types(name: &str) -> Option<&'static [&'static str]> {
    Some(match name {
        "DATE_ADD" | "DATE_SUB" | "ADD_MONTHS" => &["DATE", "DATETIME"],
        "DATETIME_ADD" | "DATETIME_SUB" => &["DATETIME", "TIMESTAMP"],
        "TIMESTAMP_ADD" | "TIMESTAMP_SUB" => &["TIMESTAMP"],
        "TIME_ADD" | "TIME_SUB" | "TIME_TRUNC" => &["TIME"],
        "DATE_TRUNC" | "DATETIME_TRUNC" | "TIMESTAMP_TRUNC" | "DATE_BUCKET" | "DATETIME_BUCKET"
        | "TIMESTAMP_BUCKET" => &["DATE", "DATETIME", "TIMESTAMP"],
        _ => return None,
    })
}

/// Date part functions whose first argument may be a string literal or NULL that coerces to the
/// function's home type.
fn literal_home(name: &str) -> Option<(GType, &'static [LiteralKind])> {
    Some(match name {
        "ADD_MONTHS" => (GType::Date, &[LiteralKind::String]),
        "TIMESTAMP_TRUNC" => (GType::Timestamp, &[LiteralKind::String]),
        "DATE_BUCKET" => (GType::Date, &[LiteralKind::String, LiteralKind::Null]),
        "DATETIME_BUCKET" => (GType::Datetime, &[LiteralKind::String, LiteralKind::Null]),
        "TIMESTAMP_BUCKET" => (GType::Timestamp, &[LiteralKind::String, LiteralKind::Null]),
        _ => return None,
    })
}

/// Functions with a rule of their own (below).
const RULE_NAMES: &[&str] = &[
    "GENERATE_ARRAY",
    "ARRAY_CONCAT",
    "ARRAY_TO_STRING",
    "APPROX_TOP_COUNT",
    "APPROX_TOP_SUM",
    "PERCENTILE_CONT",
    "JSON_EXTRACT",
    "JSON_QUERY",
    "JSON_EXTRACT_ARRAY",
    "JSON_QUERY_ARRAY",
    "RANGE",
    "STRING",
    "INT64",
    "BOOL",
    "GENERATE_RANGE_ARRAY",
    "CONCAT",
    "ERROR",
];

/// Functions typed by the inference itself because they take lambdas, special syntax or several
/// branches: listed so [`is_builtin`] knows them.
const SYNTAX_FUNCTIONS: &[&str] = &[
    "IF",
    "CASE",
    "EXTRACT",
    "CAST",
    "SAFE_CAST",
    "ARRAY_TRANSFORM",
    "ARRAY_ZIP",
    "WITH",
];

/// A function name as written, upper-cased with `SAFE.` removed, and whether it had the prefix.
pub fn strip_safe(name: &str) -> (String, bool) {
    let upper = name.trim_matches('`').to_ascii_uppercase();
    match upper.strip_prefix("SAFE.") {
        Some(rest) => (rest.to_string(), true),
        None => (upper, false),
    }
}

/// Every built-in function this module gives a type for.
pub fn builtin_names() -> BTreeSet<String> {
    builtin_set().clone()
}

fn builtin_set() -> &'static BTreeSet<String> {
    static SET: OnceLock<BTreeSet<String>> = OnceLock::new();
    SET.get_or_init(build_builtin_set)
}

fn build_builtin_set() -> BTreeSet<String> {
    let t = tables();
    let mut out: BTreeSet<String> = t.fixed.keys().cloned().collect();
    out.extend(t.unary.keys().map(|k| (*k).to_string()));
    out.extend(
        t.binary
            .keys()
            .filter(|k| k.chars().all(|c| c.is_ascii_alphabetic() || c == '_'))
            .map(|k| (*k).to_string()),
    );
    for list in [
        SAME_AS_FIRST,
        ELEMENT_OF_FIRST,
        ARRAY_OF_FIRST,
        STRING_OR_BYTES,
        ARRAY_OF_STRING_OR_BYTES,
        SUPERTYPE_OF_ALL,
        ARRAY_LAMBDA_RESULTS,
        RULE_NAMES,
        SYNTAX_FUNCTIONS,
    ] {
        out.extend(list.iter().map(|s| (*s).to_string()));
    }
    for name in [
        "DATE_ADD",
        "DATE_SUB",
        "ADD_MONTHS",
        "DATETIME_ADD",
        "DATETIME_SUB",
        "TIMESTAMP_ADD",
        "TIMESTAMP_SUB",
        "TIME_ADD",
        "TIME_SUB",
        "TIME_TRUNC",
        "DATE_TRUNC",
        "DATETIME_TRUNC",
        "TIMESTAMP_TRUNC",
        "DATE_BUCKET",
        "DATETIME_BUCKET",
        "TIMESTAMP_BUCKET",
    ] {
        out.insert(name.to_string());
    }
    out
}

/// Whether `name` (any case, `SAFE.` allowed) is a built-in this module types.
pub fn is_builtin(name: &str) -> bool {
    let (name, _) = strip_safe(name);
    builtin_set().contains(&name)
}

/// Whether `name` is a numeric function of one argument with an input-to-output table (ABS, SUM, ...).
pub fn is_unary_numeric(name: &str) -> bool {
    tables().unary.contains_key(name)
}

/// Whether `name` is a numeric operator or function of two arguments with a table (`+`, MOD, POW, ...).
pub fn is_binary_numeric(name: &str) -> bool {
    tables().binary.contains_key(name)
}

/// Whether the binary numeric table of `name` has a signature for the two kinds.
pub fn binary_numeric_accepts(name: &str, left: &str, right: &str) -> bool {
    tables()
        .binary
        .get(name)
        .is_some_and(|t| t.contains_key(&(left, right)))
}

/// Whether `name` is an aggregate function.
pub fn is_aggregate(name: &str) -> bool {
    let (name, _) = strip_safe(name);
    AGGREGATE_FUNCTIONS.contains(&name.as_str())
}

/// The fixed result type of a function whose result does not depend on its arguments.
pub fn fixed_type(name: &str) -> Option<&'static GType> {
    tables().fixed.get(name)
}

/// The result type of a call to the built-in `name` with non-literal argument types; `None` when the
/// arguments do not fix one (or the name is not a built-in this module types).
pub fn function_return_type(name: &str, args: &[Option<GType>]) -> Option<GType> {
    let ts: Vec<ExprType> = args.iter().map(|a| ExprType::known(a.clone())).collect();
    call_type(name, &ts).ty
}

/// The result type of a call to the built-in `name` (`SAFE.` allowed) with the given argument types.
/// Lambdas and special syntax (CASE, IF, EXTRACT, CAST) are typed by the inference, not here.
pub fn call_type(name: &str, ts: &[ExprType]) -> ExprType {
    let (name, _) = strip_safe(name);
    let name = name.as_str();
    let first = ts.first().cloned().unwrap_or_default();
    if let Some(t) = rule(name, ts) {
        return t;
    }
    let t = tables();
    if let Some(fixed) = t.fixed.get(name) {
        return ExprType::of(fixed.clone());
    }
    if t.unary.contains_key(name) {
        return unary_numeric(name, &first);
    }
    if t.binary.contains_key(name) {
        if ts.len() == 1 && name == "LOG" {
            return unary_numeric("LN", &first);
        }
        if ts.len() != 2 {
            return ExprType::unknown();
        }
        return binary_numeric(name, &ts[0], &ts[1]);
    }
    if SAME_AS_FIRST.contains(&name) {
        if first.is_null_literal() {
            return ExprType::unknown();
        }
        return first.plain();
    }
    if ELEMENT_OF_FIRST.contains(&name) {
        return match &first.ty {
            Some(GType::Array(e) | GType::Range(e)) => ExprType::known(e.as_deref().cloned()),
            _ => ExprType::unknown(),
        };
    }
    if name == "ARRAY_AGG" && first.is_null_literal() {
        return ExprType::of(GType::array(GType::Int64));
    }
    if ARRAY_OF_FIRST.contains(&name) {
        return match &first.ty {
            None => ExprType::unknown(),
            Some(_) if first.is_null_literal() => ExprType::unknown(),
            Some(GType::Array(_)) if name != "ARRAY_AGG" => ExprType::unknown(),
            Some(GType::Array(_)) => ExprType::unknown(), // ARRAY_AGG of arrays is an error in BigQuery
            Some(t) => ExprType::of(GType::array(t.clone())),
        };
    }
    if STRING_OR_BYTES.contains(&name) {
        return string_or_bytes(&first, ts.get(1..).unwrap_or(&[]));
    }
    if ARRAY_OF_STRING_OR_BYTES.contains(&name) {
        let inner = string_or_bytes(&first, ts.get(1..).unwrap_or(&[]));
        return inner
            .ty
            .map_or_else(ExprType::unknown, |t| ExprType::of(GType::array(t)));
    }
    if SUPERTYPE_OF_ALL.contains(&name) {
        return match supertype(ts) {
            None => ExprType::unknown(),
            Some(r) if r.is_null_literal() => ExprType::of(GType::Int64),
            Some(r) => r.plain(),
        };
    }
    if let Some(kinds) = date_part_types(name) {
        if first.lit.is_none() && first.kind().is_some_and(|k| kinds.contains(&k)) {
            return first.plain();
        }
        if let Some((home, lits)) = literal_home(name) {
            if first.lit.is_some_and(|l| lits.contains(&l)) {
                return ExprType::of(home);
            }
        }
        return ExprType::unknown();
    }
    ExprType::unknown()
}

fn rule(name: &str, ts: &[ExprType]) -> Option<ExprType> {
    let first = ts.first().cloned().unwrap_or_default();
    Some(match name {
        "GENERATE_ARRAY" => match supertype(&ts[..ts.len().min(3)]) {
            Some(r)
                if !r.is_null_literal()
                    && matches!(
                        r.ty,
                        Some(GType::Int64 | GType::Numeric | GType::BigNumeric | GType::Float64)
                    ) =>
            {
                ExprType::of(GType::array(r.ty.expect("matched")))
            }
            _ => ExprType::unknown(),
        },
        "ARRAY_CONCAT" => match supertype(ts) {
            Some(r) if matches!(r.ty, Some(GType::Array(_))) => r.plain(),
            _ => ExprType::unknown(),
        },
        "ARRAY_TO_STRING" => match first.ty.as_ref().and_then(GType::element) {
            Some(e @ (GType::String | GType::Bytes))
                if first.ty.as_ref().is_some_and(GType::is_array) =>
            {
                ExprType::of(e.clone())
            }
            _ => ExprType::unknown(),
        },
        "APPROX_TOP_COUNT" => match &first.ty {
            Some(t) if !first.is_null_literal() => ExprType::of(GType::array(GType::Struct(vec![
                StructField::new("value", t.clone()),
                StructField::new("count", GType::Int64),
            ]))),
            _ => ExprType::unknown(),
        },
        "APPROX_TOP_SUM" => {
            if ts.len() < 2 {
                return Some(ExprType::unknown());
            }
            let (value, weight) = (&ts[0], &ts[1]);
            match (&value.ty, &weight.ty) {
                (Some(v), Some(w)) if !value.is_null_literal() && weight.lit.is_none() => {
                    let total = match w {
                        GType::Int64 | GType::Numeric | GType::BigNumeric | GType::Float64 => {
                            w.clone()
                        }
                        _ => return Some(ExprType::unknown()),
                    };
                    ExprType::of(GType::array(GType::Struct(vec![
                        StructField::new("value", v.clone()),
                        StructField::new("sum", total),
                    ])))
                }
                _ => ExprType::unknown(),
            }
        }
        "PERCENTILE_CONT" => percentile_cont(ts),
        "JSON_EXTRACT" | "JSON_QUERY" => json_extract(&first),
        "JSON_EXTRACT_ARRAY" | "JSON_QUERY_ARRAY" => json_extract(&first)
            .ty
            .map_or_else(ExprType::unknown, |t| ExprType::of(GType::array(t))),
        "RANGE" => match supertype(&ts[..ts.len().min(2)]) {
            Some(r)
                if !r.is_null_literal()
                    && matches!(r.ty, Some(GType::Date | GType::Datetime | GType::Timestamp)) =>
            {
                ExprType::of(GType::range(r.ty.expect("matched")))
            }
            _ => ExprType::unknown(),
        },
        "STRING" => ExprType::of(GType::String),
        "INT64" => ExprType::of(GType::Int64),
        "BOOL" => ExprType::of(GType::Bool),
        "GENERATE_RANGE_ARRAY" => match &first.ty {
            Some(r @ GType::Range(_)) => ExprType::of(GType::array(r.clone())),
            _ => ExprType::unknown(),
        },
        "CONCAT" => concat(ts),
        // a value of any type: coerces like an untyped NULL, INT64 on its own
        "ERROR" => ExprType::null_literal(),
        _ => return None,
    })
}

fn percentile_cont(ts: &[ExprType]) -> ExprType {
    if ts.len() != 2 {
        return ExprType::unknown();
    }
    let (value, percentile) = (&ts[0], &ts[1]);
    let (Some(a), Some(b)) = (&value.ty, &percentile.ty) else {
        return ExprType::unknown();
    };
    if value.lit.is_some()
        || matches!(
            percentile.lit,
            Some(LiteralKind::Null | LiteralKind::String)
        )
    {
        return ExprType::unknown();
    }
    let float_ish = |t: &GType| matches!(t, GType::Int64 | GType::Float64);
    if float_ish(a) && float_ish(b) {
        return ExprType::of(GType::Float64);
    }
    if a == b && matches!(a, GType::Numeric | GType::BigNumeric) && percentile.lit.is_none() {
        return ExprType::of(a.clone());
    }
    ExprType::unknown()
}

fn json_extract(first: &ExprType) -> ExprType {
    match &first.ty {
        Some(GType::Json) => ExprType::of(GType::Json),
        Some(GType::String) => ExprType::of(GType::String),
        _ => ExprType::unknown(),
    }
}

fn numeric_kind(t: &ExprType) -> Option<&'static str> {
    if t.is_null_literal() {
        return None;
    }
    let kind = t.kind()?;
    (NUM.contains(&kind) || kind == "INTERVAL").then_some(kind)
}

/// A numeric function of one argument (`ABS`, `ROUND`, `SUM`, `AVG`, ...).
pub fn unary_numeric(name: &str, t: &ExprType) -> ExprType {
    let Some(kind) = numeric_kind(t) else {
        return ExprType::unknown();
    };
    tables()
        .unary
        .get(name)
        .and_then(|m| m.get(kind))
        .and_then(|k| GType::from_kind_name(k))
        .map_or_else(ExprType::unknown, ExprType::of)
}

/// A numeric operator or function of two arguments (`+`, `DIV`, `MOD`, `POW`, `SAFE_DIVIDE`, ...).
pub fn binary_numeric(name: &str, left: &ExprType, right: &ExprType) -> ExprType {
    let (Some(a), Some(b)) = (numeric_kind(left), numeric_kind(right)) else {
        return ExprType::unknown();
    };
    if a == "INTERVAL" || b == "INTERVAL" {
        return ExprType::unknown();
    }
    let Some(table) = tables().binary.get(name) else {
        return ExprType::unknown();
    };
    let numeric_literal =
        |t: &ExprType| matches!(t.lit, Some(LiteralKind::Int | LiteralKind::Float));
    if numeric_literal(left) || numeric_literal(right) {
        return literal_arithmetic(table, left, right).unwrap_or_default();
    }
    table
        .get(&(a, b))
        .and_then(|k| GType::from_kind_name(k))
        .map_or_else(ExprType::unknown, ExprType::of)
}

/// Arithmetic with a numeric literal: the literal takes the other operand's type when it coerces to it.
fn literal_arithmetic(table: &Binary, left: &ExprType, right: &ExprType) -> Option<ExprType> {
    let lookup = |a: &str, b: &str| {
        NUM.iter()
            .find(|k| **k == a)
            .and_then(|a| NUM.iter().find(|k| **k == b).map(|b| (*a, *b)))
            .and_then(|key| table.get(&key))
            .and_then(|k| GType::from_kind_name(k))
            .map(ExprType::of)
    };
    if left.lit.is_some() && right.lit.is_some() {
        return lookup(left.kind()?, right.kind()?);
    }
    let (lit, other) = if left.lit.is_some() {
        (left, right)
    } else {
        (right, left)
    };
    let kind = other.kind()?;
    match (lit.lit?, kind) {
        (LiteralKind::Int, "INT64" | "NUMERIC" | "BIGNUMERIC" | "FLOAT64") => lookup(kind, kind),
        (LiteralKind::Int, "INT32") => lookup("INT64", "INT64"),
        (LiteralKind::Float, "FLOAT64" | "INT64") => lookup(F64, F64),
        (LiteralKind::Int | LiteralKind::Float, "FLOAT32") => {
            // the literal is a FLOAT32 or a FLOAT64: FLOAT64 either way
            let out = lookup("FLOAT32", "FLOAT32")?;
            (Some(&out) == lookup("FLOAT32", F64).as_ref()
                && Some(&out) == lookup(F64, "FLOAT32").as_ref())
            .then_some(out)
        }
        _ => None,
    }
}

/// The binary arithmetic operators `+ - * /` on numbers, dates and intervals (`docs/operators.md`).
pub fn arithmetic(op: &str, left: &ExprType, right: &ExprType) -> ExprType {
    let (Some(a), Some(b)) = (left.kind(), right.kind()) else {
        return ExprType::unknown();
    };
    if left.is_null_literal() || right.is_null_literal() {
        return null_arithmetic(op, left, right);
    }
    let temporal = ["DATE", "DATETIME", "TIMESTAMP", "TIME", "INTERVAL"];
    if temporal.contains(&a) || temporal.contains(&b) {
        return temporal_arithmetic(op, left, right);
    }
    if left.lit == Some(LiteralKind::String) || right.lit == Some(LiteralKind::String) {
        return ExprType::unknown();
    }
    binary_numeric(op, left, right)
}

fn null_arithmetic(op: &str, left: &ExprType, right: &ExprType) -> ExprType {
    let other = if left.is_null_literal() { right } else { left };
    if other.is_null_literal() || other.ty.is_none() {
        return ExprType::unknown();
    }
    if other.lit.is_none()
        && matches!(
            other.ty,
            Some(GType::Int64 | GType::Numeric | GType::BigNumeric | GType::Float64)
        )
        && matches!(op, "+" | "-" | "*")
    {
        return other.plain();
    }
    ExprType::unknown()
}

fn temporal_arithmetic(op: &str, left: &ExprType, right: &ExprType) -> ExprType {
    let (a, b) = (left.kind().unwrap_or("?"), right.kind().unwrap_or("?"));
    if left.lit == Some(LiteralKind::String) || right.lit == Some(LiteralKind::String) {
        return ExprType::unknown();
    }
    let out = match (op, a, b) {
        ("+", "DATE", "INT64") | ("+", "INT64", "DATE") => GType::Date,
        ("+", "DATE", "INTERVAL") | ("+", "INTERVAL", "DATE") => GType::Datetime,
        ("+", "TIMESTAMP", "INTERVAL") | ("+", "INTERVAL", "TIMESTAMP") => GType::Timestamp,
        ("+", "DATETIME", "INTERVAL") | ("+", "INTERVAL", "DATETIME") => GType::Datetime,
        ("+", "INTERVAL", "INTERVAL") => GType::Interval,
        ("-", "DATE", "INT64") => GType::Date,
        ("-", "DATE", "DATE") | ("-", "TIMESTAMP", "TIMESTAMP") | ("-", "DATETIME", "DATETIME") => {
            GType::Interval
        }
        ("-", "DATE", "INTERVAL") | ("-", "DATETIME", "INTERVAL") => GType::Datetime,
        ("-", "TIMESTAMP", "INTERVAL") => GType::Timestamp,
        ("-", "INTERVAL", "INTERVAL") => GType::Interval,
        ("*", "INTERVAL", "INT64") | ("*", "INT64", "INTERVAL") => GType::Interval,
        ("*", "INTERVAL", "FLOAT64") | ("*", "FLOAT64", "INTERVAL") => GType::Interval,
        ("/", "INTERVAL", "INT64") => GType::Interval,
        _ => return ExprType::unknown(),
    };
    ExprType::of(out)
}

/// Unary minus: a numeric literal stays a literal (`-1` is a literal to GoogleSQL).
pub fn negate(t: &ExprType) -> ExprType {
    if t.ty.is_none() {
        return ExprType::unknown();
    }
    if matches!(t.lit, Some(LiteralKind::Int | LiteralKind::Float)) {
        return t.clone();
    }
    if t.lit.is_some() {
        return ExprType::unknown();
    }
    match t.ty {
        Some(
            GType::Int32
            | GType::Int64
            | GType::Numeric
            | GType::BigNumeric
            | GType::Float32
            | GType::Float64
            | GType::Interval,
        ) => t.plain(),
        _ => ExprType::unknown(),
    }
}

/// `~x`, `x << n`, `x >> n`: the type of `x` for integers and BYTES.
pub fn bitwise(t: &ExprType) -> ExprType {
    if t.is_null_literal() {
        return ExprType::unknown();
    }
    match t.ty {
        Some(GType::Int64 | GType::Bytes | GType::Int32 | GType::Uint32 | GType::Uint64) => {
            t.plain()
        }
        _ => ExprType::unknown(),
    }
}

/// `a & b`, `a | b`, `a ^ b`.
pub fn bitwise_pair(left: &ExprType, right: &ExprType) -> ExprType {
    let (Some(a), Some(b)) = (&left.ty, &right.ty) else {
        return ExprType::unknown();
    };
    if left.lit.is_none()
        && right.lit.is_none()
        && a == b
        && matches!(a, GType::Int64 | GType::Bytes)
    {
        return ExprType::of(a.clone());
    }
    if (left.lit == Some(LiteralKind::Int) || right.lit == Some(LiteralKind::Int))
        && *a == GType::Int64
        && *b == GType::Int64
    {
        return ExprType::of(GType::Int64);
    }
    ExprType::unknown()
}

/// STRING in, STRING out; BYTES in, BYTES out. An untyped NULL first argument takes the STRING
/// signature when the other arguments are all typed and none is BYTES.
pub fn string_or_bytes(t: &ExprType, rest: &[ExprType]) -> ExprType {
    if t.is_null_literal() {
        if rest
            .iter()
            .all(|r| r.ty.as_ref().is_some_and(|t| *t != GType::Bytes))
        {
            return ExprType::of(GType::String);
        }
        return ExprType::unknown();
    }
    match t.ty {
        Some(GType::String | GType::Bytes) => t.plain(),
        _ => ExprType::unknown(),
    }
}

/// CONCAT and `||`: STRING or BYTES by the arguments (other scalars are cast to STRING by CONCAT);
/// arrays for `||`.
pub fn concat(ts: &[ExprType]) -> ExprType {
    let kinds: BTreeSet<&str> = ts
        .iter()
        .filter(|t| !t.is_null_literal())
        .filter_map(ExprType::kind)
        .collect();
    let all_typed = ts.iter().all(|t| t.ty.is_some());
    if kinds.contains("BYTES") && kinds.len() > 1 {
        return ExprType::unknown();
    }
    if kinds.len() == 1 && kinds.contains("BYTES") && all_typed {
        return ExprType::of(GType::Bytes);
    }
    if kinds.contains("STRING") {
        return ExprType::of(GType::String);
    }
    const CASTS: [&str; 10] = [
        "BOOL",
        "INT64",
        "NUMERIC",
        "BIGNUMERIC",
        "FLOAT64",
        "TIMESTAMP",
        "DATE",
        "DATETIME",
        "TIME",
        "INTERVAL",
    ];
    if !kinds.is_empty() && kinds.iter().all(|k| CASTS.contains(k)) && all_typed {
        return ExprType::of(GType::String);
    }
    if !kinds.is_empty() && kinds.iter().all(|k| *k == "ARRAY") {
        return match supertype(ts) {
            Some(r) if r.lit.is_none() => r,
            _ => ExprType::unknown(),
        };
    }
    ExprType::unknown()
}

/// `EXTRACT(part FROM source)`; `zoned` when it has `AT TIME ZONE` (then the source must be a TIMESTAMP).
pub fn extract(part: &str, source: &ExprType, zoned: bool) -> ExprType {
    let Some(kind) = source.kind() else {
        return ExprType::unknown();
    };
    if source.lit.is_some() || (zoned && kind != "TIMESTAMP") {
        return ExprType::unknown();
    }
    let part = part.to_ascii_uppercase();
    let base = part.split('(').next().unwrap_or("").trim().to_string();
    match base.as_str() {
        "DATE" => {
            return if matches!(kind, "TIMESTAMP" | "DATETIME") {
                ExprType::of(GType::Date)
            } else {
                ExprType::unknown()
            }
        }
        "TIME" => {
            return if matches!(kind, "TIMESTAMP" | "DATETIME") {
                ExprType::of(GType::Time)
            } else {
                ExprType::unknown()
            }
        }
        "DATETIME" => {
            return if kind == "TIMESTAMP" {
                ExprType::of(GType::Datetime)
            } else {
                ExprType::unknown()
            }
        }
        _ => {}
    }
    if matches!(kind, "DATE" | "DATETIME" | "TIMESTAMP" | "TIME") {
        return ExprType::of(GType::Int64);
    }
    const INTERVAL_PARTS: [&str; 9] = [
        "YEAR",
        "MONTH",
        "DAY",
        "HOUR",
        "MINUTE",
        "SECOND",
        "MILLISECOND",
        "MICROSECOND",
        "NANOSECOND",
    ];
    if kind == "INTERVAL" && INTERVAL_PARTS.contains(&base.as_str()) {
        return ExprType::of(GType::Int64);
    }
    ExprType::unknown()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(g: GType) -> ExprType {
        ExprType::of(g)
    }

    #[test]
    fn tables_cover_hundreds_of_functions() {
        assert!(builtin_names().len() > 400, "{}", builtin_names().len());
    }

    #[test]
    fn numeric_tables() {
        assert_eq!(
            binary_numeric("+", &t(GType::Int64), &t(GType::Float64)).ty,
            Some(GType::Float64)
        );
        assert_eq!(
            binary_numeric("/", &t(GType::Int64), &t(GType::Int64)).ty,
            Some(GType::Float64)
        );
        assert_eq!(
            binary_numeric("MOD", &t(GType::Float64), &t(GType::Int64)).ty,
            None
        );
        assert_eq!(
            binary_numeric("+", &t(GType::Uint64), &t(GType::Int64)).ty,
            None
        );
        assert_eq!(
            unary_numeric("SUM", &t(GType::Int32)).ty,
            Some(GType::Int64)
        );
        assert_eq!(
            unary_numeric("AVG", &t(GType::Int64)).ty,
            Some(GType::Float64)
        );
        assert_eq!(
            unary_numeric("AVG", &t(GType::Numeric)).ty,
            Some(GType::Numeric)
        );
        assert_eq!(unary_numeric("SUM", &t(GType::String)).ty, None);
    }
}
