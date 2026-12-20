//! The reference evaluator scored against the GoogleSQL compliance tests (issue #306).
//!
//! ```text
//! # Offline: the checked-in sample, negative controls and minimized regressions.
//! cargo test -p kumosql-eval --test googlesql_conformance
//!
//! # Opt-in: every file of a local google/googlesql checkout at the pin, checked against the baseline.
//! KUMOSQL_GOOGLESQL_CHECKOUT=/path/to/googlesql \
//!   cargo test -p kumosql-eval --test googlesql_conformance full_checkout -- --ignored --nocapture
//!
//! # Opt-in: replay some cases with full diagnostics (the sample when no checkout is named).
//! KUMOSQL_CONFORMANCE_CASES='numeric/*' \
//!   cargo test -p kumosql-eval --test googlesql_conformance replay -- --ignored --nocapture
//! ```
//!
//! See `docs/googlesql-conformance.md` for the rules, the baseline and the environment variables.

#[path = "../conformance/mod.rs"]
mod conformance;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use conformance::compare::{compare, ulps, DiffKind, Mode, Verdict, MAX_ULPS};
use conformance::score::{
    evaluator, family, file_inputs, judge, options_for, run_engine, score_files, Config, Engine,
    Filter, Outcome, Ran, Run,
};
use conformance::{baseline, convert, report};
use kumosql_eval::{evaluate, EvalFailure, EvalResult, EvalType, Value as EV};
use kumosql_googlesql_fixtures::checkout::load_checkout;
use kumosql_googlesql_fixtures::classify::classify_file;
use kumosql_googlesql_fixtures::sample::load_sample;
use kumosql_googlesql_fixtures::value::{Expected, RowSet};
use kumosql_googlesql_fixtures::{parse_file, FixtureFile, Split};

fn sample() -> Vec<FixtureFile> {
    load_sample().expect("the checked-in sample loads")
}

fn score_sample(engine: Engine) -> Run {
    score_files(
        &sample(),
        &Config {
            engine,
            ..Config::default()
        },
    )
}

fn expected_rows(text: &str) -> RowSet {
    Expected::parse(text)
        .unwrap_or_else(|e| panic!("{text}: {e}"))
        .rows()
        .expect("rows")
}

fn result(columns: Vec<(Option<&str>, EvalType)>, rows: Vec<Vec<EV>>) -> EvalResult {
    EvalResult {
        columns: columns
            .into_iter()
            .map(|(n, t)| (n.map(str::to_string), t))
            .collect(),
        rows,
        ordered: false,
        deterministic: true,
        inexact: false,
        value_table: false,
        reasons: Vec::new(),
    }
}

fn x_int(rows: &[Option<i64>]) -> EvalResult {
    result(
        vec![(Some("x"), EvalType::Int64)],
        rows.iter()
            .map(|v| vec![v.map(EV::Int64).unwrap_or(EV::Null)])
            .collect(),
    )
}

fn diff_kind(expected: &str, actual: &EvalResult) -> Option<DiffKind> {
    compare(&expected_rows(expected), actual, Mode::Strict).kind()
}

// --- the offline sample ------------------------------------------------------------------------

#[test]
fn sample_scores_as_the_baseline_records() {
    let run = score_sample(evaluator());
    println!(
        "{}",
        report::text(&run, "Offline sample (scheme conformance)")
    );
    let differences = baseline::diff(&baseline::load(), &run, false);
    assert!(
        differences.is_empty(),
        "the sample no longer matches {}:\n{}",
        baseline::PATH,
        differences.join("\n")
    );
    // The sample is in the development split of every scheme; it never exposes a held-out case.
    assert!(run.results.iter().all(|r| r.split == Split::Dev));
}

#[test]
fn every_sample_case_is_in_exactly_one_denominator() {
    let files = sample();
    let run = score_files(&files, &Config::default());
    let total: usize = files.iter().map(|f| f.cases.len()).sum();
    assert_eq!(run.results.len(), total);
    let ids: BTreeSet<&str> = run.results.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids.len(), total, "case IDs are unique");
    for f in &run.files {
        let of_file: Vec<_> = run.results.iter().filter(|r| r.file == f.stem).collect();
        assert_eq!(f.cases, of_file.len());
        assert_eq!(
            f.scored,
            of_file.iter().filter(|r| r.outcome.is_scored()).count()
        );
        assert_eq!(
            f.exact,
            of_file.iter().filter(|r| r.outcome.is_exact()).count()
        );
    }
    // Every in-scope case is scored (never silently dropped) and every scored case is in scope.
    for (file, classes) in files.iter().map(|f| (f, classify_file(f))) {
        for (case, class) in file.cases.iter().zip(classes) {
            let r = run.results.iter().find(|r| r.id == case.id.0).unwrap();
            assert_eq!(
                r.outcome.is_scored(),
                class.reason.is_eligible(),
                "{}",
                case.id
            );
        }
    }
    let scored = run.results.iter().filter(|r| r.outcome.is_scored()).count();
    assert!(scored > 50, "the sample scores {scored} cases");
}

#[test]
fn inputs_are_converted_from_the_printed_preparation_rows() {
    // Every table is rebuilt from the printed rows of its preparation block alone, typed, and never
    // by running the preparation SQL; a table that cannot be rebuilt exactly is refused by name.
    let mut built_tables = 0;
    let mut refused_tables = 0;
    for file in sample() {
        let inputs = file_inputs(&file);
        for table in file.tables() {
            let key = table.name.to_ascii_lowercase();
            if let Some(why) = inputs.refused.get(&key) {
                assert!(!why.is_empty());
                assert!(inputs.db.lookup(&table.name).unwrap().is_none());
                refused_tables += 1;
                continue;
            }
            let printed = table.contents.as_ref().unwrap();
            let built = inputs.db.lookup(&table.name).unwrap().unwrap();
            assert_eq!(built.rows.len(), printed.rows.len(), "{}", table.name);
            assert_eq!(built.columns.len(), printed.columns.len());
            for ((name, ty), col) in built.columns.iter().zip(&printed.columns) {
                assert_eq!(Some(name), col.name.as_ref());
                assert_eq!(*ty, convert::eval_type(&col.resolved_type).unwrap());
            }
            for (built_row, printed_row) in built.rows.iter().zip(&printed.rows) {
                for ((v, p), (_, ty)) in built_row.iter().zip(printed_row).zip(&built.columns) {
                    assert_eq!(*v, convert::eval_value(p, ty).unwrap());
                }
            }
            built_tables += 1;
        }
    }
    assert!(
        built_tables > 0 && refused_tables > 0,
        "{built_tables} built, {refused_tables} refused"
    );
    // The analytic_rank table has an INT32 column: refused, not narrowed or widened.
    let files = sample();
    let rank = files.iter().find(|f| f.stem == "analytic_rank").unwrap();
    assert!(file_inputs(rank).refused["testtable"].contains("INT32"));
    // Values the evaluator cannot hold exactly are refused, never rounded.
    let pico = Expected::parse("ARRAY<STRUCT<t TIMESTAMP>>[{2001-01-01 00:00:00.123456789+00}]")
        .unwrap()
        .rows()
        .unwrap();
    assert!(convert::table(&pico)
        .unwrap_err()
        .contains("below microseconds"));
    let int32 = expected_rows("ARRAY<STRUCT<i INT32>>[{1}]");
    assert!(convert::table(&int32).unwrap_err().contains("INT32"));
}

#[test]
fn families_and_filters() {
    assert_eq!(family("analytic_sum_2"), "analytic");
    assert_eq!(family("numeric"), "numeric");
    assert_eq!(family("timestamp_with_default_time_zone_2"), "timestamp");
    let f = Filter::parse("numeric/*, analytic_r*,misc/one");
    assert!(f.matches("numeric/anything", "numeric"));
    assert!(f.matches("analytic_rank/x", "analytic_rank"));
    assert!(f.matches("misc/one", "misc"));
    assert!(!f.matches("misc/two", "misc"));
    assert!(f.wants_file("misc") && !f.wants_file("is_unknown"));
}

#[test]
fn baseline_detects_new_wrong_answers_and_quiet_skips() {
    let mut run = score_sample(evaluator());
    let base = baseline::load();
    assert!(baseline::diff(&base, &run, false).is_empty());
    // Round trip: the rendered sample parses back to the same per-file lines.
    let reparsed = baseline::parse(&baseline::render(&run, "test")).unwrap();
    for f in &run.files {
        assert_eq!(reparsed.files[&f.stem], base.files[&f.stem]);
    }

    let exact = run
        .results
        .iter()
        .position(|r| r.outcome.is_exact())
        .unwrap();
    let refused = run
        .results
        .iter()
        .position(|r| r.outcome == Outcome::Refusal)
        .unwrap();
    let wrong = run
        .results
        .iter()
        .enumerate()
        .position(|(i, r)| i != exact && r.outcome.is_exact())
        .unwrap();
    run.results[exact].outcome = Outcome::Skipped {
        reason: "input_unconvertible",
    };
    run.results[refused].outcome = Outcome::Exact {
        error: false,
        tolerance: false,
    };
    run.results[wrong].outcome = Outcome::Disagreement { kind: "rows" };
    let ids = [exact, refused, wrong].map(|i| run.results[i].id.clone());
    let differences = baseline::diff(&base, &run, false).join("\n");
    assert!(differences.contains(&format!(
        "case {}: REGRESSED: was exact, now skipped:input_unconvertible",
        ids[0]
    )));
    assert!(differences.contains(&format!(
        "case {}: improved: was refusal, now exact",
        ids[1]
    )));
    assert!(differences.contains(&format!(
        "case {}: REGRESSED: was exact, now disagreement:rows",
        ids[2]
    )));
    // A case dropped from the run is a difference too.
    run.results.retain(|r| r.id != ids[1]);
    let differences = baseline::diff(&base, &run, false).join("\n");
    assert!(differences.contains(&format!("case {}: was refusal, now not scored", ids[1])));
}

#[test]
fn held_out_overlap_labels() {
    // `analytic_sum` is a development file and `analytic_sum_2` a held-out one under the
    // conformance scheme. A held-out case with development SQL carries `shared_sql`, and both
    // files carry `related_file_split`.
    assert_eq!(
        conformance::score::SCHEME.assign("analytic_sum"),
        Split::Dev
    );
    assert_eq!(
        conformance::score::SCHEME.assign("analytic_sum_2"),
        Split::HeldOut
    );
    let block = "[name=one]\nSELECT 1 AS x\n--\nARRAY<STRUCT<x INT64>>[{1}]\n";
    let other = "[name=two]\nSELECT 2 AS x\n--\nARRAY<STRUCT<x INT64>>[{2}]\n";
    let files = [
        parse_file("analytic_sum.test", block).unwrap(),
        parse_file("analytic_sum_2.test", &format!("{block}==\n{other}")).unwrap(),
    ];
    let run = score_files(&files, &Config::default());
    let labels: BTreeMap<&str, &Vec<&str>> = run
        .results
        .iter()
        .map(|r| (r.id.as_str(), &r.overlap))
        .collect();
    assert_eq!(*labels["analytic_sum/one"], vec!["related_file_split"]);
    assert_eq!(
        *labels["analytic_sum_2/one"],
        vec!["shared_sql", "related_file_split"]
    );
    assert_eq!(*labels["analytic_sum_2/two"], vec!["related_file_split"]);
    assert_eq!(report::held_out_without_overlap(&run).scored, 0);
}

// --- negative controls: the comparator ---------------------------------------------------------

#[test]
fn control_lost_duplicate_is_a_disagreement() {
    let expected = "ARRAY<STRUCT<x INT64>>[unknown order:{1}, {1}, {2}]";
    assert_eq!(
        diff_kind(expected, &x_int(&[Some(1), Some(1), Some(2)])),
        None
    );
    assert_eq!(
        diff_kind(expected, &x_int(&[Some(2), Some(1), Some(1)])),
        None
    );
    assert_eq!(
        diff_kind(expected, &x_int(&[Some(1), Some(2)])),
        Some(DiffKind::RowCount)
    );
    // Same count, wrong multiplicities.
    assert_eq!(
        diff_kind(expected, &x_int(&[Some(1), Some(2), Some(2)])),
        Some(DiffKind::Rows)
    );
    // Inside a value: an unknown-order array is a multiset, not a set.
    let nested = "ARRAY<STRUCT<a ARRAY<>>>[{ARRAY<INT64>[unknown order:1, 1, 2]}]";
    let arr = |v: &[i64]| {
        result(
            vec![(Some("a"), EvalType::Array(Box::new(EvalType::Int64)))],
            vec![vec![EV::Array(v.iter().map(|&i| EV::Int64(i)).collect())]],
        )
    };
    assert_eq!(diff_kind(nested, &arr(&[2, 1, 1])), None);
    assert_eq!(diff_kind(nested, &arr(&[1, 2])), Some(DiffKind::Rows));
    assert_eq!(diff_kind(nested, &arr(&[1, 2, 2])), Some(DiffKind::Rows));
}

#[test]
fn control_wrong_type_on_an_empty_result_is_a_disagreement() {
    let expected = "ARRAY<STRUCT<x INT64>>[]";
    assert_eq!(diff_kind(expected, &x_int(&[])), None);
    let float = result(vec![(Some("x"), EvalType::Float64)], vec![]);
    assert_eq!(diff_kind(expected, &float), Some(DiffKind::ColumnType));
    let numeric = result(vec![(Some("x"), EvalType::Numeric)], vec![]);
    assert_eq!(diff_kind(expected, &numeric), Some(DiffKind::ColumnType));
    // Struct field names and nested types count.
    let expected = "ARRAY<STRUCT<s STRUCT<a INT64, b STRING>>>[]";
    let renamed = result(
        vec![(
            Some("s"),
            EvalType::Struct(vec![
                (Some("a".into()), EvalType::Int64),
                (Some("c".into()), EvalType::String),
            ]),
        )],
        vec![],
    );
    assert_eq!(diff_kind(expected, &renamed), Some(DiffKind::ColumnType));
    // Column names are exact; an anonymous column must stay anonymous.
    assert_eq!(
        diff_kind("ARRAY<STRUCT<X INT64>>[]", &x_int(&[])),
        Some(DiffKind::ColumnName)
    );
    let anonymous = result(vec![(None, EvalType::Int64)], vec![]);
    assert_eq!(
        diff_kind("ARRAY<STRUCT<x INT64>>[]", &anonymous),
        Some(DiffKind::ColumnName)
    );
    // A header ARRAY<> with no typed value is the only unchecked part, and is counted.
    let any_array = result(
        vec![(Some("a"), EvalType::Array(Box::new(EvalType::String)))],
        vec![],
    );
    assert_eq!(
        compare(
            &expected_rows("ARRAY<STRUCT<a ARRAY<>>>[]"),
            &any_array,
            Mode::Strict
        ),
        Verdict::Equal {
            tolerance: false,
            type_wildcards: 1
        }
    );
}

#[test]
fn control_wrong_null_result_is_a_disagreement() {
    assert_eq!(
        diff_kind("ARRAY<STRUCT<x INT64>>[{NULL}]", &x_int(&[None])),
        None
    );
    assert_eq!(
        diff_kind("ARRAY<STRUCT<x INT64>>[{NULL}]", &x_int(&[Some(0)])),
        Some(DiffKind::Rows)
    );
    assert_eq!(
        diff_kind("ARRAY<STRUCT<x INT64>>[{0}]", &x_int(&[None])),
        Some(DiffKind::Rows)
    );
    // Zero rows, one NULL row and two NULL rows are three answers.
    assert_eq!(
        diff_kind("ARRAY<STRUCT<x INT64>>[{NULL}]", &x_int(&[])),
        Some(DiffKind::RowCount)
    );
    assert_eq!(
        diff_kind(
            "ARRAY<STRUCT<x INT64>>[unknown order:{NULL}, {NULL}]",
            &x_int(&[None])
        ),
        Some(DiffKind::RowCount)
    );
    // A typed NULL is checked through the column type.
    let string_null = result(vec![(Some("x"), EvalType::String)], vec![vec![EV::Null]]);
    assert_eq!(
        diff_kind("ARRAY<STRUCT<x INT64>>[{NULL}]", &string_null),
        Some(DiffKind::ColumnType)
    );
    // An empty array is not a NULL array.
    let empty = result(
        vec![(Some("a"), EvalType::Array(Box::new(EvalType::Int64)))],
        vec![vec![EV::Array(vec![])]],
    );
    assert_eq!(
        diff_kind("ARRAY<STRUCT<a ARRAY<>>>[{ARRAY<INT64>(NULL)}]", &empty),
        Some(DiffKind::Rows)
    );
}

#[test]
fn control_order_nan_and_float_tolerance() {
    let known = "ARRAY<STRUCT<x INT64>>[known order:{1}, {2}]";
    let mut asc = x_int(&[Some(1), Some(2)]);
    asc.ordered = true;
    assert_eq!(diff_kind(known, &asc), None);
    let mut desc = x_int(&[Some(2), Some(1)]);
    desc.ordered = true;
    assert_eq!(diff_kind(known, &desc), Some(DiffKind::RowOrder));
    // A known-order array inside a value is a list.
    let nested = "ARRAY<STRUCT<a ARRAY<>>>[{ARRAY<INT64>[known order:1, 2]}]";
    let arr = result(
        vec![(Some("a"), EvalType::Array(Box::new(EvalType::Int64)))],
        vec![vec![EV::Array(vec![EV::Int64(2), EV::Int64(1)])]],
    );
    assert_eq!(diff_kind(nested, &arr), Some(DiffKind::Rows));

    let f = |vals: &[f64]| {
        result(
            vec![(Some("x"), EvalType::Float64)],
            vals.iter().map(|&v| vec![EV::Float64(v)]).collect(),
        )
    };
    assert_eq!(
        diff_kind("ARRAY<STRUCT<x DOUBLE>>[{nan}]", &f(&[f64::NAN])),
        None
    );
    assert_eq!(
        diff_kind("ARRAY<STRUCT<x DOUBLE>>[{nan}]", &f(&[1.0])),
        Some(DiffKind::Rows)
    );
    assert_eq!(
        diff_kind("ARRAY<STRUCT<x DOUBLE>>[{inf}]", &f(&[f64::MAX])),
        Some(DiffKind::Rows)
    );
    assert_eq!(diff_kind("ARRAY<STRUCT<x DOUBLE>>[{0}]", &f(&[-0.0])), None);
    let base = 0.1f64;
    let within = f64::from_bits(base.to_bits() + MAX_ULPS);
    let beyond = f64::from_bits(base.to_bits() + MAX_ULPS + 1);
    assert_eq!(ulps(base, within), MAX_ULPS);
    assert_eq!(
        compare(
            &expected_rows("ARRAY<STRUCT<x DOUBLE>>[{0.1}]"),
            &f(&[within]),
            Mode::Strict
        ),
        Verdict::Equal {
            tolerance: true,
            type_wildcards: 0
        }
    );
    assert_eq!(
        diff_kind("ARRAY<STRUCT<x DOUBLE>>[{0.1}]", &f(&[beyond])),
        Some(DiffKind::Rows)
    );
    // NUMERIC compares exactly, with trailing zeros normalised.
    let num = |t: &str| {
        result(
            vec![(Some("x"), EvalType::Numeric)],
            vec![vec![EV::numeric(t)]],
        )
    };
    assert_eq!(
        diff_kind("ARRAY<STRUCT<x NUMERIC>>[{1.5}]", &num("1.50")),
        None
    );
    assert_eq!(
        diff_kind("ARRAY<STRUCT<x NUMERIC>>[{1.5}]", &num("1.500000001")),
        Some(DiffKind::Rows)
    );
}

#[test]
fn control_errors_refusals_timeouts_and_crashes_are_classified() {
    let files = sample();
    let file = files.iter().find(|f| f.stem == "misc").unwrap();
    let case = file
        .cases
        .iter()
        .find(|c| c.expected_rows().is_some())
        .unwrap();
    let expected = case.expected.parsed().unwrap();
    let (o, _) = judge(expected, Err(EvalFailure::Unsupported("x".into())));
    assert_eq!(o, Outcome::Refusal);
    let (o, _) = judge(expected, Err(EvalFailure::RuntimeError("x".into())));
    assert_eq!(o, Outcome::UnexpectedError);
    let error = Expected::parse("ERROR: generic::out_of_range: overflow").unwrap();
    let (o, _) = judge(&error, Err(EvalFailure::RuntimeError("x".into())));
    assert!(o.is_exact());
    let (o, _) = judge(&error, Err(EvalFailure::AnalysisError("x".into())));
    assert_eq!(o, Outcome::ErrorCodeDiffers);
    let (o, _) = judge(&error, Ok(x_int(&[])));
    assert_eq!(
        o,
        Outcome::Disagreement {
            kind: "rows_instead_of_error"
        }
    );
    // A result the evaluator flags as undetermined is never exact.
    let mut flagged = x_int(&[Some(1)]);
    flagged.deterministic = false;
    let one = Expected::parse("ARRAY<STRUCT<x INT64>>[{1}]").unwrap();
    assert_eq!(judge(&one, Ok(flagged.clone())).0, Outcome::Undetermined);
    flagged.rows = vec![vec![EV::Int64(2)]];
    assert!(judge(&one, Ok(flagged)).0.is_wrong());

    let inputs = file_inputs(file);
    let sleepy: Engine = Arc::new(|_, _, _| {
        std::thread::sleep(Duration::from_secs(5));
        Err(EvalFailure::Unsupported("late".into()))
    });
    let ran = run_engine(
        &sleepy,
        &case.sql,
        &inputs.db,
        &options_for(case),
        Duration::from_millis(50),
    );
    assert!(matches!(ran, Ran::Timeout));
    let panicky: Engine = Arc::new(|_, _, _| panic!("boom"));
    let ran = run_engine(
        &panicky,
        &case.sql,
        &inputs.db,
        &options_for(case),
        Duration::from_secs(5),
    );
    assert!(matches!(ran, Ran::Crash(ref m) if m == "boom"));
}

// --- negative controls: deliberately broken engines over the real sample ----------------------

/// Wraps the evaluator, breaks its answer with `sabotage` when it applies, and records the SQL of
/// every case it changed.
fn sabotaged(sabotage: fn(&mut EvalResult) -> bool) -> (Engine, Arc<Mutex<BTreeSet<String>>>) {
    let changed = Arc::new(Mutex::new(BTreeSet::new()));
    let log = Arc::clone(&changed);
    let engine: Engine = Arc::new(move |sql, db, options| {
        let mut r = evaluate(sql, db, options)?;
        if sabotage(&mut r) {
            log.lock().unwrap().insert(sql.to_string());
        }
        Ok(r)
    });
    (engine, changed)
}

/// Every case the sabotage changed and the true evaluator got exactly right must now be wrong.
fn assert_caught(name: &str, sabotage: fn(&mut EvalResult) -> bool) {
    let files = sample();
    let truth = score_files(&files, &Config::default());
    let (engine, changed) = sabotaged(sabotage);
    let broken = score_files(
        &files,
        &Config {
            engine,
            ..Config::default()
        },
    );
    let changed = changed.lock().unwrap().clone();
    let sql_of: BTreeMap<&str, &str> = files
        .iter()
        .flat_map(|f| f.cases.iter().map(|c| (c.id.0.as_str(), c.sql.as_str())))
        .collect();
    let mut caught = 0;
    for (t, b) in truth.results.iter().zip(&broken.results) {
        assert_eq!(t.id, b.id);
        if !changed.contains(sql_of[t.id.as_str()]) || !t.outcome.is_exact() {
            continue;
        }
        assert!(
            b.outcome.is_wrong(),
            "{name}: {} was exact and was broken, but scored {}",
            t.id,
            b.outcome.label()
        );
        caught += 1;
    }
    assert!(
        caught > 0,
        "{name}: the control broke no exact case of the sample"
    );
    println!("{name}: {caught} broken exact cases, all scored wrong");
}

#[test]
fn control_engine_that_loses_a_duplicate_row() {
    assert_caught("lost duplicate", |r| {
        let n = r.rows.len();
        for i in 0..n {
            for j in i + 1..n {
                if r.rows[i] == r.rows[j] {
                    r.rows.remove(j);
                    return true;
                }
            }
        }
        false
    });
}

#[test]
fn control_engine_that_mistypes_an_empty_result() {
    assert_caught("wrong type on an empty result", |r| {
        if !r.rows.is_empty() || r.columns.is_empty() {
            return false;
        }
        let t = &mut r.columns[0].1;
        *t = if *t == EvalType::Int64 {
            EvalType::Float64
        } else {
            EvalType::Int64
        };
        true
    });
}

#[test]
fn control_engine_that_returns_a_wrong_null() {
    assert_caught("wrong NULL", |r| {
        // Replace the first NULL with a non-NULL of its column type, or else a value with NULL.
        for row in r.rows.iter_mut() {
            for (v, (_, t)) in row.iter_mut().zip(&r.columns) {
                if v.is_null() {
                    let filler = match t {
                        EvalType::Int64 => EV::Int64(0),
                        EvalType::Float64 => EV::Float64(0.0),
                        EvalType::Bool => EV::Bool(false),
                        EvalType::String => EV::String(String::new()),
                        EvalType::Array(_) => EV::Array(vec![]),
                        _ => continue,
                    };
                    *v = filler;
                    return true;
                }
            }
        }
        for row in r.rows.iter_mut() {
            if let Some(v) = row.iter_mut().find(|v| !v.is_null()) {
                *v = EV::Null;
                return true;
            }
        }
        false
    });
}

// --- opt-in runs -------------------------------------------------------------------------------

fn checkout_files() -> Option<(String, Vec<FixtureFile>)> {
    let path = std::env::var("KUMOSQL_GOOGLESQL_CHECKOUT").ok()?;
    let corpus = load_checkout(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    Some((format!("{:?}", corpus.revision), corpus.files))
}

fn timeout() -> Duration {
    std::env::var("KUMOSQL_CONFORMANCE_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or(conformance::score::DEFAULT_TIMEOUT)
}

#[test]
#[ignore = "needs KUMOSQL_GOOGLESQL_CHECKOUT (a local google/googlesql checkout at the pin)"]
fn full_checkout_matches_the_baseline() {
    let (revision, files) = checkout_files()
        .expect("set KUMOSQL_GOOGLESQL_CHECKOUT to a google/googlesql checkout at the pin");
    let started = std::time::Instant::now();
    let run = score_files(
        &files,
        &Config {
            timeout: timeout(),
            ..Config::default()
        },
    );
    let elapsed = started.elapsed();
    println!(
        "{}",
        report::text(
            &run,
            &format!(
                "Full corpus, revision {revision}, scheme conformance, {:.1}s",
                elapsed.as_secs_f64()
            )
        )
    );
    if let Ok(path) = std::env::var("KUMOSQL_CONFORMANCE_REPORT") {
        let text = serde_json::to_string_pretty(&report::json(&run)).unwrap();
        std::fs::write(&path, text).unwrap_or_else(|e| panic!("{path}: {e}"));
        println!("JSON report written to {path}");
    }
    if std::env::var("KUMOSQL_CONFORMANCE_BLESS").is_ok_and(|v| v == "1") {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(baseline::PATH);
        std::fs::write(
            &path,
            baseline::render(&run, "Regenerated by KUMOSQL_CONFORMANCE_BLESS=1."),
        )
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        println!("baseline written to {}", path.display());
        return;
    }
    let differences = baseline::diff(&baseline::load(), &run, true);
    assert!(
        differences.is_empty(),
        "the run differs from {}:\n{}",
        baseline::PATH,
        differences.join("\n")
    );
}

#[test]
#[ignore = "replays the cases named by KUMOSQL_CONFORMANCE_CASES"]
fn replay() {
    let filter = Filter::parse(
        &std::env::var("KUMOSQL_CONFORMANCE_CASES")
            .expect("set KUMOSQL_CONFORMANCE_CASES to case IDs or patterns (`numeric/*`)"),
    );
    let files = checkout_files().map(|(_, f)| f).unwrap_or_else(sample);
    let mut shown = 0;
    for file in &files {
        if !filter.wants_file(&file.stem) {
            continue;
        }
        let inputs = file_inputs(file);
        let classes = classify_file(file);
        for (case, class) in file.cases.iter().zip(classes) {
            if !filter.matches(&case.id.0, &file.stem) {
                continue;
            }
            shown += 1;
            println!("==== {} ({}:{})", case.id, file.name, case.line);
            println!(
                "split {}, family {}, primary reason {}",
                conformance::score::SCHEME.assign(&file.stem).as_str(),
                family(&file.stem),
                class.reason.as_str()
            );
            let options = options_for(case);
            println!("time zone {}", options.time_zone);
            for name in &case.prepared_references {
                match (inputs.db.lookup(name), inputs.refused.get(name)) {
                    (Ok(Some(t)), _) => println!(
                        "table {name}: {} rows, columns {}",
                        t.rows.len(),
                        t.columns
                            .iter()
                            .map(|(n, t)| format!("{n} {t}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    (_, Some(why)) => println!("table {name}: refused: {why}"),
                    _ => println!("{name}: a prepared object, not a table"),
                }
            }
            println!("--- sql\n{}", case.sql);
            println!(
                "--- expected\n{}",
                case.expected_text.as_deref().unwrap_or("(none)")
            );
            let ran = run_engine(&evaluator(), &case.sql, &inputs.db, &options, timeout());
            match &ran {
                Ran::Done(Ok(r)) => {
                    println!(
                        "--- actual: ordered {}, deterministic {}, inexact {}, value table {}",
                        r.ordered, r.deterministic, r.inexact, r.value_table
                    );
                    println!(
                        "columns: {}",
                        r.columns
                            .iter()
                            .map(|(n, t)| format!("{} {t}", n.as_deref().unwrap_or("(anonymous)")))
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                    for row in r.rows.iter().take(50) {
                        println!(
                            "  {{{}}}",
                            row.iter().map(EV::display).collect::<Vec<_>>().join(", ")
                        );
                    }
                    if r.rows.len() > 50 {
                        println!("  ... {} rows", r.rows.len());
                    }
                    if !r.reasons.is_empty() {
                        println!("reasons: {}", r.reasons.join("; "));
                    }
                }
                Ran::Done(Err(e)) => println!("--- actual: {e}"),
                Ran::Timeout => println!("--- actual: timeout"),
                Ran::Crash(m) => println!("--- actual: panic: {m}"),
            }
            if class.reason.is_eligible() {
                let one = score_files(
                    std::slice::from_ref(file),
                    &Config {
                        filter: Some(Filter::parse(&case.id.0)),
                        timeout: timeout(),
                        ..Config::default()
                    },
                );
                let r = &one.results[0];
                println!("--- outcome {}\n{}", r.outcome.label(), r.detail);
            } else {
                println!("--- outcome excluded:{}", class.reason.as_str());
            }
        }
    }
    assert!(shown > 0, "no case matched");
}

// --- minimized regressions ---------------------------------------------------------------------

#[path = "../conformance/regressions.rs"]
mod regressions;

/// Parses a single synthetic compliance block, for the minimized regressions.
pub(crate) fn synthetic_file(text: &str) -> FixtureFile {
    parse_file("synthetic.test", text).expect("a well-formed synthetic block")
}
