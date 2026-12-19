use kumosql_bq::dryrun::Field;
use kumosql_sql::parse_data_type;
use kumosql_types::gtype::{coercible, equivalent, incompatible, supertype};
use kumosql_types::{
    can_coerce, common_supertype, literal_can_coerce, ExprType, GType, LiteralKind, StructField,
};

use super::common;
use common::ty;

#[test]
fn parses_googlesql_and_schema_spellings() {
    assert_eq!(GType::parse("INT64"), Some(GType::Int64));
    assert_eq!(GType::parse("integer"), Some(GType::Int64));
    assert_eq!(GType::parse("BIGINT"), Some(GType::Int64));
    assert_eq!(GType::parse("FLOAT"), Some(GType::Float64));
    assert_eq!(GType::parse("DOUBLE"), Some(GType::Float64));
    assert_eq!(GType::parse("DECIMAL"), Some(GType::Numeric));
    assert_eq!(GType::parse("BIGDECIMAL"), Some(GType::BigNumeric));
    assert_eq!(GType::parse("BOOLEAN"), Some(GType::Bool));
    assert_eq!(GType::parse("STRING(10)"), Some(GType::String));
    assert_eq!(GType::parse("NUMERIC(10, 2)"), Some(GType::Numeric));
    assert_eq!(GType::parse("FLOAT32"), Some(GType::Float32));
    assert_eq!(GType::parse("UINT64"), Some(GType::Uint64));
    assert_eq!(GType::parse("UUID"), Some(GType::Uuid));
    assert_eq!(
        GType::parse("RANGE<TIMESTAMP>"),
        Some(GType::range(GType::Timestamp))
    );
    assert_eq!(
        GType::parse("ARRAY<STRUCT<a INT64, b ARRAY<STRING>>>"),
        Some(GType::array(GType::Struct(vec![
            StructField::new("a", GType::Int64),
            StructField::new("b", GType::array(GType::String)),
        ])))
    );
    assert_eq!(
        GType::parse("STRUCT<INT64, `my field` STRING>"),
        Some(GType::Struct(vec![
            StructField::anonymous(GType::Int64),
            StructField::new("my field", GType::String),
        ]))
    );
    for bad in [
        "",
        "FOO",
        "STRUCT",
        "RECORD",
        "ARRAY<INT64",
        "ARRAY<>",
        "INT64 INT64",
        "ARRAY<FOO>",
        "INT64;",
    ] {
        assert_eq!(GType::parse(bad), None, "{bad}");
    }
}

#[test]
fn prints_canonical_sql() {
    for text in [
        "INT64",
        "BIGNUMERIC",
        "ARRAY<STRUCT<a INT64, b ARRAY<STRING>>>",
        "STRUCT<INT64, STRING>",
        "STRUCT<`a b` INT64>",
        "RANGE<DATE>",
        "ARRAY<STRUCT<x GEOGRAPHY>>",
    ] {
        assert_eq!(ty(text).to_sql_string(), text);
        assert_eq!(ty(text).to_string(), text);
    }
    assert_eq!(GType::array_of(None).to_sql_string(), "ARRAY<?>");
    assert_eq!(
        GType::Struct(vec![StructField::maybe(Some("a".into()), None)]).to_sql_string(),
        "STRUCT<a ?>"
    );
    assert_eq!(GType::Null.to_sql_string(), "NULL");
    assert_eq!(GType::Unknown.to_sql_string(), "?");
}

#[test]
fn completeness_and_fields() {
    assert!(ty("ARRAY<STRUCT<a INT64>>").is_complete());
    assert!(!GType::array_of(None).is_complete());
    assert!(!GType::Struct(vec![StructField::maybe(Some("a".into()), None)]).is_complete());
    assert!(!GType::Unknown.is_complete());
    let s = ty("STRUCT<a INT64, B STRING>");
    assert_eq!(s.field("A"), Some(&GType::Int64));
    assert_eq!(s.field("b"), Some(&GType::String));
    assert_eq!(s.field("c"), None);
    assert_eq!(
        ty("STRUCT<a INT64, a STRING>").field("a"),
        None,
        "ambiguous"
    );
    assert_eq!(GType::Int64.field("a"), None);
    assert_eq!(ty("ARRAY<DATE>").element(), Some(&GType::Date));
    assert!(GType::Int32.is_numeric() && GType::Int32.is_exact_numeric());
    assert!(GType::Float64.is_numeric() && !GType::Float64.is_exact_numeric());
    assert!(GType::Json.is_scalar() && !GType::Uuid.is_scalar());
}

#[test]
fn from_parser_data_types() {
    let cases = [
        ("INT64", "INT64"),
        ("STRING(20)", "STRING"),
        ("NUMERIC(10, 2)", "NUMERIC"),
        (
            "ARRAY<STRUCT<a INT64, b STRING>>",
            "ARRAY<STRUCT<a INT64, b STRING>>",
        ),
        ("RANGE<DATE>", "RANGE<DATE>"),
        ("STRUCT<x ARRAY<TIMESTAMP>>", "STRUCT<x ARRAY<TIMESTAMP>>"),
    ];
    for (text, expected) in cases {
        let dt = parse_data_type(text).unwrap();
        assert_eq!(
            GType::from_data_type(&dt).unwrap().to_sql_string(),
            expected,
            "{text}"
        );
    }
}

#[test]
fn from_dry_run_fields() {
    let record = Field {
        name: "props".into(),
        field_type: "RECORD".into(),
        mode: "REPEATED".into(),
        fields: vec![Field::new("k", "STRING"), Field::new("v", "FLOAT")],
    };
    assert_eq!(
        GType::from_field(&record),
        Some(ty("ARRAY<STRUCT<k STRING, v FLOAT64>>"))
    );
    assert_eq!(
        GType::from_field(&Field::new("n", "INTEGER")),
        Some(GType::Int64)
    );
    let mut repeated = Field::new("tags", "STRING");
    repeated.mode = "REPEATED".into();
    assert_eq!(GType::from_field(&repeated), Some(ty("ARRAY<STRING>")));
    assert_eq!(GType::from_field(&Field::new("r", "RECORD")), None);
    assert_eq!(GType::from_field(&Field::new("x", "MYSTERY")), None);
}

#[test]
fn implicit_coercion_matrix() {
    use GType::*;
    let yes = [
        (Int64, Numeric),
        (Int64, BigNumeric),
        (Int64, Float64),
        (Int32, Int64),
        (Uint32, Uint64),
        (Numeric, BigNumeric),
        (Numeric, Float64),
        (BigNumeric, Float64),
        (Float32, Float64),
        (Date, Datetime),
        (String, String),
        (Null, String),
        (Null, Timestamp),
    ];
    let no = [
        (Float64, Int64),
        (Numeric, Int64),
        (BigNumeric, Numeric),
        (Int64, String),
        (String, Int64),
        (Datetime, Timestamp),
        (Timestamp, Datetime),
        (Date, Timestamp),
        (Datetime, Date),
        (Bool, Int64),
        (Bytes, String),
        (Int64, Int32),
        (Uint64, Int64),
        (Int64, Unknown),
    ];
    for (from, to) in yes {
        assert!(can_coerce(&from, &to), "{from} -> {to}");
    }
    for (from, to) in no {
        assert!(!can_coerce(&from, &to), "{from} -/-> {to}");
    }
    assert!(can_coerce(&ty("ARRAY<INT64>"), &ty("ARRAY<INT64>")));
    assert!(!can_coerce(&ty("ARRAY<INT64>"), &ty("ARRAY<FLOAT64>")));
}

#[test]
fn literal_coercion() {
    use GType::*;
    for target in [Int64, Int32, Uint32, Uint64, Numeric, BigNumeric, Float64] {
        assert!(
            literal_can_coerce(LiteralKind::Int, &target),
            "1 -> {target}"
        );
    }
    assert!(!literal_can_coerce(LiteralKind::Int, &String));
    for target in [Float64, Numeric, BigNumeric, Float32] {
        assert!(
            literal_can_coerce(LiteralKind::Float, &target),
            "1.5 -> {target}"
        );
    }
    assert!(!literal_can_coerce(LiteralKind::Float, &Int64));
    for target in [String, Date, Datetime, Time, Timestamp] {
        assert!(
            literal_can_coerce(LiteralKind::String, &target),
            "'x' -> {target}"
        );
    }
    assert!(!literal_can_coerce(LiteralKind::String, &Int64));
    assert!(!literal_can_coerce(LiteralKind::String, &Bytes));
    assert!(!literal_can_coerce(LiteralKind::Bytes, &String));
    assert!(literal_can_coerce(LiteralKind::Null, &ty("ARRAY<STRING>")));
    assert!(literal_can_coerce(
        LiteralKind::EmptyArray,
        &ty("ARRAY<STRING>")
    ));
    assert!(!literal_can_coerce(LiteralKind::EmptyArray, &String));
}

#[test]
fn common_supertypes_follow_conversion_rules() {
    use GType::*;
    let cases: Vec<(Vec<GType>, Option<GType>)> = vec![
        (vec![Int64, Float64], Some(Float64)),
        (vec![Int64, Numeric], Some(Numeric)),
        (vec![Int64, BigNumeric], Some(BigNumeric)),
        (vec![Numeric, BigNumeric], Some(BigNumeric)),
        (vec![Numeric, Float64], Some(Float64)),
        (vec![Int32, Int64], Some(Int64)),
        (vec![Uint32, Int64], Some(Int64)),
        (vec![Int32, Uint32], Some(Int64)),
        (vec![Float32, Float64], Some(Float64)),
        (vec![Date, Datetime], Some(Datetime)),
        (vec![Datetime, Date, Date], Some(Datetime)),
        (vec![String, String], Some(String)),
        (vec![Null, String], Some(String)),
        (vec![Null, Null], Some(Null)),
        (vec![String, Int64], None),
        (vec![Datetime, Timestamp], None),
        (vec![Date, Timestamp], None),
        (vec![Int64, Uint64], None),
        (vec![Bool, Int64], None),
        (vec![Bytes, String], None),
        (vec![Int64, Unknown], None),
        (vec![], None),
    ];
    for (inputs, expected) in cases {
        assert_eq!(common_supertype(&inputs), expected, "{inputs:?}");
    }
}

#[test]
fn structural_supertypes() {
    // STRUCTs combine field by field with the first one's names
    assert_eq!(
        common_supertype(&[
            ty("STRUCT<a INT64, b STRING>"),
            ty("STRUCT<x FLOAT64, y STRING>")
        ]),
        Some(ty("STRUCT<a FLOAT64, b STRING>"))
    );
    assert_eq!(
        common_supertype(&[ty("STRUCT<a INT64>"), ty("STRUCT<a STRING>")]),
        None
    );
    assert_eq!(
        common_supertype(&[ty("STRUCT<a INT64>"), ty("STRUCT<a INT64, b INT64>")]),
        None
    );
    assert_eq!(
        common_supertype(&[ty("STRUCT<a INT64>"), GType::Int64]),
        None
    );
    // ARRAYs are one type when only struct field names differ; element types do not widen
    assert_eq!(
        common_supertype(&[ty("ARRAY<STRUCT<a INT64>>"), ty("ARRAY<STRUCT<b INT64>>")]),
        Some(ty("ARRAY<STRUCT<a INT64>>"))
    );
    assert_eq!(
        common_supertype(&[ty("ARRAY<INT64>"), ty("ARRAY<FLOAT64>")]),
        None
    );
    assert_eq!(
        common_supertype(&[ty("ARRAY<STRING>"), ty("ARRAY<STRING>")]),
        Some(ty("ARRAY<STRING>"))
    );
    assert!(equivalent(&ty("STRUCT<a INT64>"), &ty("STRUCT<b INT64>")));
    assert!(!equivalent(&ty("STRUCT<a INT64>"), &ty("STRUCT<a STRING>")));
}

#[test]
fn supertypes_with_literals() {
    let lit = |t: GType, k: LiteralKind| ExprType::literal(t, k);
    let col = |t: GType| ExprType::of(t);
    let empty = || lit(GType::array(GType::Int64), LiteralKind::EmptyArray);
    let cases = vec![
        (
            vec![col(GType::Int64), lit(GType::Float64, LiteralKind::Float)],
            Some(GType::Float64),
        ),
        (
            vec![col(GType::Numeric), lit(GType::Int64, LiteralKind::Int)],
            Some(GType::Numeric),
        ),
        (
            vec![col(GType::Numeric), lit(GType::Float64, LiteralKind::Float)],
            Some(GType::Numeric),
        ),
        (
            vec![col(GType::Date), lit(GType::String, LiteralKind::String)],
            Some(GType::Date),
        ),
        (
            vec![
                col(GType::Timestamp),
                lit(GType::String, LiteralKind::String),
            ],
            Some(GType::Timestamp),
        ),
        (
            vec![col(GType::Int64), lit(GType::String, LiteralKind::String)],
            None,
        ),
        (
            vec![
                lit(GType::Int64, LiteralKind::Int),
                lit(GType::Float64, LiteralKind::Float),
            ],
            Some(GType::Float64),
        ),
        (
            vec![ExprType::null_literal(), col(GType::Date)],
            Some(GType::Date),
        ),
        (
            vec![empty(), col(ty("ARRAY<STRING>"))],
            Some(ty("ARRAY<STRING>")),
        ),
        (vec![empty(), col(GType::String)], None),
    ];
    for (inputs, expected) in cases {
        assert_eq!(
            supertype(&inputs).and_then(|t| t.ty),
            expected,
            "{inputs:?}"
        );
    }
    let all_null = supertype(&[ExprType::null_literal(), ExprType::null_literal()]).unwrap();
    assert!(all_null.is_null_literal());
    assert!(coercible(
        &lit(GType::Int64, LiteralKind::Int),
        &GType::Numeric
    ));
    assert!(!coercible(&col(GType::Int64), &GType::Int32));
}

#[test]
fn incompatibility_is_reported_only_when_certain() {
    let col = |t: GType| ExprType::of(t);
    assert!(incompatible(&[col(GType::Int64), col(GType::String)]));
    assert!(incompatible(&[col(GType::Timestamp), col(GType::Datetime)]));
    assert!(!incompatible(&[col(GType::Date), col(GType::Datetime)]));
    assert!(!incompatible(&[col(GType::Int64), col(GType::Float64)]));
    assert!(!incompatible(&[
        col(GType::Int64),
        ExprType::literal(GType::String, LiteralKind::String)
    ]));
    assert!(!incompatible(&[col(GType::Int64), ExprType::unknown()]));
    assert!(!incompatible(&[
        col(ty("ARRAY<INT64>")),
        col(GType::String)
    ]));
}
