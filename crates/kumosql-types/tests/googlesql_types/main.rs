//! GoogleSQL compliance headers as a type-inference benchmark for the public Rust analysis path
//! (`kumosql::types::infer_query`). See `docs/googlesql-types-benchmark.md`.
//!
//! The default tests are offline: they score the checked-in sample of unmodified upstream files
//! (all in the development split) against `baseline/sample.json` and run the controls. The full
//! runs are opt-in and read an explicit local checkout of google/googlesql at the pin:
//!
//! ```text
//! KUMOSQL_GOOGLESQL_CHECKOUT=/path/to/googlesql \
//!   cargo test -p kumosql-types --test googlesql_types -- --ignored full_dev --nocapture
//! ```
//!
//! | Variable | Meaning |
//! | --- | --- |
//! | `KUMOSQL_GOOGLESQL_CHECKOUT` | The checkout (repository root or testdata directory). |
//! | `KUMOSQL_TYPES_BENCH_OUT` | A directory to write JSON results to. Nothing is written without it. |
//! | `KUMOSQL_TYPES_BENCH_CASES` | Comma-separated case IDs for `replay`. |
//! | `KUMOSQL_TYPES_BENCH_HELDOUT` | `aggregate` to measure the held-out files (counts only), `tuned-on-test` to replay a held-out case. |
//! | `KUMOSQL_TYPES_SQLGLOT_RESULTS` | The output of `sqlglot_types.py`, for `sqlglot_score`. |

mod bench;
mod report;
mod sqlglot;
mod tags;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use kumosql_googlesql_fixtures::case::ExpectedState;
use kumosql_googlesql_fixtures::inventory::{related_files_split_apart, shared_sql_held_out};
use kumosql_googlesql_fixtures::sample::load_sample;
use kumosql_googlesql_fixtures::{load_checkout, FixtureFile, Split};
use kumosql_types::{GType, StructField};
use serde_json::Value as Json;

use bench::{
    compare, compare_names, file_inputs, files_in, rust_predict, select, ColumnOutcome, Label,
    NameVerdict, Prediction, QueryOutcome, Run, TypeVerdict, SCHEME,
};
use report::{summarize, summarize_cases, Counts};

// ============================================================================ helpers

fn system() -> String {
    format!("kumosql-types {}", env!("CARGO_PKG_VERSION"))
}

fn baseline_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("googlesql_types")
        .join("baseline")
        .join(name)
}

fn read_baseline(name: &str) -> Json {
    let path = baseline_path(name);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "{}: {e}. Generate it with KUMOSQL_TYPES_BENCH_OUT (docs/googlesql-types-benchmark.md).",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("baseline is JSON")
}

/// Writes `json` as `<KUMOSQL_TYPES_BENCH_OUT>/<name>` when the variable is set.
fn write_out(name: &str, json: &Json) {
    let Ok(dir) = std::env::var("KUMOSQL_TYPES_BENCH_OUT") else {
        return;
    };
    let dir = PathBuf::from(dir);
    std::fs::create_dir_all(&dir).expect("output directory");
    let path = dir.join(name);
    let mut text = serde_json::to_string_pretty(json).expect("json");
    text.push('\n');
    std::fs::write(&path, text).expect("write output");
    println!("wrote {}", path.display());
}

fn checkout() -> Vec<FixtureFile> {
    let path = std::env::var("KUMOSQL_GOOGLESQL_CHECKOUT")
        .expect("set KUMOSQL_GOOGLESQL_CHECKOUT to a google/googlesql checkout at the pin");
    load_checkout(&path)
        .unwrap_or_else(|e| panic!("{path}: {e}"))
        .files
}

fn sample() -> Vec<FixtureFile> {
    load_sample().expect("the checked-in sample")
}

/// Inference recursion is bounded but deep; run on a large stack so a debug build cannot overflow.
fn on_big_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(256 * 1024 * 1024)
        .spawn(f)
        .expect("thread")
        .join()
        .unwrap_or_else(|e| std::panic::resume_unwind(e))
}

fn rust_run(files: &[&FixtureFile]) -> Run {
    bench::run(&system(), files, |_, case, inputs| {
        rust_predict(&case.sql, &inputs.catalog)
    })
}

/// Every scored case is counted once in every denominator, and every case of a scored file is
/// either scored or excluded with a reason.
fn check_denominators(run: &Run, files: &[&FixtureFile]) {
    let total_cases: usize = files.iter().map(|f| f.cases.len()).sum();
    assert_eq!(run.cases.len() + run.excluded.len(), total_cases);
    let ids: BTreeSet<&str> = run
        .cases
        .iter()
        .map(|c| c.id.as_str())
        .chain(run.excluded.iter().map(|e| e.id.as_str()))
        .collect();
    assert_eq!(ids.len(), total_cases, "a case is counted twice");
    let s = summarize(run);
    let t = &s.totals;
    assert_eq!(t.queries, run.cases.len());
    assert_eq!(t.query_outcomes.values().sum::<usize>(), t.queries);
    assert_eq!(t.column_outcomes.values().sum::<usize>(), t.columns);
    assert_eq!(t.names.values().sum::<usize>(), t.columns);
    assert_eq!(s.excluded.values().sum::<usize>(), run.excluded.len());
    for slices in [&s.by_split, &s.by_reason] {
        let q: usize = slices.values().map(|c| c.queries).sum();
        let c: usize = slices.values().map(|c| c.columns).sum();
        assert_eq!((q, c), (t.queries, t.columns));
    }
    let fam: usize = s.by_family.values().map(|c| c.columns).sum();
    assert_eq!(fam, t.columns);
    for case in &run.cases {
        let o = |x| case.columns.iter().filter(|c| c.outcome == x).count();
        match case.outcome {
            QueryOutcome::Correct => assert_eq!(o(ColumnOutcome::Correct), case.columns.len()),
            QueryOutcome::Incorrect => assert!(o(ColumnOutcome::Incorrect) > 0),
            QueryOutcome::Unknown => {
                assert_eq!(o(ColumnOutcome::Incorrect), 0);
                assert!(o(ColumnOutcome::Correct) < case.columns.len());
            }
            QueryOutcome::Unsupported => {
                assert_eq!(o(ColumnOutcome::Unsupported), case.columns.len())
            }
            QueryOutcome::Failed => assert_eq!(o(ColumnOutcome::Failed), case.columns.len()),
        }
        for c in &case.columns {
            if c.outcome == ColumnOutcome::Correct {
                assert!(
                    !c.partial_label,
                    "{}: a partial label cannot confirm",
                    case.id
                );
            }
        }
    }
}

// ============================================================================ offline tests

#[test]
fn sample_smoke_matches_the_baseline() {
    let (run, files_len) = on_big_stack(|| {
        let files = sample();
        let refs: Vec<&FixtureFile> = files.iter().collect();
        let run = rust_run(&refs);
        check_denominators(&run, &refs);
        (run, files.len())
    });
    assert_eq!(run.files.len(), files_len);
    println!("{}", report::text(&run, true, true));
    let json = report::baseline_json(&run);
    write_out("sample.json", &json);
    let g = report::guard(&run, &read_baseline("sample.json"), str::to_string);
    println!("{}", g.report(true));
    assert!(g.ok(), "{}", g.report(true));
    let s = summarize(&run);
    assert_eq!(s.totals.query(QueryOutcome::Failed), 0, "a query crashed");
    assert!(s.totals.column(ColumnOutcome::Correct) > 0);
}

#[test]
fn heldout_report_marks_exposure_and_hides_case_names() {
    // Exercise the serializer on development data without opening any held-out file.
    let run = on_big_stack(|| {
        let files = sample();
        rust_run(&files.iter().collect::<Vec<_>>())
    });
    let report = report::heldout_json(&run, &BTreeMap::new());
    assert_eq!(report["rust_split_exposure"], "tuned-on-test");
    let cases = report["cases"].as_object().unwrap();
    assert_eq!(cases.len(), run.cases.len());
    for case in &run.cases {
        assert!(cases.contains_key(&report::hidden_key(&case.id)));
        assert!(!cases.contains_key(&case.id));
    }
}

#[test]
fn sample_is_development_only_under_the_types_scheme() {
    for file in sample() {
        assert_eq!(SCHEME.assign(&file.stem), Split::Dev, "{}", file.name);
    }
    let files = sample();
    assert!(files_in(&files, Split::HeldOut).is_empty());
}

#[test]
fn sample_covers_every_reported_slice() {
    let run = on_big_stack(|| {
        let files = sample();
        let refs: Vec<&FixtureFile> = files.iter().collect();
        rust_run(&refs)
    });
    let s = summarize(&run);
    // `numeric_boundary` and `partial_label` have no scored sample column; `full_dev` checks them.
    for tag in tags::ALL
        .into_iter()
        .filter(|t| !["numeric_boundary", "partial_label"].contains(t))
    {
        assert!(
            s.by_tag[tag].columns > 0,
            "no sample column is tagged {tag}"
        );
    }
    for reason in bench::SCORED_REASONS {
        assert!(
            s.by_reason.contains_key(reason.as_str()),
            "no sample case is scored under {}",
            reason.as_str()
        );
    }
    // Empty and all-NULL results are read from the header, not dropped.
    assert!(run.cases.iter().any(|c| c
        .columns
        .iter()
        .any(|col| col.tags.contains("empty_result"))));
    assert!(run.cases.iter().any(|c| c
        .columns
        .iter()
        .any(|col| col.tags.contains("typed_null") && !col.partial_label)));
}

#[test]
fn inference_never_sees_the_expected_output() {
    on_big_stack(|| {
        let files = sample();
        for file in &files {
            // The same file with every expected result removed gives the same catalog and answers.
            let mut blind = file.clone();
            for case in &mut blind.cases {
                case.expected = ExpectedState::Missing;
                case.expected_text = None;
                case.extra_outputs.clear();
            }
            let a = file_inputs(file);
            let b = file_inputs(&blind);
            assert_eq!(format!("{:?}", a.tables), format!("{:?}", b.tables));
            assert_eq!(a.functions, b.functions);
            for case in &file.cases {
                let x = format!("{:?}", rust_predict(&case.sql, &a.catalog));
                let y = format!("{:?}", rust_predict(&case.sql, &b.catalog));
                assert_eq!(x, y, "{}", case.id);
            }
        }
    });
}

/// A guess that is wrong must count as incorrect, never as extra coverage, and the guard must
/// refuse it as a new wrong answer.
#[test]
fn a_wrong_guess_is_incorrect_not_coverage() {
    // Two systems built on the public analysis path. Where the sample's first fully labelled scalar
    // column is concerned, the cautious one answers unknown and the guessing one a wrong type;
    // everywhere else both give KumoSQL's answers.
    let (cautious, guessing, target) = on_big_stack(|| {
        let files = sample();
        let refs: Vec<&FixtureFile> = files.iter().collect();
        let honest = rust_run(&refs);
        let target = honest
            .cases
            .iter()
            .find_map(|c| {
                c.columns
                    .iter()
                    .find(|col| {
                        col.outcome == ColumnOutcome::Correct && !col.tags.contains("nested")
                    })
                    .map(|col| (c.id.clone(), col.position, col.expected.clone()))
            })
            .expect("the sample has a correct scalar column");
        let wrong = if target.2 == "STRING" {
            GType::Bytes
        } else {
            GType::String
        };
        let with = |replacement: Option<GType>| {
            let target = target.clone();
            move |_: &FixtureFile,
                  case: &kumosql_googlesql_fixtures::Case,
                  inputs: &bench::FileInputs| {
                let mut p = rust_predict(&case.sql, &inputs.catalog);
                if case.id.0 == target.0 {
                    if let Prediction::Columns(Some(cols)) = &mut p {
                        cols[target.1].1 = replacement.clone();
                    }
                }
                p
            }
        };
        let cautious = bench::run("cautious", &refs, with(None));
        let guessing = bench::run("guessing", &refs, with(Some(wrong)));
        (cautious, guessing, target)
    });
    let (c, g) = (summarize(&cautious).totals, summarize(&guessing).totals);
    // Counting every typed column as coverage would credit the guess; the scorer does not.
    assert_eq!(g.claimed(), c.claimed() + 1, "the guess is a claim");
    assert_eq!(
        g.column(ColumnOutcome::Correct),
        c.column(ColumnOutcome::Correct)
    );
    assert_eq!(
        g.column(ColumnOutcome::Incorrect),
        c.column(ColumnOutcome::Incorrect) + 1
    );
    assert_eq!(
        g.column(ColumnOutcome::Unknown) + 1,
        c.column(ColumnOutcome::Unknown)
    );
    assert_eq!(
        g.query(QueryOutcome::Incorrect),
        c.query(QueryOutcome::Incorrect) + 1
    );
    let guard = report::guard(&guessing, &report::baseline_json(&cautious), str::to_string);
    assert!(!guard.ok());
    assert_eq!(guard.new_incorrect, vec![(target.0.clone(), target.1)]);

    // A partial ARRAY<> label: an array of anything is unverifiable, never correct; a scalar is wrong.
    let partial = Label::Array(None);
    assert_eq!(
        compare(Some(&GType::array(GType::Int64)), &partial),
        TypeVerdict::Unverifiable
    );
    assert!(matches!(
        compare(Some(&GType::Int64), &partial),
        TypeVerdict::Wrong(_)
    ));
}

#[test]
fn a_lost_correct_column_and_a_dropped_case_are_detected() {
    let (honest, declining, target) = on_big_stack(|| {
        let files = sample();
        let refs: Vec<&FixtureFile> = files.iter().collect();
        let honest = rust_run(&refs);
        let target = honest
            .cases
            .iter()
            .find(|c| c.outcome == QueryOutcome::Correct)
            .expect("a correct case")
            .id
            .clone();
        let declining = bench::run("declining", &refs, |_, case, inputs| {
            if case.id.0 == target {
                Prediction::Declined("control".into())
            } else {
                rust_predict(&case.sql, &inputs.catalog)
            }
        });
        (honest, declining, target)
    });
    let baseline = report::baseline_json(&honest);
    let g = report::guard(&declining, &baseline, str::to_string);
    assert!(!g.ok());
    assert!(g.lost_correct.iter().all(|(id, _)| *id == target));
    assert!(!g.lost_correct.is_empty());

    let mut fewer = honest.clone();
    fewer.cases.retain(|c| c.id != target);
    let g = report::guard(&fewer, &baseline, str::to_string);
    assert_eq!(g.missing_cases, vec![target]);
    assert!(report::guard(&honest, &baseline, str::to_string).ok());
}

#[test]
fn comparison_rules() {
    let s = |n: &str, t: GType| StructField::new(n, t);
    let label = Label::read(
        &kumosql_googlesql_fixtures::FixtureType::parse(
            "STRUCT<a INT64, b ARRAY<STRUCT<c DOUBLE>>>",
        )
        .unwrap(),
    )
    .unwrap();
    let right = GType::Struct(vec![
        s("a", GType::Int64),
        s(
            "b",
            GType::array(GType::Struct(vec![s("c", GType::Float64)])),
        ),
    ]);
    assert_eq!(compare(Some(&right), &label), TypeVerdict::Exact);
    // A wrong nested field type is wrong; an unknown one is unknown; a missing field is wrong.
    let nested_wrong = GType::Struct(vec![
        s("a", GType::Int64),
        s(
            "b",
            GType::array(GType::Struct(vec![s("c", GType::Numeric)])),
        ),
    ]);
    assert!(matches!(
        compare(Some(&nested_wrong), &label),
        TypeVerdict::Wrong(_)
    ));
    let nested_unknown = GType::Struct(vec![
        s("a", GType::Int64),
        StructField::maybe(Some("b".into()), None),
    ]);
    assert_eq!(compare(Some(&nested_unknown), &label), TypeVerdict::Unknown);
    let narrow = GType::Struct(vec![s("a", GType::Int64)]);
    assert!(matches!(
        compare(Some(&narrow), &label),
        TypeVerdict::Wrong(_)
    ));
    // Unknown and untyped NULL.
    assert_eq!(compare(None, &label), TypeVerdict::Unknown);
    assert!(matches!(
        compare(Some(&GType::Null), &Label::Scalar(GType::Int64)),
        TypeVerdict::Wrong(_)
    ));
    // FLOAT is FLOAT32 and DOUBLE is FLOAT64 in the compliance printer.
    let float =
        Label::read(&kumosql_googlesql_fixtures::FixtureType::parse("FLOAT").unwrap()).unwrap();
    assert!(matches!(
        compare(Some(&GType::Float64), &float),
        TypeVerdict::Wrong(_)
    ));

    // Names are reported separately and never change the type verdict.
    let renamed = GType::Struct(vec![
        s("A", GType::Int64),
        s(
            "x",
            GType::array(GType::Struct(vec![s("c", GType::Float64)])),
        ),
    ]);
    assert_eq!(compare(Some(&renamed), &label), TypeVerdict::Exact);
    assert_eq!(
        compare_names(Some("col"), Some(&renamed), Some("col"), &label),
        NameVerdict::Mismatch
    );
    assert_eq!(
        compare_names(Some("COL"), Some(&right), Some("col"), &label),
        NameVerdict::CaseOnly
    );
    assert_eq!(
        compare_names(None, Some(&right), None, &label),
        NameVerdict::Match
    );
}

#[test]
fn width_and_position_are_checked() {
    let files = sample();
    let file = files.iter().find(|f| f.stem == "numeric").unwrap();
    let (scored, _) = select(file);
    let item = scored
        .iter()
        .find(|s| s.case.id.0 == "numeric/window_sum_numeric_partition_by")
        .unwrap();
    // Columns are fruit STRING, NUMERIC: swapped positions are wrong, a missing column is wrong.
    let swapped = Prediction::Columns(Some(vec![
        (None, Some(GType::Numeric)),
        (Some("fruit".into()), Some(GType::String)),
    ]));
    let r = bench::score(file, item, &swapped);
    assert_eq!(r.outcome, QueryOutcome::Incorrect);
    assert_eq!(r.letters(), "II");
    let narrow = Prediction::Columns(Some(vec![(Some("fruit".into()), Some(GType::String))]));
    let r = bench::score(file, item, &narrow);
    assert_eq!(
        (r.outcome, r.letters().as_str()),
        (QueryOutcome::Incorrect, "II")
    );
    let right = Prediction::Columns(Some(vec![
        (Some("fruit".into()), Some(GType::String)),
        (None, Some(GType::Numeric)),
    ]));
    let r = bench::score(file, item, &right);
    assert_eq!(
        (r.outcome, r.letters().as_str()),
        (QueryOutcome::Correct, "CC")
    );
    let r = bench::score(file, item, &Prediction::Crashed("x".into()));
    assert_eq!(
        (r.outcome, r.letters().as_str()),
        (QueryOutcome::Failed, "FF")
    );
    let r = bench::score(file, item, &Prediction::Declined("parse error".into()));
    assert_eq!(
        (r.outcome, r.letters().as_str()),
        (QueryOutcome::Unsupported, "SS")
    );
    let r = bench::score(file, item, &Prediction::Columns(None));
    assert_eq!(r.outcome, QueryOutcome::Unsupported);
}

#[test]
fn sqlglot_bridge_scores_the_same_cases_with_exceptions_visible() {
    let files = sample();
    let refs: Vec<&FixtureFile> = files.iter().collect();
    let rust = on_big_stack({
        let files = files.clone();
        move || {
            let refs: Vec<&FixtureFile> = files.iter().collect();
            rust_run(&refs)
        }
    });
    let export = sqlglot::export(&refs, &report::files_digest(&rust));
    let exported: Vec<&str> = export["cases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    let scored: Vec<&str> = rust.cases.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(
        exported, scored,
        "the comparison must use the same eligible inputs"
    );
    // The export carries the catalog and SQL only.
    let text = export.to_string();
    assert!(
        !text.contains("ARRAY<STRUCT<fruit STRING"),
        "an expected header leaked"
    );

    // A synthetic answer file: one right, one unsupported, one crash, the rest missing.
    let first = &rust.cases[0];
    let answers = serde_json::json!({
        "sqlglot_version": sqlglot::SQLGLOT_VERSION,
        "python": "test",
        "cases": {
            first.id.clone(): {"status": "ok", "columns": first.columns.iter().map(|c| serde_json::json!({"name": c.expected_name, "type": if c.partial_label { None } else { Some(bigquery(&c.expected)) }})).collect::<Vec<_>>()},
            rust.cases[1].id.clone(): {"status": "unsupported", "error_class": "ParseError", "error": "x"},
            rust.cases[2].id.clone(): {"status": "failed", "error_class": "KeyError", "error": "y"},
        }
    });
    let mut results = sqlglot::Results::read(&answers.to_string());
    let run = bench::run("sqlglot test", &refs, |_, case, _| results.predict(case));
    assert_eq!(run.cases.len(), rust.cases.len());
    assert_eq!(run.cases[1].outcome, QueryOutcome::Unsupported);
    assert_eq!(run.cases[2].outcome, QueryOutcome::Failed);
    assert!(run.cases[3..]
        .iter()
        .all(|c| c.outcome == QueryOutcome::Failed));
    assert!(run.cases[0]
        .columns
        .iter()
        .all(|c| matches!(c.outcome, ColumnOutcome::Correct | ColumnOutcome::Unknown)));
    assert_eq!(results.exceptions().len(), 2);
}

/// The compliance printer's spelling to BigQuery's, for the synthetic answers above.
fn bigquery(printed: &str) -> String {
    kumosql_googlesql_fixtures::FixtureType::parse(printed)
        .ok()
        .and_then(|t| t.to_bigquery())
        .unwrap_or_else(|| "UNKNOWN".into())
}

// ============================================================================ opt-in runs

#[test]
#[ignore = "needs KUMOSQL_GOOGLESQL_CHECKOUT (a local google/googlesql checkout at the pin)"]
fn full_dev() {
    let run = on_big_stack(|| {
        let files = checkout();
        let dev = files_in(&files, Split::Dev);
        let run = rust_run(&dev);
        check_denominators(&run, &dev);
        run
    });
    println!("{}", report::text(&run, true, true));
    write_out("dev.json", &report::baseline_json(&run));
    let g = report::guard(&run, &read_baseline("dev.json"), str::to_string);
    println!("{}", g.report(true));
    let s = summarize(&run);
    assert_eq!(s.totals.query(QueryOutcome::Failed), 0, "a query crashed");
    for tag in tags::ALL {
        assert!(
            s.by_tag[tag].columns > 0,
            "no development column is tagged {tag}"
        );
    }
    assert!(g.ok(), "{}", g.report(true));
}

/// Held-out: aggregate counts only, with and without the cases that share SQL with a development
/// file and the files split apart from a related development file. Case names are never printed.
#[test]
#[ignore = "needs KUMOSQL_GOOGLESQL_CHECKOUT and KUMOSQL_TYPES_BENCH_HELDOUT=aggregate"]
fn full_heldout() {
    let mode = std::env::var("KUMOSQL_TYPES_BENCH_HELDOUT").unwrap_or_default();
    assert!(
        mode == "aggregate" || mode == "tuned-on-test",
        "set KUMOSQL_TYPES_BENCH_HELDOUT=aggregate to measure the held-out files (see the held-out rules)"
    );
    let (run, variants) = on_big_stack(|| {
        let files = checkout();
        let held = files_in(&files, Split::HeldOut);
        let run = rust_run(&held);
        check_denominators(&run, &held);
        let shared: BTreeSet<String> = shared_sql_held_out(&files, SCHEME)
            .into_keys()
            .map(|id| id.0)
            .collect();
        let related: BTreeSet<String> = related_files_split_apart(&files, SCHEME)
            .into_iter()
            .flat_map(|(a, b)| [a, b])
            .collect();
        let none = std::iter::empty::<&str>;
        let mut variants: BTreeMap<&'static str, Counts> = BTreeMap::new();
        variants.insert("all", summarize(&run).totals);
        variants.insert(
            "without_shared_sql",
            summarize_cases(run.cases.iter().filter(|c| !shared.contains(&c.id)), none()).totals,
        );
        variants.insert(
            "without_shared_sql_or_related_files",
            summarize_cases(
                run.cases.iter().filter(|c| {
                    !shared.contains(&c.id)
                        && !related
                            .iter()
                            .any(|r| r.trim_end_matches(".test") == c.file)
                }),
                none(),
            )
            .totals,
        );
        (run, variants)
    });
    println!(
        "{} on the held-out files (tuned on test, aggregate only)",
        run.system
    );
    for (k, c) in &variants {
        println!(
            "  {k:<38} queries {} columns {} {:?} {:?}",
            c.queries, c.columns, c.query_outcomes, c.column_outcomes
        );
    }
    let s = summarize(&run);
    for (k, c) in &s.by_tag {
        println!(
            "  tag {k:<34} columns {} {:?}",
            c.columns, c.column_outcomes
        );
    }
    println!("  excluded {:?}", s.excluded);
    write_out("heldout.json", &report::heldout_json(&run, &variants));
    let path = baseline_path("heldout.json");
    if path.exists() {
        let g = report::guard(&run, &read_baseline("heldout.json"), report::hidden_key);
        println!("{}", g.report(false));
        assert!(g.ok(), "{}", g.report(false));
    } else {
        println!("no held-out baseline recorded yet");
    }
    assert_eq!(s.totals.query(QueryOutcome::Failed), 0, "a query crashed");
}

#[test]
#[ignore = "needs KUMOSQL_GOOGLESQL_CHECKOUT and KUMOSQL_TYPES_BENCH_OUT"]
fn sqlglot_export() {
    assert!(
        std::env::var("KUMOSQL_TYPES_BENCH_OUT").is_ok(),
        "set KUMOSQL_TYPES_BENCH_OUT"
    );
    let files = checkout();
    let dev = files_in(&files, Split::Dev);
    let run = bench::run("export", &dev, |_, _, _| Prediction::Missing);
    let export = sqlglot::export(&dev, &report::files_digest(&run));
    println!(
        "{} cases exported",
        export["cases"].as_array().unwrap().len()
    );
    write_out("sqlglot-inputs.json", &export);
}

#[test]
#[ignore = "needs KUMOSQL_GOOGLESQL_CHECKOUT and KUMOSQL_TYPES_SQLGLOT_RESULTS"]
fn sqlglot_score() {
    let results_path = std::env::var("KUMOSQL_TYPES_SQLGLOT_RESULTS")
        .expect("set KUMOSQL_TYPES_SQLGLOT_RESULTS to the output of sqlglot_types.py");
    let text = std::fs::read_to_string(&results_path).expect("read sqlglot results");
    let (rust, glot, unmapped, exceptions, version) = on_big_stack(move || {
        let files = checkout();
        let dev = files_in(&files, Split::Dev);
        let rust = rust_run(&dev);
        let mut results = sqlglot::Results::read(&text);
        assert_eq!(
            results.version,
            sqlglot::SQLGLOT_VERSION,
            "not the pinned SQLGlot"
        );
        let glot = bench::run(
            &format!("sqlglot {} (python {})", results.version, results.python),
            &dev,
            |_, case, _| results.predict(case),
        );
        check_denominators(&glot, &dev);
        let exceptions = results.exceptions();
        (rust, glot, results.unmapped, exceptions, results.version)
    });
    println!("{}", report::text(&glot, false, false));
    println!("SQLGlot exceptions by status and class: {exceptions:#?}");
    println!("SQLGlot type texts not read (scored unknown): {unmapped:#?}");
    let comparison = compare_systems(&rust, &glot);
    println!(
        "{}",
        serde_json::to_string_pretty(&comparison["agreement"]).unwrap()
    );
    let mut json = report::baseline_json(&glot);
    let obj = json.as_object_mut().unwrap();
    obj.remove("incorrect");
    obj.remove("files");
    obj.insert("sqlglot_version".into(), Json::from(version));
    obj.insert(
        "exceptions".into(),
        serde_json::to_value(&exceptions).unwrap(),
    );
    obj.insert(
        "unmapped_type_texts".into(),
        serde_json::to_value(&unmapped).unwrap(),
    );
    obj.insert(
        "comparison_with_kumosql".into(),
        serde_json::json!({
            "agreement": comparison["agreement"],
            "disagreements_by_kind": comparison["by_kind"],
        }),
    );
    write_out("sqlglot-dev.json", &json);
    write_out("sqlglot-disagreements.json", &comparison["disagreements"]);
    let recorded = baseline_path("sqlglot-dev.json");
    if recorded.exists() {
        let g = report::guard(&glot, &read_baseline("sqlglot-dev.json"), str::to_string);
        println!("{}", g.report(true));
        assert!(
            g.ok() && g.improved == 0 && g.other_changes == 0,
            "the pinned SQLGlot run differs from the recorded one"
        );
    }
}

/// Per-column agreement between two runs over the same cases, and the columns where both claimed
/// a type and they differ, settled by the fixture label.
fn compare_systems(a: &Run, b: &Run) -> Json {
    let mut matrix: BTreeMap<String, usize> = BTreeMap::new();
    let mut disagreements = Vec::new();
    let b_cases: BTreeMap<&str, &bench::CaseResult> =
        b.cases.iter().map(|c| (c.id.as_str(), c)).collect();
    for ca in &a.cases {
        let cb = b_cases[ca.id.as_str()];
        for (x, y) in ca.columns.iter().zip(&cb.columns) {
            *matrix
                .entry(format!(
                    "kumosql {} / sqlglot {}",
                    x.outcome.letter(),
                    y.outcome.letter()
                ))
                .or_default() += 1;
            // Both claimed a type and the verdicts differ, or both are wrong in different ways.
            // Field-name differences alone are name mismatches, not type disagreements.
            let both_claimed = x.outcome.claimed() && y.outcome.claimed();
            let both_wrong = x.outcome == ColumnOutcome::Incorrect
                && y.outcome == ColumnOutcome::Incorrect
                && x.predicted != y.predicted;
            if both_claimed && (x.outcome != y.outcome || both_wrong) {
                let settled = match (x.outcome, y.outcome) {
                    (ColumnOutcome::Correct, _) => "kumosql matches the fixture",
                    (_, ColumnOutcome::Correct) => "sqlglot matches the fixture",
                    _ => "neither matches the fixture",
                };
                disagreements.push(serde_json::json!({
                    "id": ca.id, "position": x.position, "fixture": x.expected,
                    "kumosql": x.predicted, "kumosql_detail": x.detail.as_ref().or(ca.detail.as_ref()),
                    "sqlglot": y.predicted, "sqlglot_detail": y.detail.as_ref().or(cb.detail.as_ref()),
                    "settled": settled,
                }));
            }
        }
    }
    let mut by_settlement: BTreeMap<String, usize> = BTreeMap::new();
    // Grouped by fixture type, each answer (or its width detail) and settlement, with a count and
    // the first case as an example.
    let mut by_kind: BTreeMap<String, (usize, String)> = BTreeMap::new();
    for d in &disagreements {
        *by_settlement
            .entry(d["settled"].as_str().unwrap().to_string())
            .or_default() += 1;
        let answer = |k: &str| match d[k].as_str() {
            Some(t) => t.to_string(),
            None => format!(
                "({})",
                d[format!("{k}_detail")].as_str().unwrap_or("no type")
            ),
        };
        let key = format!(
            "fixture {} | kumosql {} | sqlglot {} | {}",
            d["fixture"].as_str().unwrap_or("?"),
            answer("kumosql"),
            answer("sqlglot"),
            d["settled"].as_str().unwrap_or("?")
        );
        let entry = by_kind
            .entry(key)
            .or_insert((0, d["id"].as_str().unwrap_or("").to_string()));
        entry.0 += 1;
    }
    let by_kind: BTreeMap<String, Json> = by_kind
        .into_iter()
        .map(|(k, (n, example))| (k, serde_json::json!({ "columns": n, "example": example })))
        .collect();
    serde_json::json!({
        "agreement": { "matrix": matrix, "disagreements_by_settlement": by_settlement },
        "by_kind": by_kind,
        "disagreements": disagreements,
    })
}

/// Replays named cases with every input and verdict. Development cases only, unless
/// `KUMOSQL_TYPES_BENCH_HELDOUT=tuned-on-test` explicitly opts into individual held-out cases.
#[test]
#[ignore = "needs KUMOSQL_TYPES_BENCH_CASES (and KUMOSQL_GOOGLESQL_CHECKOUT outside the sample)"]
fn replay() {
    let wanted: Vec<String> = std::env::var("KUMOSQL_TYPES_BENCH_CASES")
        .expect("set KUMOSQL_TYPES_BENCH_CASES to comma-separated case IDs")
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let tuned = std::env::var("KUMOSQL_TYPES_BENCH_HELDOUT").as_deref() == Ok("tuned-on-test");
    // Refuse a held-out ID by its file stem before anything is read or printed.
    for id in &wanted {
        let stem = id.split('/').next().unwrap_or_default();
        assert!(
            tuned || SCHEME.assign(stem) == Split::Dev,
            "{id} is held out. Set KUMOSQL_TYPES_BENCH_HELDOUT=tuned-on-test and record the look."
        );
    }
    on_big_stack(move || {
        let files = if std::env::var("KUMOSQL_GOOGLESQL_CHECKOUT").is_ok() {
            checkout()
        } else {
            sample()
        };
        let mut found = 0;
        for file in &files {
            let split = SCHEME.assign(&file.stem);
            let (scored, excluded) = select(file);
            let inputs = file_inputs(file);
            for id in &wanted {
                let Some(case) = file.cases.iter().find(|c| &c.id.0 == id) else {
                    continue;
                };
                found += 1;
                println!(
                    "== {id} ({}, split {}, family {})",
                    file.name,
                    split.as_str(),
                    bench::family(&file.stem)
                );
                println!("{}", case.sql);
                if let Some(e) = excluded.iter().find(|e| &e.id == id) {
                    println!("-- excluded: {}", e.reason);
                    continue;
                }
                println!("-- catalog:");
                for t in &inputs.tables {
                    let cols: Vec<String> = t
                        .columns
                        .iter()
                        .map(|(c, ty)| {
                            format!(
                                "{c} {}",
                                ty.as_ref().map(GType::to_sql_string).unwrap_or("?".into())
                            )
                        })
                        .collect();
                    println!("   {}({})", t.name, cols.join(", "));
                }
                for (t, why) in &inputs.skipped_tables {
                    println!("   {t}: left out ({why})");
                }
                for f in &inputs.functions {
                    println!("   {}", f.replace('\n', " "));
                }
                let item = scored.iter().find(|s| &s.case.id.0 == id).unwrap();
                let prediction = rust_predict(&case.sql, &inputs.catalog);
                println!("-- prediction: {prediction:?}");
                let r = bench::score(file, item, &prediction);
                println!(
                    "-- {} {}",
                    r.outcome.as_str(),
                    r.detail.as_deref().unwrap_or("")
                );
                for c in &r.columns {
                    println!(
                        "   #{} expected {:?} {} | predicted {:?} {} | {} names {} tags {:?} {}",
                        c.position,
                        c.expected_name,
                        c.expected,
                        c.predicted_name,
                        c.predicted.as_deref().unwrap_or("?"),
                        c.outcome.as_str(),
                        c.name.as_str(),
                        c.tags,
                        c.detail.as_deref().unwrap_or("")
                    );
                }
            }
        }
        assert_eq!(found, wanted.len(), "some case IDs were not found");
    });
}
