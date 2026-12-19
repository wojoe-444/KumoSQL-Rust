//! Replay by ID, split filters, bounded runs and resuming from a record log.

use std::collections::BTreeSet;

use kumosql_regression_bench::report::Split;
use kumosql_regression_bench::{log, run, run_streaming, Inputs, Ledger, Selection};

const IDS: [&str; 5] = [
    "dataform:wintermi-movielens/definitions/TRANSFORM/movies.sqlx",
    "bigquery_sql:basedosdados/br_ana_reservatorios_sin.sql",
    "engine:sqlite-slt/select1.test:94",
    "bq_edge:qualify-05",
    "bq_udf:bigquery-utils/getbit#1",
];

fn ids(list: &[&str]) -> Option<BTreeSet<String>> {
    Some(list.iter().map(|s| s.to_string()).collect())
}

#[test]
fn replaying_an_id_runs_only_that_case_and_reproduces_its_records() {
    let ledger = Ledger::load().unwrap();
    let inputs = Inputs::offline_sample();
    let all = run(
        &inputs,
        &Selection {
            ids: ids(&IDS),
            ..Selection::default()
        },
        &ledger,
    )
    .unwrap();
    let cases: BTreeSet<&str> = all.records.iter().map(|r| r.case.as_str()).collect();
    assert_eq!(cases, IDS.iter().copied().collect());
    for id in IDS {
        let one = run(
            &inputs,
            &Selection {
                ids: ids(&[id]),
                ..Selection::default()
            },
            &ledger,
        )
        .unwrap();
        let expected: Vec<_> = all.records.iter().filter(|r| r.case == id).collect();
        assert_eq!(one.records.iter().collect::<Vec<_>>(), expected, "{id}");
    }
    // The adjudicated failure replays with its ledger entry.
    assert!(all
        .records
        .iter()
        .any(|r| r.case == "bq_edge:qualify-05" && r.adjudication.as_deref() == Some("ADJ-001")));
}

#[test]
fn split_filters_and_bounds_select_cases() {
    let ledger = Ledger::load().unwrap();
    let mut inputs = Inputs::offline_sample();
    inputs.slt_max_queries = Some(20);
    let only_engine = |selection: Selection| {
        run(
            &inputs,
            &Selection {
                families: [kumosql_regression_bench::Family::Engine].into(),
                ..selection
            },
            &ledger,
        )
        .unwrap()
    };
    let dev = only_engine(Selection {
        dev_only: true,
        ..Selection::default()
    });
    let held = only_engine(Selection {
        held_out_only: true,
        ..Selection::default()
    });
    assert!(dev.records.iter().all(|r| r.split == Split::Dev));
    assert!(held.records.iter().all(|r| r.split == Split::HeldOut));
    let cases = |r: &kumosql_regression_bench::Report| {
        r.records
            .iter()
            .map(|r| r.case.clone())
            .collect::<BTreeSet<_>>()
            .len()
    };
    assert_eq!(cases(&dev) + cases(&held), 20);
    let bounded = only_engine(Selection {
        max_cases: Some(3),
        ..Selection::default()
    });
    assert_eq!(cases(&bounded), 3);
}

#[test]
fn an_interrupted_run_resumes_from_its_log() {
    let ledger = Ledger::load().unwrap();
    let mut inputs = Inputs::empty();
    inputs.edge_case_files = Inputs::offline_sample().edge_case_files;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("run.jsonl");

    // First run stops after 5 cases.
    let first = Selection {
        max_cases: Some(5),
        ..Selection::default()
    };
    run_streaming(&inputs, &first, &ledger, &mut |records| {
        log::append(&path, &records).unwrap()
    })
    .unwrap();
    // A torn fifth line leaves four complete cases.
    let len = std::fs::metadata(&path).unwrap().len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .and_then(|f| f.set_len(len - 10))
        .unwrap();
    let partial = log::read(&path).unwrap();
    assert_eq!(log::done(&partial).len(), 4);

    // The second run skips them, appends to the same log and finishes.
    let second = Selection {
        skip: log::done(&partial),
        ..Selection::default()
    };
    run_streaming(&inputs, &second, &ledger, &mut |records| {
        log::append(&path, &records).unwrap()
    })
    .unwrap();
    let resumed = log::read(&path).unwrap();
    let full = run(&inputs, &Selection::default(), &ledger).unwrap();
    assert_eq!(resumed.counts(), full.counts());
    assert_eq!(log::done(&resumed), log::done(&full));
}

#[test]
fn log_commits_whole_cases_and_omits_free_form_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log.jsonl");
    let mut records = run(
        &Inputs::offline_sample(),
        &Selection {
            ids: ids(&["bq_edge:field"]),
            ..Selection::default()
        },
        &Ledger::load().unwrap(),
    )
    .unwrap()
    .records;
    assert!(records.len() > 1);
    records[0].detail = "private string from an evaluator error".into();
    log::append(&path, &records).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("private string"));
    assert_eq!(text.lines().count(), 1);
    // Interruption exactly between complete check objects, and just before the commit newline.
    for cut in [text.find("},{").unwrap() + 1, text.len() - 1] {
        std::fs::write(&path, &text[..cut]).unwrap();
        assert!(log::read(&path).unwrap().records.is_empty());
        log::append(&path, &records).unwrap();
        assert_eq!(log::read(&path).unwrap().records.len(), records.len());
    }
    std::fs::write(&path, "bad completed line\n").unwrap();
    assert!(log::read(&path).is_err());
}
