//! Offline regression check: re-read the committed recording of the pinned GoogleSQL analyzer,
//! recompute KumoSQL's facts and require the triaged disagreements, the controls and the
//! committed RESULTS.md to be unchanged. Starts no process and uses no network.

use googlesql_analyzer_comparison::{corpus, offline_report, report, RECORDING};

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
