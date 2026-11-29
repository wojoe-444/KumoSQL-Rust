//! The saved statistics: versioned, validated, gzip-compressed JSON, the file the Python
//! `kumosql.joinorder.stats.Statistics.save` writes and `load` reads.

#![allow(clippy::type_complexity)]

use std::collections::BTreeMap;
use std::io::{Read, Write};

use chrono::{NaiveDate, NaiveTime};
use kumosql_analysis::joinorder::*;
use serde_json::Value as Json;

/// A file as the Python implementation writes it: a pinned user row, tagged scalars of every
/// kind, a NULL key, one exact bin.
const PYTHON_FILE: &str = r#"{
  "version": 1,
  "tables": {
    "users": {
      "name": "users", "rows": 10, "columns": ["id", "created"],
      "sample": [
        {"id": 1, "created": {"type": "date", "value": "2020-01-01"}},
        {"id": 5, "created": {"type": "datetime", "value": "2020-01-02T03:04:05.000006"}},
        {"id": 7, "created": null}
      ],
      "pinned": 1, "weight": 4.5,
      "keys": {"id": {"domain": "users.id", "count": [1.0, 4.0, 5.0], "distinct": [1.0, 4.0, 5.0],
                       "sample_bins": [0, 1, 2], "exact_bins": [0]}}
    },
    "posts": {
      "name": "posts", "rows": 4, "columns": ["owner", "price", "blob", "span", "at", "day"],
      "sample": [
        {"owner": 1, "price": {"type": "decimal", "value": "12.50"}, "blob": {"type": "bytes", "value": "00ff"},
         "span": {"type": "timedelta", "value": [1, 2, 3]}, "at": {"type": "time", "value": "10:11:12"}, "day": 0.5},
        {"owner": 1, "price": {"type": "decimal", "value": "-3"}, "blob": {"type": "bytes", "value": ""},
         "span": {"type": "timedelta", "value": [0, 0, 0]}, "at": null, "day": true},
        {"owner": 5, "price": null, "blob": null, "span": null, "at": null, "day": "x"},
        {"owner": null, "price": null, "blob": null, "span": null, "at": null, "day": null}
      ],
      "pinned": 0, "weight": 1.0,
      "keys": {"owner": {"domain": "users.id", "count": [2.0, 1.0, 0.0], "distinct": [1.0, 1.0, 0.0],
                          "sample_bins": [0, 0, 1, -1], "exact_bins": []}}
    }
  },
  "domains": {"users.id": {"name": "users.id", "nbins": 3, "binning": "range", "heavy": [[1, 0]]}},
  "column_domain": [["posts", "owner", "users.id"], ["users", "id", "users.id"]]
}"#;

fn gzip(text: &str) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(text.as_bytes()).unwrap();
    e.finish().unwrap()
}

fn gunzip(bytes: &[u8]) -> String {
    let mut text = String::new();
    flate2::read::GzDecoder::new(bytes)
        .read_to_string(&mut text)
        .unwrap();
    text
}

fn set(items: &[&str]) -> std::collections::BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[test]
fn a_file_written_by_the_python_implementation_loads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stats.json.gz");
    std::fs::write(&path, gzip(PYTHON_FILE)).unwrap();
    let stats = Statistics::load(&path).unwrap();

    let users = &stats.tables["users"];
    assert_eq!((users.rows, users.pinned, users.weight), (10, 1, 4.5));
    assert_eq!(
        users.sample[0][1],
        Scalar::Date(NaiveDate::from_ymd_opt(2020, 1, 1).unwrap())
    );
    assert_eq!(
        users.sample[1][1],
        Scalar::DateTime(
            NaiveDate::from_ymd_opt(2020, 1, 2)
                .unwrap()
                .and_hms_micro_opt(3, 4, 5, 6)
                .unwrap()
        )
    );
    assert_eq!(users.sample[2][1], Scalar::Null);
    let ks = &users.keys["id"];
    assert_eq!(ks.exact_bins, [0usize].into_iter().collect());
    assert_eq!(ks.sample_bins, vec![Some(0), Some(1), Some(2)]);

    let posts = &stats.tables["posts"];
    assert_eq!(posts.sample[0][1], Scalar::Decimal("12.50".into()));
    assert_eq!(posts.sample[0][2], Scalar::Bytes(vec![0, 255]));
    assert_eq!(
        posts.sample[0][3],
        Scalar::Duration {
            days: 1,
            seconds: 2,
            micros: 3
        }
    );
    assert_eq!(
        posts.sample[0][4],
        Scalar::Time(NaiveTime::from_hms_opt(10, 11, 12).unwrap())
    );
    assert_eq!(posts.sample[0][5], Scalar::Float(0.5));
    assert_eq!(posts.sample[1][5], Scalar::Bool(true));
    assert_eq!(posts.sample[2][5], Scalar::Str("x".into()));
    assert_eq!(posts.keys["owner"].sample_bins[3], None);

    let domain = &stats.domains["users.id"];
    assert_eq!((domain.nbins, domain.binning), (3, Binning::Range));
    assert_eq!(domain.heavy_bin(&Scalar::Int(1)), Some(0));
    assert_eq!(domain.heavy_bin(&Scalar::Float(1.0)), Some(0)); // 1 and 1.0 are one key
    assert_eq!(domain.heavy_bin(&Scalar::Int(2)), None);

    // and it is usable: the estimator reads it like statistics collected here
    let q = parse_join_query(
        "SELECT COUNT(*) FROM posts AS p, users AS u WHERE p.owner = u.id AND u.id = 1",
    )
    .unwrap();
    let est = FactorEstimator::new(&stats).estimate(&q, &set(&["p", "u"]));
    assert!(est > 0.0 && est.is_finite(), "{est}");
}

#[test]
fn saved_files_are_versioned_gzip_json_that_round_trips() {
    let stats = Statistics::from_json(PYTHON_FILE).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stats.json.gz");
    stats.save(&path).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(&bytes[..2], &[0x1f, 0x8b], "gzip magic");
    let doc: Json = serde_json::from_str(&gunzip(&bytes)).unwrap();
    assert_eq!(doc["version"], 1);
    let mut top: Vec<&String> = doc.as_object().unwrap().keys().collect();
    top.sort();
    assert_eq!(top, ["column_domain", "domains", "tables", "version"]);
    assert_eq!(doc["tables"]["users"]["pinned"], 1);
    assert_eq!(
        doc["tables"]["users"]["keys"]["id"]["exact_bins"],
        serde_json::json!([0])
    );
    assert_eq!(
        doc["domains"]["users.id"]["heavy"],
        serde_json::json!([[1, 0]])
    );
    assert_eq!(
        doc["tables"]["posts"]["sample"][0]["blob"],
        serde_json::json!({"type": "bytes", "value": "00ff"})
    );
    let back = Statistics::load(&path).unwrap();
    assert_eq!(back, stats);
    // plain JSON text is read too
    assert_eq!(
        Statistics::from_json(&stats.to_json().unwrap()).unwrap(),
        stats
    );
}

#[test]
fn collected_statistics_round_trip_with_every_kind_of_value() {
    let day = NaiveDate::from_ymd_opt(2021, 6, 30).unwrap();
    let users: Vec<Vec<Scalar>> = (0..8)
        .map(|i| {
            vec![
                Scalar::Int(i),
                Scalar::Date(day),
                Scalar::DateTime(day.and_hms_opt(1, 2, 3).unwrap()),
                Scalar::Timestamp(1_600_000_000_000_000 + i),
                Scalar::Decimal(format!("{i}.25")),
                Scalar::Bytes(vec![i as u8]),
                Scalar::Duration {
                    days: i,
                    seconds: 1,
                    micros: 2,
                },
                if i % 2 == 0 {
                    Scalar::Null
                } else {
                    Scalar::Float(i as f64 / 4.0)
                },
            ]
        })
        .collect();
    let posts: Vec<Vec<Scalar>> = (0..20).map(|i| vec![Scalar::Int(i % 4)]).collect();
    let tables = BTreeMap::from([
        (
            "users".to_string(),
            (
                ["id", "d", "dt", "ts", "n", "b", "span", "f"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
                users,
            ),
        ),
        ("posts".to_string(), (vec!["owner".to_string()], posts)),
    ]);
    let stats = collect_statistics(
        &tables,
        &[(
            ("posts".into(), "owner".into()),
            ("users".into(), "id".into()),
        )],
        &StatsOptions::default(),
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.json.gz");
    stats.save(&path).unwrap();
    assert_eq!(Statistics::load(&path).unwrap(), stats);
}

fn mutate(from: &str, to: &str) -> String {
    assert!(PYTHON_FILE.contains(from), "fixture lacks {from}");
    PYTHON_FILE.replacen(from, to, 1)
}

#[test]
fn files_that_do_not_validate_are_refused() {
    let bad: Vec<(&str, String)> = vec![
        ("version", mutate(r#""version": 1"#, r#""version": 2"#)),
        (
            "binning",
            mutate(r#""binning": "range""#, r#""binning": "fancy""#),
        ),
        (
            "heavy bin out of range",
            mutate(r#""heavy": [[1, 0]]"#, r#""heavy": [[1, 5]]"#),
        ),
        (
            "duplicate heavy value",
            mutate(r#""heavy": [[1, 0]]"#, r#""heavy": [[1, 0], [1.0, 1]]"#),
        ),
        (
            "null heavy value",
            mutate(r#""heavy": [[1, 0]]"#, r#""heavy": [[null, 0]]"#),
        ),
        (
            "pinned beyond the sample",
            mutate(r#""pinned": 1"#, r#""pinned": 9"#),
        ),
        (
            "weight below one",
            mutate(r#""weight": 4.5"#, r#""weight": 0.5"#),
        ),
        (
            "sample larger than the table",
            mutate(r#""rows": 10"#, r#""rows": 2"#),
        ),
        (
            "count length",
            mutate(r#""count": [1.0, 4.0, 5.0]"#, r#""count": [1.0, 4.0]"#),
        ),
        (
            "negative count",
            mutate(
                r#""count": [1.0, 4.0, 5.0]"#,
                r#""count": [1.0, -4.0, 5.0]"#,
            ),
        ),
        (
            "sample bin out of range",
            mutate(r#""sample_bins": [0, 1, 2]"#, r#""sample_bins": [0, 1, 3]"#),
        ),
        (
            "sample bin count",
            mutate(r#""sample_bins": [0, 1, 2]"#, r#""sample_bins": [0, 1]"#),
        ),
        (
            "exact bin out of range",
            mutate(r#""exact_bins": [0]"#, r#""exact_bins": [7]"#),
        ),
        (
            "unknown domain",
            mutate(
                r#""domain": "users.id", "count": [1.0, 4.0"#,
                r#""domain": "nope", "count": [1.0, 4.0"#,
            ),
        ),
        (
            "unknown scalar type",
            mutate(r#""type": "date""#, r#""type": "pickle""#),
        ),
        ("bad date", mutate("2020-01-01", "2020-13-45")),
        (
            "bad bytes",
            mutate(r#""value": "00ff""#, r#""value": "zz""#),
        ),
        (
            "bad decimal",
            mutate(r#""value": "12.50""#, r#""value": "NaN""#),
        ),
        (
            "bad timedelta",
            mutate(r#""value": [1, 2, 3]"#, r#""value": [1, 2]"#),
        ),
        (
            "extra scalar field",
            mutate(
                r#"{"type": "date", "value": "2020-01-01"}"#,
                r#"{"type": "date", "value": "2020-01-01", "x": 1}"#,
            ),
        ),
        (
            "sample columns differ",
            mutate(r#"{"id": 1, "created""#, r#"{"id": 1, "made""#),
        ),
        (
            "extra top-level field",
            mutate(r#""version": 1,"#, r#""version": 1, "extra": 1,"#),
        ),
        (
            "column domain missing",
            mutate(r#", ["users", "id", "users.id"]"#, ""),
        ),
        (
            "column domain wrong",
            mutate(
                r#"["posts", "owner", "users.id"]"#,
                r#"["posts", "owner", "other"]"#,
            ),
        ),
        (
            "table name differs",
            mutate(r#""name": "posts""#, r#""name": "pots""#),
        ),
        (
            "duplicate column",
            mutate(
                r#""columns": ["id", "created"]"#,
                r#""columns": ["id", "id"]"#,
            ),
        ),
        (
            "float row count",
            mutate(r#""rows": 10"#, r#""rows": 10.0"#),
        ),
    ];
    for (what, text) in &bad {
        assert!(Statistics::from_json(text).is_err(), "accepted: {what}");
        assert!(
            Statistics::from_bytes(&gzip(text)).is_err(),
            "accepted gz: {what}"
        );
    }
    // the file the cases are cut from is fine
    assert!(Statistics::from_json(PYTHON_FILE).is_ok());
}

#[test]
fn pickles_and_corrupt_files_are_refused_with_a_reason() {
    // a pickle (what legacy caches were) is code, never data: refused, collected again
    let pickle = [
        0x80u8, 0x04, 0x95, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x8c,
    ];
    for bytes in [&pickle[..], b"not json", b"{}", b""] {
        let err = Statistics::from_bytes(bytes).unwrap_err();
        assert!(err.contains("regenerate statistics"), "{err}");
    }
    let good = gzip(PYTHON_FILE);
    let err = Statistics::from_bytes(&good[..good.len() / 2]).unwrap_err();
    assert!(err.contains("regenerate statistics"), "{err}");
    let dir = tempfile::tempdir().unwrap();
    assert!(Statistics::load(&dir.path().join("missing.json.gz")).is_err());
}

#[test]
fn unsupported_values_are_rejected_on_save() {
    let mut stats = Statistics::from_json(PYTHON_FILE).unwrap();
    stats.tables.get_mut("users").unwrap().sample[0][1] = Scalar::Float(f64::NAN);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nan.json.gz");
    assert!(stats.save(&path).is_err());
    assert!(
        !path.exists(),
        "nothing is written for a statistics set that would not load"
    );
    stats.tables.get_mut("users").unwrap().sample[0][1] = Scalar::Decimal("Infinity".into());
    assert!(stats.to_json().is_err());
    // a stored value that is not valid statistics shape is refused too
    stats.tables.get_mut("users").unwrap().sample[0][1] = Scalar::Null;
    stats
        .tables
        .get_mut("users")
        .unwrap()
        .keys
        .get_mut("id")
        .unwrap()
        .count
        .pop();
    assert!(stats.to_json().is_err());
}

#[test]
fn heavy_keys_and_range_bins_cover_every_row_once() {
    // value 1 occurs 40 times, 2 and 3 10 times each, 4..=33 once each
    let mut values: Vec<i64> = vec![1; 40];
    values.extend([2; 10]);
    values.extend([3; 10]);
    values.extend(4..=33);
    let tables = BTreeMap::from([
        (
            "t".to_string(),
            (
                vec!["k".to_string()],
                values
                    .iter()
                    .map(|v| vec![Scalar::Int(*v)])
                    .collect::<Vec<_>>(),
            ),
        ),
        (
            "u".to_string(),
            (
                vec!["k".to_string()],
                vec![vec![Scalar::Int(1)], vec![Scalar::Null]],
            ),
        ),
    ]);
    let joins = [(
        ("t".to_string(), "k".to_string()),
        ("u".to_string(), "k".to_string()),
    )];
    for binning in [Binning::Range, Binning::Degree] {
        let stats = collect_statistics(
            &tables,
            &joins,
            &StatsOptions {
                heavy_bins: 2,
                range_bins: 4,
                binning,
                ..StatsOptions::default()
            },
        );
        let domain = &stats.domains["t.k"];
        // the most frequent values get bins 0 and 1, in order of frequency
        assert_eq!(domain.heavy.len(), 2);
        assert_eq!(domain.heavy[0], (Scalar::Int(1), 0));
        assert_eq!(domain.heavy[1].1, 1);
        assert_eq!(domain.binning, binning);
        let ks = &stats.tables["t"].keys["k"];
        assert_eq!(ks.count.len(), domain.nbins);
        assert_eq!(ks.count.iter().sum::<f64>(), values.len() as f64);
        assert_eq!(ks.distinct.iter().sum::<f64>(), 33.0);
        assert!(ks
            .sample_bins
            .iter()
            .all(|b| b.is_some_and(|b| b < domain.nbins)));
        assert_eq!(ks.count[0], 40.0); // all of `t`'s rows with key 1
                                       // NULL keys have no bin and are not counted
        let us = &stats.tables["u"].keys["k"];
        assert_eq!(us.count.iter().sum::<f64>(), 1.0);
        assert_eq!(us.sample_bins, vec![Some(0), None]);
        // the file survives its own validation
        assert_eq!(
            Statistics::from_json(&stats.to_json().unwrap()).unwrap(),
            stats
        );
    }
}

#[test]
fn columns_joined_to_each_other_share_one_domain() {
    let pair = |a: (&str, &str), b: (&str, &str)| {
        (
            (a.0.to_string(), a.1.to_string()),
            (b.0.to_string(), b.1.to_string()),
        )
    };
    let domains = key_domains(&[
        pair(("a", "x"), ("b", "y")),
        pair(("b", "y"), ("c", "z")),
        pair(("d", "p"), ("e", "q")),
    ]);
    assert_eq!(domains[&("a".into(), "x".into())], "a.x");
    assert_eq!(domains[&("b".into(), "y".into())], "a.x");
    assert_eq!(domains[&("c".into(), "z".into())], "a.x");
    assert_eq!(domains[&("e".into(), "q".into())], "d.p");
    assert_eq!(domains.len(), 5);
}

// ------------------------------------------------------------------ typed values

#[test]
fn evaluator_tables_feed_statistics_and_typed_filters_run_on_them() {
    use kumosql_eval::{Numeric, Table, Value};

    let day = |d: u32| NaiveDate::from_ymd_opt(2020, 6, d).unwrap();
    let rows: Vec<Vec<Value>> = (1..=10)
        .map(|i: u32| {
            vec![
                Value::Int64(i as i64),
                Value::Date(day(i)),
                Value::Numeric(format!("{i}.5").parse::<Numeric>().unwrap()),
                Value::String(format!("n{i}")),
            ]
        })
        .collect();
    let table = Table::with_types(
        &[
            ("id", "INT64"),
            ("d", "DATE"),
            ("amount", "NUMERIC"),
            ("name", "STRING"),
        ],
        rows,
    )
    .unwrap();
    let data = table_data(&table).unwrap();
    assert_eq!(data.1[0][1], Scalar::Date(day(1)));
    assert_eq!(data.1[0][2], Scalar::Decimal("1.5".into()));

    let tables = BTreeMap::from([("t".to_string(), data)]);
    let stats = collect_statistics(&tables, &[], &StatsOptions::default());
    // typed values survive the saved form
    let back = Statistics::from_bytes(&stats.to_gzip().unwrap()).unwrap();
    assert_eq!(back, stats);

    let passing = |sql: &str| {
        let q = parse_join_query(sql).unwrap();
        let rows = passing_rows(&back.tables["t"], "t", &q.filters["t"]).expect(sql);
        rows.iter().filter(|p| **p).count()
    };
    assert_eq!(passing("SELECT * FROM t WHERE t.d >= DATE '2020-06-04'"), 7);
    assert_eq!(
        passing("SELECT * FROM t WHERE t.d BETWEEN DATE '2020-06-02' AND DATE '2020-06-04'"),
        3
    );
    assert_eq!(passing("SELECT * FROM t WHERE t.amount > NUMERIC '5.0'"), 6); // 5.5 ..= 10.5
    assert_eq!(passing("SELECT * FROM t WHERE t.name LIKE 'n1%'"), 2);

    // a value statistics cannot hold is refused when the table is read, not later
    let odd = Table::with_types(
        &[("a", "ARRAY<INT64>")],
        vec![vec![Value::Array(vec![Value::Int64(1)])]],
    )
    .unwrap();
    assert!(table_data(&odd).is_err());
    let nan = Table::with_types(&[("a", "FLOAT64")], vec![vec![Value::Float64(f64::NAN)]]).unwrap();
    assert!(table_data(&nan).is_err());
}
