//! Offline regression check: re-read the committed recording of the pinned GoogleSQL analyzer,
//! recompute KumoSQL's facts and require the triaged disagreements, the controls and the
//! committed RESULTS.md to be unchanged. Starts no process and uses no network.

use googlesql_analyzer_comparison::{corpus, offline_report, report, RECORDING};

#[test]
fn recording_and_timings_have_distinct_paths() {
    use googlesql_analyzer_comparison::timing_path;
    use std::path::Path;
    assert_eq!(
        timing_path(Path::new(RECORDING)),
        Path::new("recorded/timing-2026.12.2.json")
    );
    assert_eq!(
        timing_path(Path::new("scratch.json")),
        Path::new("scratch.json.timing.json")
    );
}

#[test]
fn reject_stale_flags_and_missing_secondary_cases() {
    use googlesql_analyzer_comparison::{compare, corpus_hashes, record::Recording};
    let mut rec: Recording =
        serde_json::from_str(include_str!("../recorded/googlesql-2026.12.2.json")).unwrap();
    rec.profiles.get_mut("bigquery").unwrap().flags.clear();
    rec.profiles.get_mut("maximum").unwrap().cases.pop_first();
    let triage = serde_json::from_str(include_str!("../triage.json")).unwrap();
    let report = compare::compare(
        &corpus::load_pin(),
        &corpus::load_catalog(),
        &corpus::load_cases(),
        &rec,
        &triage,
        corpus_hashes(),
    );
    assert!(report
        .problems
        .iter()
        .any(|p| p.contains("bigquery: analyzer flags")));
    assert!(report
        .problems
        .iter()
        .any(|p| p.contains("maximum: recorded case IDs")));
}

#[test]
fn recording_matches_triage_and_results() {
    let root = corpus::root();
    let (rep, timing) = offline_report(&root.join(RECORDING)).expect("offline report");
    assert!(rep.ok(), "problems: {:#?}", rep.problems);
    assert_eq!(rep.cases.len(), corpus::load_cases().len());

    let committed = std::fs::read_to_string(root.join("report/RESULTS.md"))
        .expect("report/RESULTS.md")
        .replace("\r\n", "\n");
    let fresh = report::markdown(&rep, timing.as_ref());
    assert!(
        committed == fresh,
        "report/RESULTS.md is stale: run `cargo run -- compare` and review the diff"
    );
}

#[test]
fn controls_behave() {
    let root = corpus::root();
    let (rep, _) = offline_report(&root.join(RECORDING)).expect("offline report");
    let case = |id: &str| rep.cases.iter().find(|c| c.id == id).expect(id);
    let config = case("control/config_int32_cast");
    assert_eq!(config.profile_verdicts["bigquery"], "rejected");
    assert_eq!(config.profile_verdicts["maximum"], "accepted");
    let planted = rep
        .disagreements
        .iter()
        .find(|d| d.case == "control/planted_catalog_skew")
        .expect("planted disagreement");
    assert_eq!(planted.stage, "output_types");
    assert_eq!(planted.class.as_deref(), Some("planted_control"));
}
