//! Idempotence of every rule and of the canonical pipeline, synthetic-data evidence (executed by
//! `kumosql-eval`) and the anonymized evidence summary.

use indexmap::IndexMap;
use kumosql_prover::SyntheticSchema;
use kumosql_rewrite::{
    apply_rule, apply_rules, attach_synthetic_check, available_rules, canonical_rule_order,
    check_idempotence, summarize_evidence, verify_rewrite, EvidenceSource, PipelineResult,
    RewriteResult, SyntheticCheckOptions, Verification, VerificationCheck, VerificationStatus,
    DEFAULT_SEEDS, SYNTHETIC_KIND,
};
use serde_json::json;

const CORPUS: &[(&str, &str)] = &[
    ("nested_join", "SELECT a.id FROM (SELECT id FROM (SELECT id FROM `p.d.t`) AS x) AS a JOIN (SELECT id FROM `p.d.u`) AS b ON a.id = b.id"),
    ("chained_ctes", "WITH a AS (SELECT id FROM `p.d.t`), b AS (SELECT id FROM a), c AS (SELECT id FROM b) SELECT * FROM c"),
    ("duplicate_ctes", "WITH a AS (SELECT 1 AS x), b AS (SELECT 1 AS x) SELECT * FROM a JOIN b USING (x)"),
    ("unused_cte", "WITH a AS (SELECT 1 AS x), unused AS (SELECT 2 AS y) SELECT * FROM a"),
    ("parens_and_trivial", "SELECT ((id)) FROM `p.d.t` WHERE (TRUE AND ((id > 1)) AND (FALSE OR id < 9))"),
    ("comments", "-- leading\nSELECT a.id /* inline */ FROM (SELECT id FROM `p.d.t`) AS a -- trailing\n"),
    ("block_comment", "/* header */\nSELECT (1) AS x FROM `p.d.t`\n"),
    ("multi_statement", "SELECT * FROM (SELECT 1 AS a) AS s;\n\nSELECT 2 AS b FROM `p.d.t` WHERE TRUE;\n"),
    ("multi_no_trailing", "SELECT * FROM (SELECT 1 AS a) AS s; SELECT 2"),
    ("nested_scopes", "WITH a AS (WITH inner_cte AS (SELECT 1 AS x) SELECT x FROM inner_cte) SELECT * FROM a"),
    ("delete", "DELETE FROM `p.d.t` WHERE TRUE AND id IN (SELECT id FROM (SELECT id FROM `p.d.u`) AS s)"),
    ("merge", "MERGE `p.d.t` AS t USING (SELECT id FROM `p.d.u`) AS s ON t.id = s.id WHEN MATCHED THEN DELETE"),
    ("bigquery_only", "SELECT * FROM `p.d.t` FOR SYSTEM_TIME AS OF TIMESTAMP '2024-01-01' WHERE TRUE"),
    ("distinct", "SELECT DISTINCT a, b FROM `p.d.t` GROUP BY a, b"),
    ("sqlx", "config { type: \"table\" }\nSELECT a.id FROM (SELECT id FROM ${ref(\"t\")}) AS a WHERE TRUE\n"),
    ("script", "DECLARE n INT64 DEFAULT 1;\nIF n > 0 THEN\n  SELECT id FROM (SELECT id FROM `p.d.t`) AS s WHERE 1 = 1;\nEND IF;\n"),
    ("empty", ""),
];

#[test]
fn every_rule_is_idempotent_on_the_corpus() {
    for rule in available_rules() {
        for (case, sql) in CORPUS {
            let once = apply_rule(&rule, sql).unwrap();
            let twice = apply_rule(&rule, &once.sql).unwrap();
            assert_eq!(twice.sql, once.sql, "{rule} on {case}");
            assert_eq!(twice.changes, 0, "{rule} on {case}");
            if once.rule_success {
                assert_eq!(
                    twice.verification.status,
                    VerificationStatus::Unchanged,
                    "{rule} on {case}"
                );
            } else {
                // a rule that cannot finish fails the same way again rather than changing anything
                assert!(!twice.rule_success, "{rule} on {case}");
                assert_eq!(twice.verification.status, VerificationStatus::Failed);
            }
        }
    }
}

#[test]
fn canonical_order_runs_every_rule_with_formatting_last() {
    let order = canonical_rule_order();
    let mut expected: Vec<String> = available_rules()
        .into_iter()
        .filter(|r| r != "lift_subqueries")
        .collect();
    expected.sort();
    let mut got = order.clone();
    got.sort();
    assert_eq!(got, expected);
    assert_eq!(order.last().map(String::as_str), Some("format_sql"));
    let at = |n: &str| order.iter().position(|x| x == n).unwrap();
    assert!(at("inline_single_use_ctes") > at("deduplicate_ctes"));
    assert!(at("inline_single_use_ctes") > at("remove_unused_ctes"));
}

#[test]
fn full_pipeline_in_canonical_order_is_idempotent() {
    let order = canonical_rule_order();
    for (case, sql) in CORPUS {
        let first = apply_rules(&order, sql).unwrap();
        let second = apply_rules(&order, &first.sql).unwrap();
        assert_eq!(second.sql, first.sql, "{case}");
        if first.steps.iter().all(|s| s.rule_success) {
            assert_eq!(
                second.verification.status,
                VerificationStatus::Unchanged,
                "{case}"
            );
        }
    }
}

#[test]
fn lift_then_inline_is_not_a_fixed_point() {
    let sql = "SELECT * FROM (SELECT 1 AS x) AS a";
    let names = ["lift_subqueries", "inline_single_use_ctes"];
    let first = apply_rules(&names, sql).unwrap();
    let second = apply_rules(&names, &first.sql).unwrap();
    assert!(second.steps.iter().map(|s| s.changes).sum::<usize>() > 0);
}

#[test]
fn check_idempotence_passes_for_the_canonical_pipeline() {
    let check = check_idempotence(
        &canonical_rule_order(),
        "SELECT a FROM (SELECT a FROM t) AS s WHERE TRUE",
    )
    .unwrap();
    assert!(check.idempotent, "{check:?}");
    assert_eq!(check.to_json()["outcome"], json!("passed"));
}

#[test]
fn check_idempotence_reports_the_rules_that_keep_changing() {
    let check = check_idempotence(
        &["lift_subqueries", "inline_single_use_ctes"],
        "SELECT a FROM (SELECT a FROM t) AS s",
    )
    .unwrap();
    assert!(!check.idempotent);
    let mut changed = check.rules_that_changed.clone();
    changed.sort();
    assert_eq!(changed, ["inline_single_use_ctes", "lift_subqueries"]);
    assert_eq!(check.to_json()["outcome"], json!("failed"));
}

// --- synthetic-data evidence ---------------------------------------------------

fn schema() -> SyntheticSchema {
    let mut s = SyntheticSchema::new();
    let columns: IndexMap<String, String> =
        [("id", "INT64"), ("amount", "INT64"), ("status", "STRING")]
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect();
    s.insert("p.d.orders".into(), columns);
    s
}

fn synthetic(v: &Verification) -> &VerificationCheck {
    v.checks
        .iter()
        .find(|c| c.kind == SYNTHETIC_KIND)
        .expect("a synthetic check")
}

fn result(before: &str, after: &str) -> RewriteResult {
    RewriteResult {
        rule: "test_rule".into(),
        input_sql: before.into(),
        sql: after.into(),
        changes: 1,
        diagnostics: Vec::new(),
        verification: verify_rewrite(before, after, None),
        rule_success: true,
    }
}

fn options() -> SyntheticCheckOptions {
    SyntheticCheckOptions::default()
}

#[test]
fn agreement_is_recorded_but_never_trusts_an_unproven_result() {
    // equivalent for these values, but the prover cannot show it (an opaque function)
    let before = "SELECT id FROM `p.d.orders` WHERE amount > 2";
    let after = "SELECT id FROM `p.d.orders` WHERE NOT (amount <= 2)";
    let mut base = result(before, after);
    base.verification = Verification::new(VerificationStatus::Unproven, "not proven");
    let attached = attach_synthetic_check(&base, &schema(), &options()).unwrap();
    let check = synthetic(&attached.verification);
    assert_eq!(check.outcome, "passed", "{check:?}");
    assert!(check.detail.contains("not proof"));
    assert_eq!(attached.verification.status, VerificationStatus::Unproven);
    assert!(!attached.verification.trusted() && !attached.success());
    assert_eq!(check.evidence["seeds"], json!(DEFAULT_SEEDS));
    assert_eq!(check.evidence["seeds_checked"], json!(DEFAULT_SEEDS));
    assert_eq!(check.evidence["failing_seed"], serde_json::Value::Null);
    assert!(check.evidence["engine"]
        .as_str()
        .unwrap()
        .starts_with("kumosql-eval"));
}

#[test]
fn agreement_leaves_a_proven_result_proven() {
    let base = result(
        "SELECT id FROM `p.d.orders` WHERE 1 = 1",
        "SELECT id FROM `p.d.orders`",
    );
    assert_eq!(base.verification.status, VerificationStatus::Proven);
    let attached = attach_synthetic_check(&base, &schema(), &options()).unwrap();
    assert_eq!(synthetic(&attached.verification).outcome, "passed");
    assert_eq!(attached.verification.status, VerificationStatus::Proven);
    assert!(attached.verification.trusted());
}

#[test]
fn disagreement_fails_the_check_and_demotes_without_query_text() {
    let before = "SELECT id, status FROM `p.d.orders` WHERE amount > 2";
    let after = "SELECT id, status FROM `p.d.orders` WHERE amount > 3";
    let attached = attach_synthetic_check(&result(before, after), &schema(), &options()).unwrap();
    let check = synthetic(&attached.verification);
    assert_eq!(check.outcome, "failed");
    assert_eq!(attached.verification.status, VerificationStatus::Unproven);
    let seed = check.evidence["failing_seed"].as_u64().unwrap();
    assert!(check.detail.contains(&format!("seed {seed}")));
    assert!(check.evidence["rows_only_in_original"].as_u64().unwrap() > 0);
    let blob = serde_json::to_string(&check.to_json()).unwrap();
    for fragment in ["SELECT", "amount", "p.d.orders", "WHERE"] {
        assert!(!blob.contains(fragment), "{fragment} leaked: {blob}");
    }
    let summary = summarize_evidence([&attached], 1).unwrap();
    assert_eq!(summary.synthetic_agreed, 0);
}

#[test]
fn disagreement_demotes_a_proven_result() {
    let mut forced = result(
        "SELECT id FROM `p.d.orders` WHERE amount > 2",
        "SELECT id FROM `p.d.orders` WHERE amount > 3",
    );
    // A hand-built label is not trusted until a caller attaches its own permitted admission.
    forced.verification = Verification::new(VerificationStatus::Proven, "forced");
    assert!(!forced.verification.trusted());
    forced.verification = forced
        .verification
        .with_admission(kumosql_rewrite::Admission::permit(
            kumosql_rewrite::AdmissionReason::new(kumosql_rewrite::AdmissionCode::Proven, "forced"),
        ));
    assert!(forced.verification.trusted());
    let attached = attach_synthetic_check(&forced, &schema(), &options()).unwrap();
    assert_eq!(synthetic(&attached.verification).outcome, "failed");
    assert_eq!(attached.verification.status, VerificationStatus::Unproven);
    assert!(!attached.success());
}

#[test]
fn a_query_the_evaluator_cannot_decide_is_not_run_and_changes_nothing() {
    // RAND() makes the result depend on more than the data
    let mut base = result(
        "SELECT id FROM `p.d.orders` WHERE RAND() < 0.5",
        "SELECT id FROM `p.d.orders` WHERE RAND() < 0.5 AND TRUE",
    );
    base.verification = Verification::new(VerificationStatus::Unproven, "not proven");
    let attached = attach_synthetic_check(&base, &schema(), &options()).unwrap();
    let check = synthetic(&attached.verification);
    assert!(
        matches!(check.outcome.as_str(), "not_run" | "inconclusive"),
        "{check:?}"
    );
    assert_eq!(attached.verification.status, VerificationStatus::Unproven);
    assert_eq!(
        summarize_evidence([&attached], 1).unwrap().synthetic_agreed,
        0
    );
}

#[test]
fn seeds_are_recorded_and_the_check_is_reproducible() {
    let base = result(
        "SELECT id FROM `p.d.orders` WHERE amount > 2",
        "SELECT id FROM `p.d.orders` WHERE amount > 3",
    );
    let opts = options().with_seeds([3, 5, 9]);
    let first = attach_synthetic_check(&base, &schema(), &opts).unwrap();
    let second = attach_synthetic_check(&base, &schema(), &opts).unwrap();
    assert_eq!(
        synthetic(&first.verification),
        synthetic(&second.verification)
    );
    assert_eq!(
        synthetic(&first.verification).evidence["seeds"],
        json!([3, 5, 9])
    );
}

#[test]
fn reattaching_replaces_the_earlier_synthetic_check() {
    let base = result(
        "SELECT id FROM `p.d.orders` WHERE 1 = 1",
        "SELECT id FROM `p.d.orders`",
    );
    let once = attach_synthetic_check(&base, &schema(), &options()).unwrap();
    let twice = attach_synthetic_check(&once, &schema(), &options().with_seeds([1])).unwrap();
    let synthetic_checks: Vec<_> = twice
        .verification
        .checks
        .iter()
        .filter(|c| c.kind == SYNTHETIC_KIND)
        .collect();
    assert_eq!(synthetic_checks.len(), 1);
    assert_eq!(synthetic_checks[0].evidence["seeds"], json!([1]));
}

#[test]
fn unchanged_failed_and_unusable_inputs_are_not_run() {
    let same =
        attach_synthetic_check(&result("SELECT 1", "SELECT 1"), &schema(), &options()).unwrap();
    assert_eq!(synthetic(&same.verification).outcome, "not_run");
    assert_eq!(same.verification.status, VerificationStatus::Unchanged);

    let mut failed = result("SELECT 1 AS x", "SELECT 2 AS x");
    failed.rule_success = false;
    let attached = attach_synthetic_check(&failed, &schema(), &options()).unwrap();
    assert_eq!(synthetic(&attached.verification).outcome, "not_run");

    let missing = result(
        "SELECT id FROM `p.d.missing` WHERE 1 = 1",
        "SELECT id FROM `p.d.missing`",
    );
    let attached = attach_synthetic_check(&missing, &schema(), &options()).unwrap();
    let check = synthetic(&attached.verification);
    assert_eq!(check.outcome, "not_run");
    assert!(!check.detail.contains("SELECT"));

    let mut bad = SyntheticSchema::new();
    bad.insert(
        "p.d.orders".into(),
        [("id".to_string(), "GEOGRAPHY".to_string())]
            .into_iter()
            .collect(),
    );
    let attached = attach_synthetic_check(
        &result(
            "SELECT id FROM `p.d.orders` WHERE 1 = 1",
            "SELECT id FROM `p.d.orders`",
        ),
        &bad,
        &options(),
    )
    .unwrap();
    assert_eq!(synthetic(&attached.verification).outcome, "not_run");

    assert!(attach_synthetic_check(&missing, &schema(), &options().with_seeds([])).is_err());
}

#[test]
fn pipeline_results_are_supported() {
    let pipeline: PipelineResult = apply_rules(
        &["remove_trivial_predicates"],
        "SELECT id FROM `p.d.orders` WHERE 1 = 1 AND amount > 0",
    )
    .unwrap();
    let attached = attach_synthetic_check(&pipeline, &schema(), &options()).unwrap();
    assert_eq!(synthetic(&attached.verification).outcome, "passed");
    assert_eq!(attached.verification.status, VerificationStatus::Proven);
}

// --- evidence summary ------------------------------------------------------------

fn labelled(
    before: &str,
    after: &str,
    status: VerificationStatus,
    checks: &[(&str, &str)],
) -> RewriteResult {
    let mut r = result(before, after);
    r.verification = Verification::new(status, "SECRET reason select");
    r.verification.details = vec!["SECRET detail".into()];
    r.verification.checks = checks
        .iter()
        .map(|(k, o)| VerificationCheck::new(k, o, "SECRET check"))
        .collect();
    r
}

fn mixed() -> Vec<RewriteResult> {
    vec![
        labelled("a", "a", VerificationStatus::Unchanged, &[]),
        labelled(
            "a",
            "b",
            VerificationStatus::Proven,
            &[("planner", "passed")],
        ),
        labelled("a", "c", VerificationStatus::Proven, &[]),
        labelled(
            "a",
            "d",
            VerificationStatus::PlannerChecked,
            &[("planner", "passed")],
        ),
        labelled(
            "a",
            "e",
            VerificationStatus::Unproven,
            &[("planner", "failed")],
        ),
        labelled("a", "f", VerificationStatus::Failed, &[]),
    ]
}

#[test]
fn mixed_percentages_and_disjoint_buckets() {
    let s = summarize_evidence(&mixed(), 5).unwrap();
    assert_eq!((s.total, s.unchanged, s.changed), (6, 1, 5));
    assert_eq!(
        s.proven + s.planner_checked + s.unproven + s.failed,
        s.changed
    );
    assert_eq!(s.pct_useful_evidence, Some(40.0));
    assert_eq!(s.pct_proof, Some(40.0));
    assert_eq!(s.pct_planner_only, Some(20.0));
    assert_eq!(s.pct_no_evidence, Some(40.0));
    assert_eq!((s.planner_passed, s.planner_failed), (2, 1));
    assert_eq!(s.pct_planner_passed, Some(40.0));
}

#[test]
fn zero_changed_and_small_denominator_suppressed() {
    let none: Vec<RewriteResult> = Vec::new();
    assert_eq!(summarize_evidence(&none, 1).unwrap().pct_proof, None);
    let only_same = vec![labelled("a", "a", VerificationStatus::Unchanged, &[])];
    assert_eq!(
        summarize_evidence(&only_same, 5)
            .unwrap()
            .pct_useful_evidence,
        None
    );
    assert_eq!(
        summarize_evidence(&mixed()[..5], 5)
            .unwrap()
            .pct_useful_evidence,
        None
    );
}

#[test]
fn gate_violations_are_errors() {
    let bad = vec![labelled("a", "a", VerificationStatus::Proven, &[])];
    assert!(summarize_evidence(&bad, 1).is_err());
    let bad = vec![labelled("a", "b", VerificationStatus::Unchanged, &[])];
    assert!(summarize_evidence(&bad, 1).is_err());
}

#[test]
fn real_rewrite_results() {
    let changed = apply_rule(
        "remove_trivial_predicates",
        "SELECT id FROM `p.d.t` WHERE 1 = 1",
    )
    .unwrap();
    let same = apply_rule("remove_trivial_predicates", "SELECT id FROM `p.d.t`").unwrap();
    let items: Vec<&dyn EvidenceSource> = vec![&changed, &same];
    let s = summarize_evidence(items, 1).unwrap();
    assert!(s.changed == 1 && s.unchanged == 1);
    assert_eq!(s.proven, 1);
    assert_eq!(s.pct_useful_evidence, Some(100.0));
}

#[test]
fn serialized_aggregate_is_anonymous() {
    let text = serde_json::to_string(&summarize_evidence(&mixed(), 5).unwrap().to_json()).unwrap();
    assert!(!text.contains("SECRET") && !text.to_lowercase().contains("select"));
    let keys: Vec<String> = serde_json::from_str::<serde_json::Value>(&text)
        .unwrap()
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    let mut keys = keys;
    keys.sort();
    assert_eq!(
        keys,
        [
            "changed",
            "labels",
            "percent_of_changed",
            "planner",
            "synthetic_agreed",
            "total",
            "unchanged",
            "useful_evidence"
        ]
    );
}

#[test]
fn synthetic_agreement_counts_toward_useful_evidence_once() {
    let agreed = [(SYNTHETIC_KIND, "passed")];
    let results = vec![
        labelled("a", "b", VerificationStatus::Proven, &agreed),
        labelled("a", "c", VerificationStatus::Proven, &[]),
        labelled("a", "d", VerificationStatus::Unproven, &agreed),
        labelled("a", "e", VerificationStatus::Unproven, &agreed),
        labelled("a", "f", VerificationStatus::Failed, &agreed),
        labelled("a", "g", VerificationStatus::PlannerChecked, &[]),
        labelled("a", "h", VerificationStatus::Unproven, &[]),
        labelled(
            "a",
            "i",
            VerificationStatus::Unproven,
            &[(SYNTHETIC_KIND, "failed")],
        ),
    ];
    let s = summarize_evidence(&results, 5).unwrap();
    assert_eq!(s.changed, 8);
    assert_eq!((s.proven, s.synthetic_agreed, s.useful_evidence), (2, 3, 4));
    assert_eq!(s.pct_useful_evidence, Some(50.0));
    assert_eq!(s.pct_proof, Some(25.0));
    assert_eq!(s.pct_synthetic_agreed, Some(37.5));
    assert_eq!(s.pct_planner_only, Some(12.5));
    assert_eq!(s.to_json()["useful_evidence"], json!(4));
}
