//! Refusals and explicit classification of bad inputs: changed, missing or extra files, a wrong
//! revision, malformed records. Nothing is dropped silently.

use std::fs;
use std::path::Path;

use kumosql_googlesql_fixtures::case::{parse_file, ExpectedState};
use kumosql_googlesql_fixtures::checkout::{
    read_subset, read_verified, Checkout, CheckoutError, Mismatch,
};
use kumosql_googlesql_fixtures::classify::{classify_file, Flag, Reason};
use kumosql_googlesql_fixtures::manifest::Manifest;
use kumosql_googlesql_fixtures::pin::{PIN_COMMIT, TESTDATA_DIR};
use kumosql_googlesql_fixtures::sample::{sample_dir, SAMPLE_FILES};
use kumosql_googlesql_fixtures::Inventory;

/// A manifest of just the sample files, for complete-checkout checks.
fn sample_manifest() -> Manifest {
    let full = Manifest::historical();
    let text: String = SAMPLE_FILES
        .iter()
        .map(|n| format!("{}  {n}\n", full.sha256(n).unwrap()))
        .collect();
    Manifest::parse(&text).unwrap()
}

fn copy_sample(to: &Path) {
    fs::create_dir_all(to).unwrap();
    for name in SAMPLE_FILES {
        fs::copy(sample_dir().join(name), to.join(name)).unwrap();
    }
}

#[test]
fn a_changed_byte_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    copy_sample(dir.path());
    let target = dir.path().join("numeric.test");
    let mut bytes = fs::read(&target).unwrap();
    bytes[10] ^= 1;
    fs::write(&target, bytes).unwrap();
    match read_verified(dir.path(), &sample_manifest()) {
        Err(CheckoutError::Mismatch(list)) => {
            assert_eq!(list.len(), 1);
            assert!(matches!(&list[0], Mismatch::Hash { file, .. } if file == "numeric.test"));
        }
        other => panic!("expected a hash mismatch, got {other:?}"),
    }
}

#[test]
fn line_ending_conversion_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    copy_sample(dir.path());
    let target = dir.path().join("is_unknown.test");
    let text = fs::read_to_string(&target).unwrap().replace('\n', "\r\n");
    fs::write(&target, text).unwrap();
    assert!(matches!(
        read_verified(dir.path(), &sample_manifest()),
        Err(CheckoutError::Mismatch(_))
    ));
}

#[test]
fn missing_and_extra_files_are_all_listed() {
    let dir = tempfile::tempdir().unwrap();
    copy_sample(dir.path());
    fs::remove_file(dir.path().join("misc.test")).unwrap();
    fs::write(
        dir.path().join("extra.test"),
        "SELECT 1\n--\nARRAY<STRUCT<INT64>>[{1}]\n",
    )
    .unwrap();
    let Err(CheckoutError::Mismatch(list)) = read_verified(dir.path(), &sample_manifest()) else {
        panic!("expected mismatches");
    };
    assert!(list.contains(&Mismatch::Missing {
        file: "misc.test".into()
    }));
    assert!(list.contains(&Mismatch::Unexpected {
        file: "extra.test".into()
    }));
    // A subset read (the offline sample) tolerates absent files but never unknown ones.
    assert!(matches!(
        read_subset(dir.path(), &sample_manifest()),
        Err(CheckoutError::Mismatch(_))
    ));
    fs::remove_file(dir.path().join("extra.test")).unwrap();
    assert_eq!(
        read_subset(dir.path(), &sample_manifest()).unwrap().len(),
        SAMPLE_FILES.len() - 1
    );
}

#[test]
fn the_full_manifest_refuses_a_partial_checkout() {
    let dir = tempfile::tempdir().unwrap();
    copy_sample(dir.path());
    let Err(CheckoutError::Mismatch(list)) = read_verified(dir.path(), &Manifest::historical())
    else {
        panic!("expected mismatches");
    };
    assert_eq!(list.len(), 285 - SAMPLE_FILES.len());
    assert!(list.iter().all(|m| matches!(m, Mismatch::Missing { .. })));
}

#[test]
fn a_wrong_revision_is_refused_and_an_unversioned_tree_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    copy_sample(&dir.path().join(TESTDATA_DIR));
    fs::create_dir_all(dir.path().join(".git")).unwrap();
    fs::write(
        dir.path().join(".git/HEAD"),
        "0123456789012345678901234567890123456789\n",
    )
    .unwrap();
    let checkout = Checkout::open(dir.path()).unwrap();
    assert!(matches!(
        checkout.verify(&sample_manifest()),
        Err(CheckoutError::WrongRevision { .. })
    ));
    fs::write(dir.path().join(".git/HEAD"), format!("{PIN_COMMIT}\n")).unwrap();
    let corpus = checkout.verify(&sample_manifest()).unwrap();
    assert_eq!(
        corpus.revision,
        kumosql_googlesql_fixtures::Revision::Pinned
    );
    assert_eq!(corpus.files.len(), SAMPLE_FILES.len());
    fs::remove_dir_all(dir.path().join(".git")).unwrap();
    let corpus = Checkout::open(dir.path())
        .unwrap()
        .verify(&sample_manifest())
        .unwrap();
    assert!(matches!(
        corpus.revision,
        kumosql_googlesql_fixtures::Revision::Unknown { .. }
    ));
    // The testdata directory itself is accepted too.
    let direct = Checkout::open(dir.path().join(TESTDATA_DIR)).unwrap();
    assert!(direct.root.is_none());
    let empty = tempfile::tempdir().unwrap();
    assert!(matches!(
        Checkout::open(empty.path()),
        Err(CheckoutError::NotFound(_))
    ));
}

#[test]
fn bad_manifests_are_refused() {
    let digest = "a".repeat(64);
    for text in [
        String::new(),
        format!("{digest} x.test"),
        format!("{}  x.test", "A".repeat(64)),
        format!("{}  x.test", "a".repeat(63)),
        format!("{digest}  ../x.test"),
        format!("{digest}  x.txt"),
        format!("{digest}  x.test\n{digest}  x.test"),
    ] {
        assert!(Manifest::parse(&text).is_err(), "{text:?}");
    }
}

#[test]
fn structural_errors_reject_the_file() {
    assert!(parse_file(
        "bad.test",
        "[name=x\nSELECT 1\n--\nARRAY<STRUCT<INT64>>[{1}]\n"
    )
    .is_err());
    let err = parse_file(
        "bad.test",
        "[name=x]\nSELECT 1\n--\nARRAY<STRUCT<INT64>>[\n# comment\n{1}]\n",
    )
    .unwrap_err();
    assert_eq!(err.line, 6, "the text line after the comment");
}

/// The upstream defect in `struct_queries.test` (an input part with only options, then the SQL and
/// the result as two outputs), and other malformed records, stay visible with a reason.
#[test]
fn malformed_records_are_counted_with_a_reason() {
    let text = "\
[name=empty_input]
--
SELECT 1
--
ARRAY<STRUCT<INT64>>[{1}]
==
[name=no_output]
SELECT 2
==
[name=bad_value]
SELECT 3
--
ARRAY<STRUCT<INT64>>[{three}]
==
[name=wrong_width]
SELECT 4, 5
--
ARRAY<STRUCT<INT64, INT64>>[{4}]
==
[name=ok]
SELECT 6
--
ARRAY<STRUCT<INT64>>[{6}]
";
    let file = parse_file("malformed.test", text).unwrap();
    assert_eq!(file.cases.len(), 5);
    let classes = classify_file(&file);
    let reasons: Vec<Reason> = classes.iter().map(|c| c.reason).collect();
    assert_eq!(
        reasons,
        [
            Reason::Malformed,
            Reason::Malformed,
            Reason::UnreadableExpected,
            Reason::UnreadableExpected,
            Reason::EligibleRows
        ]
    );
    assert!(classes[0].flags.contains(&Flag::EmptyQuery));
    assert!(classes[0].flags.contains(&Flag::ExtraOutputs { count: 1 }));
    assert!(classes[1].flags.contains(&Flag::MissingExpected));
    assert!(matches!(
        file.cases[2].expected,
        ExpectedState::Unreadable { .. }
    ));
    let inventory = Inventory::build(&[file], None, false);
    assert_eq!(inventory.by_reason.values().sum::<usize>(), 5);
    assert_eq!(inventory.by_reason["malformed"], 2);
}

#[test]
fn encodings_and_result_shapes_are_classified() {
    let text = "\
[name=nanos]
SELECT TIMESTAMP '2000-01-01 00:00:00.000000001+00'
--
ARRAY<STRUCT<TIMESTAMP>>[{2000-01-01 00:00:00.000000001+00}]
==
[name=picos]
SELECT 1
--
ARRAY<STRUCT<TIMESTAMP>>[{2123-01-02 04:05:06.123456789123+00}]
==
[name=dml]
DELETE T WHERE true
--
STRUCT<num_rows_modified INT64, all_rows ARRAY<>>{0, ARRAY<STRUCT<k INT64>>[]}
==
[name=pipe_query]
FROM T |> SELECT 1
--
ARRAY<STRUCT<INT64>>[]
==
[name=forbidden]
[forbidden_features=PIVOT]
SELECT 1
--
ARRAY<STRUCT<INT64>>[{1}]
==
[name=sql_type]
SELECT CAST(1 AS INT32)
--
ARRAY<STRUCT<INT64>>[{1}]
==
[name=proto_option]
[load_proto_files=x.proto]
SELECT 1
--
ARRAY<STRUCT<INT64>>[{1}]
";
    let file = parse_file("shapes.test", text).unwrap();
    let reasons: Vec<Reason> = classify_file(&file).iter().map(|c| c.reason).collect();
    assert_eq!(
        reasons,
        [
            Reason::UnsupportedEncoding,
            Reason::UnsupportedEncoding,
            Reason::NotAQuery,
            Reason::EligibleRows,
            Reason::ForbiddenBigQueryFeature,
            Reason::NonBigQueryType,
            Reason::ProtoOrEnum,
        ]
    );
}

#[test]
fn shared_sql_across_splits_is_listed_by_case() {
    use kumosql_googlesql_fixtures::inventory::{related_files_split_apart, shared_sql_held_out};
    use kumosql_googlesql_fixtures::{Scheme, Split};
    // Find a development and a held-out stem under the conformance scheme.
    let dev = (0..)
        .map(|i| format!("dev_{i}"))
        .find(|s| Scheme::Conformance.assign(s) == Split::Dev)
        .unwrap();
    let held = (0..)
        .map(|i| format!("held_{i}"))
        .find(|s| Scheme::Conformance.assign(s) == Split::HeldOut)
        .unwrap();
    let body = "[name=a]\nSELECT  1\n--\nARRAY<STRUCT<INT64>>[{1}]\n==\n[name=b]\nSELECT 2\n--\nARRAY<STRUCT<INT64>>[{2}]\n";
    let other = "[name=c]\nSELECT\n1\n--\nARRAY<STRUCT<INT64>>[{1}]\n==\n[name=d]\nSELECT 3\n--\nARRAY<STRUCT<INT64>>[{3}]\n";
    let files = vec![
        parse_file(&format!("{dev}.test"), body).unwrap(),
        parse_file(&format!("{held}.test"), other).unwrap(),
    ];
    let shared = shared_sql_held_out(&files, Scheme::Conformance);
    assert_eq!(shared.len(), 1);
    let (held_id, dev_id) = shared.iter().next().unwrap();
    assert_eq!(held_id.0, format!("{held}/c"));
    assert_eq!(dev_id.0, format!("{dev}/a"));
    assert!(related_files_split_apart(&files, Scheme::Conformance).is_empty());
}
