//! The shipped BigQuery-to-DuckDB path checked against GoogleSQL's typed expected results.
//!
//! See `docs/googlesql-duckdb-translation.md`. Inputs come from the pinned compliance fixtures
//! (`kumosql-googlesql-fixtures`): tables from the printed rows of `[prepare_database]` blocks,
//! loaded into a scratch DuckDB file by test setup, never by the translator. Each case in scope
//! then takes the shipped path: `translate_sql` (the strict allowlist), `DuckDb::open` on the file
//! read-only, `DuckDb::run`. The rows are compared with the reference's typed rows.
//!
//! * Default tests are offline. They use the checked-in sample (`load_sample()`) and need no DuckDB.
//! * Tests marked "engine" run the sample on a real DuckDB program named by `KUMOSQL_TEST_DUCKDB`
//!   (else `duckdb` on `PATH`) and print `SKIPPED` without one.
//! * The full benchmark is `#[ignore]`d and needs `KUMOSQL_GOOGLESQL_CHECKOUT` too.

mod compare;
mod diag;
mod load;
mod score;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use kumosql_duckdb::{Cell, Column, DuckDb, Kind, Rows};
use kumosql_googlesql_fixtures::classify::classify_file;
use kumosql_googlesql_fixtures::sample::load_sample;
use kumosql_googlesql_fixtures::types::{FixtureType, Scalar};
use kumosql_googlesql_fixtures::value::{Expected, Order, RowSet, Value};
use kumosql_googlesql_fixtures::{load_checkout, Case, FixtureFile, Split};
use serde_json::json;

use compare::{Mode, Verdict};
use score::{Expectation, Limits, Record};

/// The DuckDB version the recorded baselines were measured with.
const PINNED_VERSION: &str = "v1.5.6";

fn engine() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("KUMOSQL_TEST_DUCKDB").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(path));
    }
    let probe = Command::new("duckdb")
        .arg("-version")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    probe.status.success().then(|| PathBuf::from("duckdb"))
}

macro_rules! engine_or_skip {
    () => {
        match engine() {
            Some(cli) => cli,
            None => {
                eprintln!("SKIPPED: no duckdb command-line program (set KUMOSQL_TEST_DUCKDB)");
                return;
            }
        }
    };
}

/// `-version`'s line that names the version (agent banners and the like are skipped).
fn engine_version(cli: &Path) -> String {
    let out = Command::new(cli)
        .arg("-version")
        .stdin(Stdio::null())
        .output()
        .expect("duckdb -version");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with('v'))
        .unwrap_or("unknown")
        .to_string()
}

fn engine_json(cli: &Path, limits: Limits) -> serde_json::Value {
    json!({
        "version": engine_version(cli),
        "path": "shipped: translate_sql, then DuckDb::open(file, read-only) and DuckDb::run",
        "session": "the backend's prelude: TimeZone UTC, NULLs first ascending, no extension autoload or install, external access off, configuration locked",
        "query_timeout_seconds": limits.query.as_secs_f64(),
        "max_rows": score::MAX_ROWS,
        "diagnostics": if limits.diagnostics { "same, driver_time_zone, text_decode, optimizer_off" } else { "off" },
        "processes": "one DuckDB process at a time",
    })
}

fn sample() -> Vec<FixtureFile> {
    load_sample().expect("the sample verifies against the manifest")
}

fn limits() -> Limits {
    Limits {
        query: Duration::from_secs(20),
        setup: Duration::from_secs(60),
        diagnostics: true,
    }
}

// ------------------------------------------------------------------------- a simulated engine

/// The DuckDB type text and the cell the backend promises for an expected value, built from the
/// fixture alone. Used to check the comparator on real expected rows without an engine.
fn promised(ty: &FixtureType, value: &Value, nested: bool) -> Cell {
    match value {
        Value::Null => Cell::Null,
        Value::Bool(b) => Cell::Bool(*b),
        Value::Int(i) => Cell::Int(*i as i64),
        Value::Double(f) if f.is_nan() => Cell::Str("NaN".into()),
        Value::Double(f) if f.is_infinite() => {
            Cell::Str(if *f > 0.0 { "Infinity" } else { "-Infinity" }.into())
        }
        Value::Double(f) => Cell::Float(*f),
        Value::Numeric(d) | Value::BigNumeric(d) => Cell::Str(d.to_string()),
        Value::String(s) => Cell::Str(s.clone()),
        Value::Date(d) => Cell::Str(format!("{:04}-{:02}-{:02}", d.year, d.month, d.day)),
        Value::Time(t) => Cell::Str(format!(
            "{:02}:{:02}:{:02}.{:06}",
            t.hour,
            t.minute,
            t.second,
            t.picos / 1_000_000
        )),
        Value::Datetime { date, time } => Cell::Str(format!(
            "{:04}-{:02}-{:02}{}{:02}:{:02}:{:02}.{:06}",
            date.year,
            date.month,
            date.day,
            if nested { ' ' } else { 'T' },
            time.hour,
            time.minute,
            time.second,
            time.picos / 1_000_000
        )),
        Value::Array(a) => {
            let elem = match ty {
                FixtureType::Array(Some(e)) => (**e).clone(),
                _ => match &a.own_type {
                    Some(FixtureType::Array(Some(e))) => (**e).clone(),
                    _ => FixtureType::Scalar(Scalar::Int64),
                },
            };
            Cell::List(
                a.elements
                    .iter()
                    .map(|v| promised(&elem, v, true))
                    .collect(),
            )
        }
        Value::Struct(values) => {
            let FixtureType::Struct(fields) = ty else {
                panic!("a struct value of type {ty}")
            };
            Cell::Map(
                fields
                    .iter()
                    .zip(values)
                    .enumerate()
                    .map(|(i, (f, v))| {
                        (
                            f.name.clone().unwrap_or(format!("v{i}")),
                            promised(&f.ty, v, true),
                        )
                    })
                    .collect(),
            )
        }
        other => panic!("not simulated: {other:?}"),
    }
}

fn simulated_type(ty: &FixtureType) -> String {
    match ty {
        FixtureType::Struct(fields) => format!(
            "STRUCT({})",
            fields
                .iter()
                .enumerate()
                .map(|(i, f)| format!(
                    "\"{}\" {}",
                    f.name.clone().unwrap_or(format!("v{i}")),
                    simulated_type(&f.ty)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        FixtureType::Array(Some(e)) => format!("{}[]", simulated_type(e)),
        other => load::duck_type(other)
            .unwrap()
            .replace("TIMESTAMPTZ", "TIMESTAMP WITH TIME ZONE"),
    }
}

fn kind_for(type_name: &str) -> Kind {
    if type_name.ends_with(']') || type_name.starts_with("STRUCT(") {
        Kind::Nested
    } else {
        Kind::Text
    }
}

/// The rows a perfect backend would return for `expected`.
fn simulate(expected: &RowSet) -> Rows {
    let columns: Vec<Column> = expected
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let type_name = simulated_type(&c.resolved_type);
            Column {
                name: format!("c{i}"),
                kind: kind_for(&type_name),
                type_name,
            }
        })
        .collect();
    let rows: Vec<Vec<Cell>> = expected
        .rows
        .iter()
        .map(|r| {
            r.iter()
                .zip(&expected.columns)
                .map(|(v, c)| promised(&c.resolved_type, v, false))
                .collect()
        })
        .collect();
    Rows {
        columns,
        total_rows: rows.len() as u64,
        rows,
        truncated: false,
    }
}

fn simulatable(rows: &RowSet) -> bool {
    fn ok(v: &Value) -> bool {
        match v {
            Value::Bytes(_)
            | Value::Float(_)
            | Value::Timestamp(_)
            | Value::Interval(_)
            | Value::Raw { .. } => false,
            Value::Array(a) => a.elements.iter().all(ok) && a.own_type.is_some(),
            Value::Struct(s) => s.iter().all(ok),
            _ => true,
        }
    }
    !rows.value_table
        && rows
            .columns
            .iter()
            .all(|c| load::duck_type(&c.resolved_type).is_ok())
        && rows.rows.iter().flatten().all(ok)
}

fn rowset(text: &str) -> RowSet {
    Expected::parse(text)
        .expect("expected text")
        .rows()
        .expect("rows")
}

// ------------------------------------------------------------------------------ offline tests

#[test]
fn every_sample_case_has_an_explicit_scope_and_translation_outcome() {
    let files = sample();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut total = 0;
    for file in &files {
        let (records, problem) = score::score_file(file, None, limits());
        assert!(problem.is_none());
        assert_eq!(
            records.len(),
            file.cases.len(),
            "no case dropped in {}",
            file.name
        );
        for r in &records {
            assert_eq!(
                r.split,
                Split::Dev,
                "the sample is development-only: {}",
                r.id
            );
            let key = if r.outcome.label == "excluded" {
                format!("excluded:{}", r.outcome.detail)
            } else {
                r.outcome.label.to_string()
            };
            *counts.entry(key).or_default() += 1;
            total += 1;
        }
    }
    let total_cases: usize = files.iter().map(|f| f.cases.len()).sum();
    assert_eq!(total, total_cases);
    eprintln!("{counts:#?}");
    // the translation (pure Rust) is deterministic: these are the sample's counts at the pin
    // (a change to the translator's allowlist moves these; update them with the doc)
    let expected: BTreeMap<String, usize> = [
        ("error_refused", 10),
        ("excluded:non_bigquery_feature", 44),
        ("excluded:non_bigquery_type", 4),
        ("excluded:nondeterministic", 1),
        ("excluded:own_time_zone", 1),
        ("excluded:proto_or_enum", 4),
        ("excluded:reads_non_bigquery_table", 5),
        ("excluded:unsupported_encoding", 2),
        ("refused", 32),
        ("translated", 29),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    assert_eq!(counts, expected);
}

#[test]
fn sample_tables_load_from_fixture_values_not_from_the_translator() {
    let files = sample();
    let mut tables = 0;
    let mut loadable = 0;
    for file in &files {
        let (scripts, not_loaded) = load::file_scripts(file);
        tables += scripts.len() + not_loaded.len();
        loadable += scripts.len();
        for (name, sql) in &scripts {
            assert!(
                sql.starts_with(&format!("CREATE TABLE {}", load::ident(name))),
                "{sql}"
            );
            assert!(
                !sql.contains("kumosql"),
                "setup text is the fixture's, not the backend's"
            );
        }
        for (name, why) in &not_loaded {
            assert!(!why.is_empty(), "{name}");
        }
    }
    assert!(tables > 0 && loadable > 0, "{tables} {loadable}");
    // exact literals for the awkward values
    use kumosql_googlesql_fixtures::types::FixtureType as T;
    let dbl = T::Scalar(Scalar::Double);
    assert_eq!(
        load::duck_literal(&dbl, &Value::Double(f64::NAN)).unwrap(),
        "CAST('NaN' AS DOUBLE)"
    );
    assert_eq!(
        load::duck_literal(&dbl, &Value::Double(-0.1)).unwrap(),
        "CAST('-0.1' AS DOUBLE)"
    );
    assert_eq!(
        load::duck_literal(&T::Scalar(Scalar::String), &Value::String("a\nb".into())).unwrap(),
        "decode(from_hex('610a62'))"
    );
    assert_eq!(
        load::duck_literal(&T::Scalar(Scalar::String), &Value::Null).unwrap(),
        "CAST(NULL AS VARCHAR)"
    );
    assert!(
        load::duck_type(&T::Scalar(Scalar::BigNumeric)).is_err(),
        "no silent narrowing"
    );
    assert!(load::duck_type(&T::Scalar(Scalar::Uint64)).is_err());
}

#[test]
fn the_comparator_accepts_a_perfect_backend_on_every_simulatable_sample_case() {
    let files = sample();
    let mut checked = 0;
    for file in &files {
        let (_, not_loaded) = load::file_scripts(file);
        for (case, class) in file.cases.iter().zip(classify_file(file)) {
            let Ok(Expectation::Rows(expected)) = score::scope(case, &class, &not_loaded) else {
                continue;
            };
            if !simulatable(&expected) {
                continue;
            }
            let actual = simulate(&expected);
            let verdict = compare::compare_rows(&expected, &actual, Mode::Strict);
            assert!(verdict.is_match(), "{}: {verdict:?}", case.id);
            checked += 1;
        }
    }
    assert!(checked >= 20, "{checked}");
}

#[test]
fn negative_controls_lost_duplicate_wrong_empty_type_wrong_null_and_order() {
    // a lost duplicate in a bag
    let expected = rowset("ARRAY<STRUCT<x INT64>>[unknown order:{1}, {1}, {2}]");
    let good = simulate(&expected);
    assert!(compare::compare_rows(&expected, &good, Mode::Strict).is_match());
    let mut lost = good.clone();
    lost.rows.remove(0);
    lost.total_rows = 2;
    assert!(matches!(
        compare::compare_rows(&expected, &lost, Mode::Strict),
        Verdict::Rows(_)
    ));
    // a duplicate replacing another value keeps the count but not the bag
    let mut swapped = good.clone();
    swapped.rows[2] = vec![Cell::Int(1)];
    assert!(matches!(
        compare::compare_rows(&expected, &swapped, Mode::Strict),
        Verdict::Rows(_)
    ));
    // an unknown order is a bag; a known order is a list
    let mut reordered = good.clone();
    reordered.rows.reverse();
    assert!(compare::compare_rows(&expected, &reordered, Mode::Strict).is_match());
    let known = rowset("ARRAY<STRUCT<x INT64>>[known order:{1}, {2}]");
    let mut k = simulate(&known);
    assert!(compare::compare_rows(&known, &k, Mode::Strict).is_match());
    k.rows.reverse();
    assert!(matches!(
        compare::compare_rows(&known, &k, Mode::Strict),
        Verdict::Rows(_)
    ));
    // the wrong type on an empty result
    let empty = rowset("ARRAY<STRUCT<x INT64>>[]");
    let mut e = simulate(&empty);
    assert!(compare::compare_rows(&empty, &e, Mode::Strict).is_match());
    e.columns[0].type_name = "DOUBLE".into();
    assert!(matches!(
        compare::compare_rows(&empty, &e, Mode::Strict),
        Verdict::Schema(_)
    ));
    e.columns[0].type_name = "DECIMAL(18,3)".into();
    assert!(matches!(
        compare::compare_rows(&empty, &e, Mode::Strict),
        Verdict::Schema(_)
    ));
    // a wrong NULL, both ways
    let nulls = rowset("ARRAY<STRUCT<x INT64, s STRING>>[{NULL, \"a\"}]");
    let mut n = simulate(&nulls);
    assert!(compare::compare_rows(&nulls, &n, Mode::Strict).is_match());
    n.rows[0][0] = Cell::Int(0);
    assert!(matches!(
        compare::compare_rows(&nulls, &n, Mode::Strict),
        Verdict::Rows(_)
    ));
    let mut n = simulate(&nulls);
    n.rows[0][1] = Cell::Null;
    assert!(matches!(
        compare::compare_rows(&nulls, &n, Mode::Strict),
        Verdict::Rows(_)
    ));
    // NaN and the 4-ULP float margin
    let floats = rowset("ARRAY<STRUCT<f DOUBLE>>[known order:{nan}, {0.1}]");
    let mut f = simulate(&floats);
    assert!(compare::compare_rows(&floats, &f, Mode::Strict).is_match());
    f.rows[1][0] = Cell::Float(f64::from_bits(0.1f64.to_bits() + 4));
    assert!(compare::compare_rows(&floats, &f, Mode::Strict).is_match());
    f.rows[1][0] = Cell::Float(f64::from_bits(0.1f64.to_bits() + 5));
    assert!(matches!(
        compare::compare_rows(&floats, &f, Mode::Strict),
        Verdict::Rows(_)
    ));
    // a form the backend does not promise is a conversion loss, not a match
    let ints = rowset("ARRAY<STRUCT<x INT64>>[{7}]");
    let mut i = simulate(&ints);
    i.columns[0].type_name = "BIGINT".into();
    i.rows[0][0] = Cell::Str("7".into());
    assert!(matches!(
        compare::compare_rows(&ints, &i, Mode::Strict),
        Verdict::ConversionLoss(_)
    ));
    assert!(compare::compare_rows(&ints, &i, Mode::Text).is_match());
    // a NULL array and an empty one are counted as an allowance
    let arrays = rowset("ARRAY<STRUCT<a ARRAY<>>>[{ARRAY<INT64>[]}]");
    let mut a = simulate(&arrays);
    a.rows[0][0] = Cell::Null;
    match compare::compare_rows(&arrays, &a, Mode::Strict) {
        Verdict::Match { allowances } => assert!(allowances.contains("null_array_as_empty")),
        other => panic!("{other:?}"),
    }
}

// ------------------------------------------------------------------------------- engine tests

fn open_sample_file(cli: &Path, folder: &Path, file: &FixtureFile) -> (DuckDb, Option<PathBuf>) {
    let loaded = load::build_database(cli, folder, file, Duration::from_secs(60));
    let path = loaded
        .database
        .clone()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or(":memory:".into());
    (
        DuckDb::open(&path, Some(cli), 20.0).expect("open"),
        loaded.database,
    )
}

/// Runs the whole sample on the engine and prints the summary. Engine test.
#[test]
fn engine_sample_run_matches_the_recorded_baseline_with_no_unlocalised_result() {
    let cli = engine_or_skip!();
    let files = sample();
    let mut records: Vec<Record> = Vec::new();
    for file in &files {
        let (r, problem) = score::score_file(file, Some(&cli), limits());
        assert!(problem.is_none(), "{problem:?}");
        records.extend(r);
    }
    let summary = score::summary(&files, &records, &engine_json(&cli, limits()));
    println!("{}", serde_json::to_string_pretty(&summary).unwrap());
    for r in &records {
        assert_ne!(
            r.outcome.stage, "unlocalised",
            "{}: {}",
            r.id, r.outcome.detail
        );
    }
    let lines = score::case_lines(&records);
    let baseline_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/googlesql_expected_results/sample-baseline.tsv");
    if std::env::var_os("KUMOSQL_DUCKDB_WRITE_BASELINE").is_some() {
        std::fs::write(
            &baseline_path,
            format!("# DuckDB {}\n{lines}", engine_version(&cli)),
        )
        .unwrap();
        return;
    }
    let baseline = std::fs::read_to_string(&baseline_path).expect("sample-baseline.tsv");
    let pinned = baseline
        .lines()
        .next()
        .unwrap_or("")
        .trim_start_matches("# DuckDB ")
        .to_string();
    let recorded: String = baseline.lines().skip(1).map(|l| format!("{l}\n")).collect();
    if engine_version(&cli).starts_with(PINNED_VERSION) && pinned.starts_with(PINNED_VERSION) {
        assert_eq!(
            lines, recorded,
            "the sample's outcomes moved from the recorded baseline"
        );
    } else if lines != recorded {
        eprintln!(
            "NOTE: DuckDB {} differs from the {pinned} baseline; not asserted",
            engine_version(&cli)
        );
    }
}

// ------------------------------------------------------------------------- the full benchmark

/// The opt-in full run on a verified local checkout. Without an engine it reports translation
/// coverage only and says the engine part was skipped.
///
/// `KUMOSQL_GOOGLESQL_CHECKOUT` (required), `KUMOSQL_TEST_DUCKDB`, `KUMOSQL_DUCKDB_JOBS` (1 or 2,
/// default 1; each job runs one DuckDB process at a time), `KUMOSQL_DUCKDB_MAX_FILES` (a bound for
/// a partial run), `KUMOSQL_DUCKDB_REPORT` (JSON summary path) and `KUMOSQL_DUCKDB_CASES` (per-case
/// TSV path). Nothing is written unless a path is given.
#[test]
#[ignore = "opt-in: needs KUMOSQL_GOOGLESQL_CHECKOUT and a DuckDB program"]
fn full_benchmark() {
    let Some(checkout) = std::env::var_os("KUMOSQL_GOOGLESQL_CHECKOUT").filter(|p| !p.is_empty())
    else {
        eprintln!("SKIPPED: set KUMOSQL_GOOGLESQL_CHECKOUT to a local google/googlesql checkout at the pin");
        return;
    };
    let corpus = load_checkout(&checkout).expect("a verified checkout");
    let cli = engine();
    if cli.is_none() {
        eprintln!("SKIPPED: no duckdb command-line program (set KUMOSQL_TEST_DUCKDB); translation coverage only");
    }
    let jobs: usize = std::env::var("KUMOSQL_DUCKDB_JOBS")
        .ok()
        .and_then(|j| j.parse().ok())
        .unwrap_or(1)
        .clamp(1, 2);
    let max_files: usize = std::env::var("KUMOSQL_DUCKDB_MAX_FILES")
        .ok()
        .and_then(|j| j.parse().ok())
        .unwrap_or(usize::MAX);
    let files: Vec<&FixtureFile> = corpus.files.iter().take(max_files).collect();
    let started = Instant::now();
    let limits = limits();
    let mut results: Vec<(usize, Vec<Record>, Option<String>)> = Vec::new();
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..jobs)
            .map(|job| {
                let files = &files;
                let cli = cli.as_deref();
                s.spawn(move || {
                    let mut out = Vec::new();
                    for (i, file) in files.iter().enumerate().filter(|(i, _)| i % jobs == job) {
                        let (records, problem) = score::score_file(file, cli, limits);
                        out.push((i, records, problem));
                    }
                    out
                })
            })
            .collect();
        for h in handles {
            results.extend(h.join().expect("a job"));
        }
    });
    results.sort_by_key(|(i, _, _)| *i);
    let mut records = Vec::new();
    for (_, r, problem) in results {
        if let Some(p) = problem {
            eprintln!("PROBLEM: {p}");
        }
        records.extend(r);
    }
    let engine = match &cli {
        Some(cli) => engine_json(cli, limits),
        None => json!({"version": "none", "skipped": "no engine: translation coverage only"}),
    };
    let mut summary = score::summary(&corpus.files[..files.len()], &records, &engine);
    summary["revision"] = json!(format!("{:?}", corpus.revision));
    summary["files"] = json!(files.len());
    summary["jobs"] = json!(jobs);
    summary["elapsed_seconds"] = json!(started.elapsed().as_secs());
    let text = serde_json::to_string_pretty(&summary).unwrap();
    println!("{text}");
    if let Some(path) = std::env::var_os("KUMOSQL_DUCKDB_REPORT").filter(|p| !p.is_empty()) {
        std::fs::write(path, &text).expect("write the report");
    }
    if let Some(path) = std::env::var_os("KUMOSQL_DUCKDB_CASES").filter(|p| !p.is_empty()) {
        std::fs::write(path, score::case_lines(&records)).expect("write the case list");
    }
    // every case is counted once, in or out of scope
    let total: usize = files.iter().map(|f| f.cases.len()).sum();
    assert_eq!(records.len(), total);
}

// ------------------------------------------------------------------- engine negative controls

/// Sample cases that agree on the engine, with their file's open backend.
struct Agreeing<'a> {
    file: &'a FixtureFile,
    case: &'a Case,
    expected: RowSet,
    translated: String,
}

fn agreeing<'a>(
    cli: &Path,
    files: &'a [FixtureFile],
    folder: &Path,
) -> Vec<(Agreeing<'a>, std::rc::Rc<DuckDb>)> {
    let mut out = Vec::new();
    for file in files {
        let (_, not_loaded) = load::file_scripts(file);
        let candidates: Vec<_> = file
            .cases
            .iter()
            .zip(classify_file(file))
            .filter_map(
                |(case, class)| match score::scope(case, &class, &not_loaded) {
                    Ok(Expectation::Rows(expected)) => kumosql_duckdb::translate_sql(&case.sql)
                        .ok()
                        .map(|t| (case, expected, t)),
                    _ => None,
                },
            )
            .collect();
        if candidates.is_empty() {
            continue;
        }
        let sub = folder.join(&file.stem);
        std::fs::create_dir_all(&sub).unwrap();
        let (db, _) = open_sample_file(cli, &sub, file);
        let db = std::rc::Rc::new(db);
        for (case, expected, translated) in candidates {
            let outcome = score::execute(
                &db,
                &Expectation::Rows(expected.clone()),
                &translated,
                limits(),
            );
            if outcome.label == "agree" {
                out.push((
                    Agreeing {
                        file,
                        case,
                        expected,
                        translated,
                    },
                    db.clone(),
                ));
            }
        }
    }
    out
}

fn has_duplicates(rows: &RowSet) -> bool {
    rows.rows
        .iter()
        .enumerate()
        .any(|(i, r)| rows.rows[..i].contains(r))
}

#[test]
fn engine_a_faulty_translation_is_a_wrong_result_localised_to_translation() {
    let cli = engine_or_skip!();
    let files = sample();
    let folder = tempfile::tempdir().unwrap();
    let agreeing = agreeing(&cli, &files, folder.path());
    assert!(!agreeing.is_empty());
    // fault 1: DISTINCT on a result with duplicate rows loses a duplicate
    let (dup, db) = agreeing
        .iter()
        .find(|(a, _)| a.expected.order != Order::Known && has_duplicates(&a.expected))
        .expect("an agreeing sample case with duplicate rows");
    let faulty = format!("SELECT DISTINCT * FROM ({}) AS \"fault\"", dup.translated);
    let outcome = score::execute(
        db,
        &Expectation::Rows(dup.expected.clone()),
        &faulty,
        limits(),
    );
    assert_eq!(
        (outcome.label, outcome.stage),
        ("wrong", "translation"),
        "{}: {}",
        dup.case.id,
        outcome.detail
    );
    // the unmutated translation still agrees: the fault is in the text, not the engine or the decoder
    let clean = score::execute(
        db,
        &Expectation::Rows(dup.expected.clone()),
        &dup.translated,
        limits(),
    );
    assert_eq!(clean.label, "agree", "{}", dup.case.id);
    // fault 2: a lost row on a non-empty result
    let (some, db) = agreeing
        .iter()
        .find(|(a, _)| !a.expected.rows.is_empty())
        .unwrap();
    let faulty = format!(
        "SELECT * FROM ({}) AS \"fault\" LIMIT {}",
        some.translated,
        some.expected.rows.len() - 1
    );
    let outcome = score::execute(
        db,
        &Expectation::Rows(some.expected.clone()),
        &faulty,
        limits(),
    );
    assert_eq!(
        (outcome.label, outcome.stage),
        ("wrong", "translation"),
        "{}: {}",
        some.case.id,
        outcome.detail
    );
    eprintln!(
        "faulty translations caught on {} and {} ({})",
        dup.case.id, some.case.id, some.file.name
    );
}

#[test]
fn engine_a_decoding_fault_is_localised_to_decoding() {
    let cli = engine_or_skip!();
    let files = sample();
    let folder = tempfile::tempdir().unwrap();
    let agreeing = agreeing(&cli, &files, folder.path());
    // a timestamp or date cell decoded one second (or one day) off
    let (case, db) = agreeing
        .iter()
        .find(|(a, _)| {
            a.expected
                .rows
                .iter()
                .flatten()
                .any(|v| matches!(v, Value::Timestamp(_) | Value::Date(_)))
        })
        .expect("an agreeing sample case with a DATE or TIMESTAMP");
    let mut rows = db.run(&case.translated, score::MAX_ROWS).unwrap();
    let mut changed = false;
    'outer: for row in &mut rows.rows {
        for cell in row.iter_mut() {
            if let Cell::Str(text) = cell {
                if text.len() >= 10 && text.as_bytes()[4] == b'-' {
                    // 2001-02-03 -> 2001-02-04 style: the decoder's bug, not DuckDB's answer
                    let day: u32 = text[8..10].parse().unwrap();
                    let new_day = if day < 28 { day + 1 } else { day - 1 };
                    text.replace_range(8..10, &format!("{new_day:02}"));
                    changed = true;
                    break 'outer;
                }
            }
        }
    }
    assert!(changed);
    let outcome = score::judge(db, &case.expected, &case.translated, &rows, limits());
    assert_eq!(
        (outcome.label, outcome.stage),
        ("wrong", "decoding"),
        "{}: {}",
        case.case.id,
        outcome.detail
    );
}

#[test]
fn engine_a_time_zone_difference_is_the_oracles_not_a_counterexample() {
    let cli = engine_or_skip!();
    let db = DuckDb::open(":memory:", Some(&cli), 20.0).unwrap();
    // The compliance driver reads zone-less timestamp text in America/Los_Angeles; BigQuery in UTC.
    let sql = "SELECT EXTRACT(HOUR FROM TIMESTAMP '2020-01-01 12:00:00+00') AS h";
    let translated = kumosql_duckdb::translate_sql(sql).expect("translated");
    let driver = rowset("ARRAY<STRUCT<h INT64>>[{4}]");
    let outcome = score::execute(&db, &Expectation::Rows(driver), &translated, limits());
    assert_eq!(
        (outcome.label, outcome.stage),
        ("oracle_time_zone", "oracle"),
        "{}",
        outcome.detail
    );
    let bigquery = rowset("ARRAY<STRUCT<h INT64>>[{12}]");
    assert_eq!(
        score::execute(&db, &Expectation::Rows(bigquery), &translated, limits()).label,
        "agree"
    );
}

#[test]
fn engine_inputs_stay_unchanged_and_contained() {
    let cli = engine_or_skip!();
    let files = sample();
    let folder = tempfile::tempdir().unwrap();
    let file = files
        .iter()
        .find(|f| !load::file_scripts(f).0.is_empty())
        .unwrap();
    let (db, path) = open_sample_file(&cli, folder.path(), file);
    let path = path.expect("a database file");
    let before = std::fs::read(&path).unwrap();
    let mut ran = 0;
    for case in &file.cases {
        if let Ok(t) = kumosql_duckdb::translate_sql(&case.sql) {
            let _ = db.run(&t, 100);
            ran += 1;
        }
    }
    assert!(ran > 0);
    // the strict translation refuses file access; handed to the engine directly, it is still off
    assert!(kumosql_duckdb::translate_sql("SELECT * FROM read_csv('x.csv')").is_err());
    let outside = folder.path().join("outside.csv");
    std::fs::write(&outside, "a\n1\n").unwrap();
    let direct = format!("SELECT * FROM read_csv('{}')", outside.display());
    assert!(db.run(&direct, 10).is_err(), "external access is off");
    assert!(db
        .run(
            &format!(
                "COPY (SELECT 1) TO '{}'",
                folder.path().join("w.csv").display()
            ),
            10
        )
        .is_err());
    assert!(!folder.path().join("w.csv").exists());
    assert_eq!(
        before,
        std::fs::read(&path).unwrap(),
        "the database file is unchanged"
    );
    // a diagnostic variant keeps the shipped prelude and lock; only its settings are added
    let script = db.script("SELECT 1;");
    for line in [
        "SET enable_external_access=false;",
        "SET lock_configuration=true;",
        "SET autoinstall_known_extensions=false;",
    ] {
        assert!(script.contains(line), "{line}");
    }
}

// ------------------------------------------------------------------ minimised known mismatches

/// Development-split mismatches of the full run, minimised. Each expectation is the reference's
/// answer for the original case (named), cut down to the construct. These pin the *current*
/// verdict: when the backend refuses or fixes a construct, the test fails and its row here should
/// be updated to the new outcome (`refused` or `agree`). They are never BigQuery counterexamples
/// on their own: each is checked against the reference's printed result, not against BigQuery.
const KNOWN_MISMATCHES: &[(&str, &str, &str, &str)] = &[
    (
        "numeric_aggregation_queries/numeric_avg_one",
        "SELECT AVG(x) AS a FROM (SELECT CAST(1 AS NUMERIC) AS x)",
        "ARRAY<STRUCT<a NUMERIC>>[{1}]",
        "schema",
    ),
    (
        "analytic_any_value/analytic_any_value_numeric",
        "SELECT x FROM (SELECT CAST(NULL AS NUMERIC) AS x UNION ALL SELECT 0.01)",
        "ARRAY<STRUCT<x NUMERIC>>[unknown order:{NULL}, {0.01}]",
        "schema",
    ),
    (
        "arithmetic_functions/arithmetic_functions_14_safe_divide",
        "SELECT SAFE_DIVIDE(1e300, 1e-300) AS q",
        "ARRAY<STRUCT<q DOUBLE>>[{NULL}]",
        "rows",
    ),
    (
        "group_by_all/group_by_all_no_agg_no_grouping_keys_regression_test",
        "SELECT 'a' AS x FROM (SELECT 1 AS id UNION ALL SELECT 2 AS id) GROUP BY ALL",
        "ARRAY<STRUCT<x STRING>>[{\"a\"}]",
        "rows",
    ),
    (
        "join_queries/double_key_inner_join",
        "SELECT a.id FROM (SELECT CAST('NaN' AS FLOAT64) AS v, 1 AS id) AS a INNER JOIN (SELECT CAST('NaN' AS FLOAT64) AS v) AS b USING (v)",
        "ARRAY<STRUCT<id INT64>>[]",
        "rows",
    ),
];

#[test]
fn engine_minimised_known_mismatches_keep_their_verdict() {
    let cli = engine_or_skip!();
    let db = DuckDb::open(":memory:", Some(&cli), 20.0).unwrap();
    let mut seen = Vec::new();
    for (origin, sql, expected, kind) in KNOWN_MISMATCHES {
        let translated = match kumosql_duckdb::translate_sql(sql) {
            Ok(t) => t,
            Err(why) => panic!("{origin}: now refused ({why}); record it as a refusal"),
        };
        let outcome = score::execute(
            &db,
            &Expectation::Rows(rowset(expected)),
            &translated,
            limits(),
        );
        assert_eq!(
            (outcome.label, outcome.stage),
            ("wrong", "translation"),
            "{origin}: {}",
            outcome.detail
        );
        assert!(
            outcome.detail.starts_with(kind),
            "{origin}: {}",
            outcome.detail
        );
        seen.push(format!("{origin}: {}", outcome.detail));
    }
    eprintln!("{}", seen.join("\n"));
}
