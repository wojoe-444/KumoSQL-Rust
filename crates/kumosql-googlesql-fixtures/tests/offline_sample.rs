//! Offline checks on the checked-in sample: real upstream files, verified by hash.

use std::collections::BTreeMap;

use kumosql_googlesql_fixtures::case::{ExpectedState, FixtureFile};
use kumosql_googlesql_fixtures::classify::{classify_file, Flag, Reason};
use kumosql_googlesql_fixtures::manifest::{HistoricalSplits, Manifest};
use kumosql_googlesql_fixtures::pin;
use kumosql_googlesql_fixtures::sample::{load_sample, SAMPLE_FILES};
use kumosql_googlesql_fixtures::value::{Decimal, Expected, Order, Value};
use kumosql_googlesql_fixtures::{Inventory, Scheme, Split};

fn sample() -> Vec<FixtureFile> {
    load_sample().expect("the sample verifies against the manifest")
}

fn case<'a>(files: &'a [FixtureFile], id: &str) -> &'a kumosql_googlesql_fixtures::Case {
    files
        .iter()
        .flat_map(|f| &f.cases)
        .find(|c| c.id.0 == id)
        .unwrap_or_else(|| panic!("no case {id}"))
}

fn reason(files: &[FixtureFile], id: &str) -> (Reason, Vec<Flag>) {
    for file in files {
        if let Some(i) = file.cases.iter().position(|c| c.id.0 == id) {
            let class = classify_file(file).swap_remove(i);
            return (class.reason, class.flags);
        }
    }
    panic!("no case {id}")
}

#[test]
fn manifest_and_split_record_agree() {
    let manifest = Manifest::historical();
    let record = HistoricalSplits::historical();
    assert_eq!(manifest.len(), pin::FILE_COUNT);
    assert_eq!(record.files.len(), pin::FILE_COUNT);
    for file in &record.files {
        assert_eq!(
            manifest.sha256(&file.name),
            Some(file.sha256.as_str()),
            "{}",
            file.name
        );
        // The archived per-file splits (read from the archived fixtures) follow the documented rules.
        for scheme in Scheme::ALL {
            assert_eq!(
                file.split(scheme),
                scheme.assign(file.stem()),
                "{} {:?}",
                file.name,
                scheme
            );
        }
    }
    let counts = |scheme| {
        let c = record.file_counts(scheme);
        (c[&Split::Dev], c[&Split::HeldOut])
    };
    // Documented: types 222/63 files, conformance 200/85 (all files), expected results one in five.
    assert_eq!(counts(Scheme::Types), (222, 63));
    assert_eq!(counts(Scheme::Conformance), (200, 85));
    assert_eq!(counts(Scheme::ExpectedResults), (223, 62));
    let types_cases: u32 = record.files.iter().map(|f| f.types_cases).sum();
    let conformance_cases: u32 = record.files.iter().map(|f| f.conformance_cases).sum();
    let conformance_prepare: u32 = record.files.iter().map(|f| f.conformance_prepare).sum();
    // The historical denominators: 7,878 + 2,602 type cases, 12,062 cases and 673 fixtures.
    assert_eq!(types_cases, 7_878 + 2_602);
    assert_eq!(conformance_cases, 12_062);
    assert_eq!(conformance_prepare, 673);
}

#[test]
fn sample_files_are_whole_unmodified_development_files() {
    let files = sample();
    let record = HistoricalSplits::historical();
    assert_eq!(
        files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
        SAMPLE_FILES
    );
    for file in &files {
        let historical = record.get(&file.name).expect("in the record");
        assert_eq!(file.sha256, historical.sha256);
        // Same per-file case and fixture counts as the archived conformance fixture.
        assert_eq!(
            file.cases.len(),
            historical.conformance_cases as usize,
            "{}",
            file.name
        );
        assert_eq!(
            file.prepare.len(),
            historical.conformance_prepare as usize,
            "{}",
            file.name
        );
        for scheme in Scheme::ALL {
            assert_eq!(
                scheme.assign(&file.stem),
                Split::Dev,
                "{} must not expose a held-out file",
                file.name
            );
        }
    }
}

#[test]
fn sample_inventory_counts_are_stable() {
    let files = sample();
    let inventory = Inventory::build(&files, None, true);
    let t = &inventory.totals;
    assert_eq!(
        (
            t.files,
            t.blocks,
            t.cases,
            t.prepare_blocks,
            t.option_blocks,
            t.empty_blocks
        ),
        (10, 140, 132, 7, 1, 0)
    );
    assert_eq!((t.tables, t.unreadable_tables), (7, 0));
    let expected: BTreeMap<&str, usize> = [
        ("eligible_error", 10),
        ("eligible_rows", 67),
        ("non_bigquery_feature", 44),
        ("non_bigquery_type", 4),
        ("nondeterministic", 1),
        ("proto_or_enum", 4),
        ("unsupported_encoding", 2),
    ]
    .into_iter()
    .collect();
    assert_eq!(inventory.by_reason, expected);
    // Every case is accounted for exactly once, in every scheme's splits.
    assert_eq!(inventory.by_reason.values().sum::<usize>(), t.cases);
    for summary in inventory.schemes.values() {
        assert_eq!(
            summary.splits.values().map(|s| s.cases).sum::<usize>(),
            t.cases
        );
        assert_eq!(
            summary
                .splits
                .values()
                .map(|s| s.by_reason.values().sum::<usize>())
                .sum::<usize>(),
            t.cases
        );
    }
    let rows = inventory.cases.as_ref().unwrap();
    assert_eq!(rows.len(), t.cases);
    let mut ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), t.cases, "case IDs are unique");
    // Serialised reason names match the report's names.
    for reason in Reason::ALL {
        assert_eq!(serde_json::to_value(reason).unwrap(), reason.as_str());
    }
}

#[test]
fn prepared_tables_are_built_from_printed_rows() {
    let files = sample();
    let file = files.iter().find(|f| f.name == "is_unknown.test").unwrap();
    let tables = file.tables();
    assert_eq!(
        tables.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        ["KeyValue", "TestTable"]
    );
    let key_value = tables[0].contents.as_ref().unwrap();
    assert_eq!(
        key_value
            .columns
            .iter()
            .map(|c| c.name.clone().unwrap())
            .collect::<Vec<_>>(),
        ["Key", "Value"]
    );
    assert_eq!(
        key_value.columns[1].header_type.to_bigquery().as_deref(),
        Some("BOOL")
    );
    assert_eq!(
        key_value.rows,
        vec![
            vec![Value::Int(1), Value::Bool(true)],
            vec![Value::Int(2), Value::Null]
        ]
    );
    let test_table = tables[1].contents.as_ref().unwrap();
    assert_eq!(test_table.rows.len(), 4);
    assert_eq!(
        test_table.rows[3],
        vec![Value::Int(4), Value::Null, Value::Null]
    );
    assert!(case(&files, "is_unknown/is_unknown_1")
        .prepared_references
        .is_empty());
    assert_eq!(
        case(&files, "is_unknown/is_unknown_8").prepared_references,
        ["keyvalue"]
    );
}

#[test]
fn duplicates_and_unknown_order_are_kept() {
    let files = sample();
    let rows = case(&files, "numeric/window_sum_numeric")
        .expected_rows()
        .unwrap();
    assert_eq!(rows.order, Order::Unknown);
    let six = Value::Numeric(Decimal::parse("6").unwrap());
    assert_eq!(
        rows.rows,
        vec![vec![six.clone()], vec![six.clone()], vec![six]]
    );
    assert_eq!(
        rows.columns[0].resolved_type.to_bigquery().as_deref(),
        Some("NUMERIC")
    );
}

#[test]
fn special_floats_nulls_and_ties() {
    let files = sample();
    let c = case(&files, "analytic_rank/rank_double");
    let rows = c.expected_rows().unwrap();
    assert_eq!(rows.order, Order::Unknown);
    assert_eq!(rows.rows.len(), 10);
    let firsts: Vec<&Value> = rows.rows.iter().map(|r| &r[0]).collect();
    assert_eq!(firsts.iter().filter(|v| v.is_null()).count(), 2);
    assert_eq!(
        firsts
            .iter()
            .filter(|v| matches!(v, Value::Double(x) if x.is_nan()))
            .count(),
        2
    );
    assert_eq!(
        firsts
            .iter()
            .filter(|v| matches!(v, Value::Double(x) if *x == f64::INFINITY))
            .count(),
        2
    );
    assert_eq!(
        firsts
            .iter()
            .filter(|v| matches!(v, Value::Double(x) if *x == f64::NEG_INFINITY))
            .count(),
        2
    );
    assert_eq!(
        rows.columns[0].resolved_type.to_bigquery().as_deref(),
        Some("FLOAT64")
    );
    // The query spells the type DOUBLE, which BigQuery does not accept: explicit, not dropped.
    let (reason, flags) = reason(&files, "analytic_rank/rank_double");
    assert_eq!(reason, Reason::NonBigQueryType);
    assert!(flags.contains(&Flag::NonBigQueryTypeInSql {
        words: vec!["DOUBLE".into()]
    }));
    // A `[default required_features=...]` in the file reaches later cases.
    assert!(c.required_features().contains("ANALYTIC_FUNCTIONS"));
}

#[test]
fn nested_arrays_resolve_their_placeholder_types() {
    let files = sample();
    let c = case(
        &files,
        "array_of_arrays/array_ctor_array_of_arrays_empty_outer",
    );
    let rows = c.expected_rows().unwrap();
    assert_eq!(rows.columns[0].header_type.to_string(), "ARRAY<>");
    assert_eq!(
        rows.columns[0].resolved_type.to_string(),
        "ARRAY<ARRAY<INT64>>"
    );
    let Value::Array(outer) = &rows.rows[0][0] else {
        panic!("an array")
    };
    assert!(outer.elements.is_empty());
    let (reason, flags) = reason(
        &files,
        "array_of_arrays/array_ctor_array_of_arrays_empty_outer",
    );
    assert_eq!(reason, Reason::NonBigQueryFeature);
    assert!(flags
        .iter()
        .any(|f| matches!(f, Flag::NonBigQueryFeature { .. })));
}

#[test]
fn empty_results_errors_and_nondeterminism() {
    let files = sample();
    let empty = files
        .iter()
        .flat_map(|f| &f.cases)
        .filter(|c| c.expected_rows().is_some_and(|r| r.rows.is_empty()))
        .count();
    assert!(empty >= 3, "the sample has empty results ({empty})");
    let c = case(&files, "misc/default_error_int64");
    let Some(Expected::Error { code, .. }) = c.expected.parsed() else {
        panic!("an error")
    };
    assert_eq!(code.as_deref(), Some("out_of_range"));
    assert_eq!(
        reason(&files, "misc/default_error_int64").0,
        Reason::EligibleError
    );
    let c = case(&files, "nulliferror/nulliferror_as_group_by_expression");
    assert!(c.nondeterministic());
    assert_eq!(
        reason(&files, "nulliferror/nulliferror_as_group_by_expression").0,
        Reason::Nondeterministic
    );
}

#[test]
fn options_time_zone_parameters_and_spelling() {
    let files = sample();
    let tz = files
        .iter()
        .find(|f| f.name == "default_timezone_ist.test")
        .unwrap();
    assert_eq!(tz.option_blocks, vec![0]);
    assert_eq!(
        case(&files, "default_timezone_ist/cast_timestamp_to_date").time_zone(),
        Some("Asia/Kolkata")
    );
    let p = case(&files, "concat_function/concat_parameters");
    assert!(p.parameters().unwrap().contains("as pdate"));
    // `[required_Features=...]`: the driver lower-cases keywords, so the case requires those features.
    let c = case(&files, "concat_function/concat_interval");
    assert!(c.required_features().contains("CONCAT_MIXED_TYPES"));
    let (reason, flags) = reason(&files, "concat_function/concat_interval");
    assert_eq!(reason, Reason::NonBigQueryFeature);
    assert!(flags.contains(&Flag::OptionSpelling {
        written: vec!["required_Features".into()]
    }));
    let concat = files
        .iter()
        .find(|f| f.name == "concat_function.test")
        .unwrap();
    assert_eq!(concat.unusual_option_spellings.len(), 1);
}

#[test]
fn protos_raw_values_and_extra_outputs_are_explicit() {
    let files = sample();
    let (reason_proto, flags) = reason(&files, "proto_extensions/select_optional_extension");
    assert_eq!(reason_proto, Reason::ProtoOrEnum);
    assert!(flags
        .iter()
        .any(|f| matches!(f, Flag::RawValues { types } if types == &["PROTO"])));
    assert_eq!(
        reason(&files, "unnest_queries/unnest_geography").0,
        Reason::UnsupportedEncoding
    );
    assert_eq!(
        reason(&files, "misc/json_cast_to_json").0,
        Reason::UnsupportedEncoding
    );
    let c = case(&files, "unnest_queries/lateral_aliases_generate_label");
    assert_eq!(c.extra_outputs.len(), 1);
    assert!(matches!(c.expected, ExpectedState::Parsed { .. }));
}
