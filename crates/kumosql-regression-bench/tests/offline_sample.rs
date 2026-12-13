//! The offline sample: every family, no network, no credentials, no warehouse. The counts must equal
//! `fixtures/baseline.json`, every failure must be in the adjudication ledger, and every ledger entry
//! must still match a record.
//!
//! ```text
//! cargo test -p kumosql-regression-bench --test offline_sample -- --nocapture
//! ```

use std::collections::BTreeMap;
use std::sync::OnceLock;

use kumosql_regression_bench::manifest::fixtures_dir;
use kumosql_regression_bench::report::{Evidence, Family, Split};
use kumosql_regression_bench::{run, Inputs, Ledger, Report, Selection};
use serde_json::Value;

/// One run shared by the tests of this file.
fn sample() -> &'static (Report, Ledger) {
    static SAMPLE: OnceLock<(Report, Ledger)> = OnceLock::new();
    SAMPLE.get_or_init(|| {
        let ledger = Ledger::load().unwrap();
        let report = run(&Inputs::offline_sample(), &Selection::default(), &ledger).unwrap();
        (report, ledger)
    })
}

#[test]
fn the_offline_sample_matches_its_baseline_and_ledger() {
    let (report, ledger) = sample();
    println!("{}", report.summary_text());

    let failures = report.unadjudicated_failures();
    assert!(
        failures.is_empty(),
        "failures not in fixtures/adjudications.json: {:#?}",
        failures
            .iter()
            .map(|r| format!("{} [{}] {}", r.case, r.check, r.outcome.name()))
            .collect::<Vec<_>>()
    );
    let stale = ledger.stale(&report.records);
    assert!(
        stale.is_empty(),
        "ledger entries that match nothing: {stale:?}"
    );

    let baseline: Value = serde_json::from_str(
        &std::fs::read_to_string(fixtures_dir().join("baseline.json")).unwrap(),
    )
    .unwrap();
    let counts = serde_json::to_value(report.counts()).unwrap();
    let cases = serde_json::to_value(report.case_counts()).unwrap();
    assert_eq!(
        cases, baseline["cases"],
        "case counts changed; review, then rerun the bench example with --bless"
    );
    assert_eq!(
        counts, baseline["counts"],
        "counts changed; review, then rerun the bench example with --bless"
    );
}

#[test]
fn each_family_is_present_with_a_held_out_part_and_labelled_evidence() {
    let (report, _) = sample();
    let mut seen: BTreeMap<(Family, Split), usize> = BTreeMap::new();
    let mut case_split: BTreeMap<&str, Split> = BTreeMap::new();
    for r in &report.records {
        *seen.entry((r.family, r.split)).or_default() += 1;
        // A case is wholly on one side.
        assert_eq!(
            *case_split.entry(&r.case).or_insert(r.split),
            r.split,
            "{}",
            r.case
        );
        // Executed families say so; structural families never claim execution.
        match (r.family, r.evidence) {
            (Family::Dataform | Family::BigquerySql, Evidence::Executed) => {
                panic!("{} claims execution", r.case)
            }
            (Family::Engine | Family::BqEdge | Family::BqUdf, _)
                if r.check.starts_with("rewrite") =>
            {
                assert_eq!(r.evidence, Evidence::Executed, "{}", r.case)
            }
            (_, _) if r.check == "rewrite" => assert_eq!(r.evidence, Evidence::Proof, "{}", r.case),
            _ => {}
        }
        // Details never carry SQL or data from the case.
        assert!(r.detail.len() <= 200, "{}: {}", r.case, r.detail);
    }
    for family in Family::ALL {
        assert!(seen.contains_key(&(family, Split::Dev)), "{family:?} dev");
    }
    // Held-out cases are counted apart, not dropped.
    assert!(seen.keys().any(|(_, s)| *s == Split::HeldOut));
}

#[test]
fn group_splits_keep_related_cases_together() {
    let (report, _) = sample();
    let mut by_group: BTreeMap<String, Split> = BTreeMap::new();
    for r in &report.records {
        let group = match r.family {
            Family::Dataform => r.case.split('/').next().unwrap().to_string(),
            Family::BqUdf => r.case.split('#').next().unwrap().to_string(),
            _ => r.case.clone(),
        };
        assert_eq!(
            *by_group.entry(group.clone()).or_insert(r.split),
            r.split,
            "{group}"
        );
    }
}
