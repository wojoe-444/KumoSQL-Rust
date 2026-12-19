//! The evidence policy: labels, checks, pipelines and opt-in planner evidence (offline, through
//! a mock transport).

use kumosql_bq::transport::HttpResponse;
use kumosql_bq::MockTransport;
use kumosql_rewrite::{
    attach_planner_check, combine_steps, verify_rewrite, PlannerOptions, RewriteResult,
    Verification, VerificationCheck, VerificationStatus,
};
use serde_json::{json, Value};

fn kinds(v: &Verification) -> Vec<(String, String)> {
    v.checks
        .iter()
        .map(|c| (c.kind.clone(), c.outcome.clone()))
        .collect()
}

fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

#[test]
fn verification_statuses_are_single_stable_evidence_labels() {
    let labels: Vec<&str> = VerificationStatus::ALL.iter().map(|s| s.as_str()).collect();
    assert_eq!(
        labels,
        [
            "unchanged",
            "proven",
            "planner_checked",
            "unproven",
            "failed"
        ]
    );
    assert_eq!(
        serde_json::to_value(VerificationStatus::PlannerChecked).unwrap(),
        json!("planner_checked")
    );
}

#[test]
fn unchanged_result_reports_change_detection_check() {
    let result = verify_rewrite("SELECT 1", "SELECT 1", None);
    assert_eq!(result.status, VerificationStatus::Unchanged);
    assert!(result.trusted());
    assert_eq!(kinds(&result), pairs(&[("change_detection", "passed")]));
}

#[test]
fn changed_create_target_is_unproven() {
    let result = verify_rewrite(
        "CREATE TABLE `p.d.a` AS SELECT 1 AS x",
        "CREATE TABLE `p.d.b` AS SELECT 1 AS x",
        None,
    );
    assert_eq!(result.status, VerificationStatus::Unproven);
    assert!(result.details[0].contains("outside the query"));
}

#[test]
fn create_with_a_proven_query_change_is_proven() {
    let result = verify_rewrite(
        "CREATE TABLE `p.d.a` AS SELECT id FROM `p.d.t` WHERE 1 = 1",
        "CREATE TABLE `p.d.a` AS SELECT id FROM `p.d.t`",
        None,
    );
    assert_eq!(
        result.status,
        VerificationStatus::Proven,
        "{:?}",
        result.details
    );
}

#[test]
fn dropped_order_by_is_unproven_even_though_bags_match() {
    let result = verify_rewrite(
        "SELECT id FROM `p.d.t` ORDER BY id",
        "SELECT id FROM `p.d.t`",
        None,
    );
    assert_eq!(result.status, VerificationStatus::Unproven);
    assert!(result.details[0].contains("ORDER BY"));
}

#[test]
fn statement_count_change_is_unproven() {
    let result = verify_rewrite("SELECT 1; SELECT 2", "SELECT 1", None);
    assert_eq!(result.status, VerificationStatus::Unproven);
}

#[test]
fn changed_non_query_statement_is_unproven() {
    let result = verify_rewrite("DROP TABLE `p.d.a`", "DROP TABLE `p.d.b`", None);
    assert_eq!(result.status, VerificationStatus::Unproven);
}

#[test]
fn changed_sqlx_config_block_is_unproven() {
    let result = verify_rewrite(
        "config { type: \"table\" }\nSELECT 1 AS x",
        "config { type: \"view\" }\nSELECT 1 AS x",
        None,
    );
    assert_eq!(result.status, VerificationStatus::Unproven);
}

#[test]
fn changed_sqlx_interpolation_is_unproven() {
    let result = verify_rewrite(
        "config { type: \"table\" }\nSELECT id FROM ${ref(\"a\")}",
        "config { type: \"table\" }\nSELECT id FROM ${ref(\"b\")}",
        None,
    );
    assert_eq!(result.status, VerificationStatus::Unproven);
}

#[test]
fn a_change_around_a_dynamic_sqlx_expression_is_unproven() {
    let result = verify_rewrite(
        "config { type: \"table\" }\nSELECT id FROM ${ref(\"a\")} WHERE ${when(incremental(), \"x > 1\")} AND 1 = 1",
        "config { type: \"table\" }\nSELECT id FROM ${ref(\"a\")} WHERE ${when(incremental(), \"x > 1\")}",
        None,
    );
    assert_eq!(result.status, VerificationStatus::Unproven, "{:?}", result);
}

#[test]
fn dynamic_sqlx_cannot_hide_a_filter_behind_a_trailing_comment() {
    let before = "SELECT 1 AS x FROM ${'(SELECT 1) --'}\n WHERE FALSE";
    let after = before.replace('\n', "");
    for suffix in ["", ";", " /* note */"] {
        let candidate = format!("{after}{suffix}");
        for (left, right) in [(before, candidate.as_str()), (candidate.as_str(), before)] {
            let result = verify_rewrite(left, right, None);
            assert_eq!(result.status, VerificationStatus::Unproven, "{result:?}");
        }
    }
}

#[test]
fn script_verification_preserves_case_sensitive_names_outside_queries() {
    for (before, after) in [
        (
            "BEGIN CALL p(); SELECT 1; END;",
            "BEGIN CALL P(); SELECT 1; END;",
        ),
        (
            "IF d.f(1) THEN SELECT 1; END IF;",
            "IF d.F(1) THEN SELECT 1; END IF;",
        ),
        (
            "BEGIN SET x = (SELECT id FROM t); END;",
            "BEGIN SET x = (SELECT id FROM T); END;",
        ),
    ] {
        let result = verify_rewrite(before, after, None);
        assert_eq!(result.status, VerificationStatus::Unproven, "{result:?}");
    }
}

#[test]
fn disconnected_steps_cannot_establish_equivalence() {
    let initial = "SELECT 1";
    let other = "SELECT 2";
    let same = |sql| step("identity", sql, sql, verify_rewrite(sql, sql, None));
    for steps in [
        vec![same(other)],
        vec![same(initial), same(other)],
        vec![same(other), same(initial)],
    ] {
        let result = combine_steps(initial, steps);
        assert!(!result.success(), "{result:?}");
        assert_eq!(result.verification.status, VerificationStatus::Unproven);
        assert!(result
            .verification
            .checks
            .iter()
            .any(|c| c.kind == "step_continuity" && c.outcome == "failed"));
    }
}

#[test]
fn script_control_flow_must_not_change() {
    let result = verify_rewrite(
        "DECLARE n INT64 DEFAULT 1;\nIF n > 0 THEN\n  SELECT 1 AS x;\nEND IF;",
        "DECLARE n INT64 DEFAULT 1;\nIF n > 1 THEN\n  SELECT 1 AS x;\nEND IF;",
        None,
    );
    assert_eq!(result.status, VerificationStatus::Unproven);
}

#[test]
fn formatting_only_change_is_proven() {
    let result = verify_rewrite(
        "SELECT id FROM `p.d.t` WHERE id > 1",
        "SELECT\n    id\nFROM `p.d.t`\nWHERE\n    id > 1",
        None,
    );
    assert_eq!(result.status, VerificationStatus::Proven);
    assert!(result.trusted());
    assert_eq!(
        kinds(&result),
        pairs(&[("equivalence_proof", "passed"), ("planner", "not_run")])
    );
}

#[test]
fn proof_and_planner_checks_stay_separate_under_one_proven_label() {
    let result = verify_rewrite(
        "SELECT id FROM source WHERE id > 1",
        "SELECT\n    id\nFROM source\nWHERE id > 1",
        Some(VerificationCheck::planner(
            "passed",
            "Planner accepted both queries.",
        )),
    );
    assert_eq!(result.status, VerificationStatus::Proven);
    assert!(result.trusted());
    assert_eq!(
        kinds(&result),
        pairs(&[("equivalence_proof", "passed"), ("planner", "passed")])
    );
}

#[test]
fn planner_only_result_is_visible_but_not_trusted() {
    let result = verify_rewrite(
        "SELECT 1 AS value",
        "SELECT 2 AS value",
        Some(VerificationCheck::planner(
            "passed",
            "Planner accepted the candidate.",
        )),
    );
    assert_eq!(result.status, VerificationStatus::PlannerChecked);
    assert!(!result.trusted());
    assert_eq!(
        kinds(&result),
        pairs(&[("equivalence_proof", "not_proven"), ("planner", "passed")])
    );
}

#[test]
fn planner_rejection_prevents_proven_label() {
    let result = verify_rewrite(
        "SELECT id FROM source WHERE id > 1",
        "SELECT\n    id\nFROM source\nWHERE id > 1",
        Some(VerificationCheck::planner(
            "failed",
            "Planner rejected the candidate.",
        )),
    );
    assert_eq!(result.status, VerificationStatus::Unproven);
    assert!(!result.trusted());
    assert_eq!(
        kinds(&result),
        pairs(&[("equivalence_proof", "passed"), ("planner", "failed")])
    );
}

fn step(rule: &str, before: &str, after: &str, verification: Verification) -> RewriteResult {
    RewriteResult {
        rule: rule.to_string(),
        input_sql: before.to_string(),
        sql: after.to_string(),
        changes: 1,
        diagnostics: Vec::new(),
        verification,
        rule_success: true,
    }
}

#[test]
fn pipeline_does_not_upgrade_a_planner_rejection_to_proven() {
    let source = "SELECT id FROM source WHERE id > 1";
    let candidate = "SELECT\n    id\nFROM source\nWHERE id > 1";
    let verification = verify_rewrite(
        source,
        candidate,
        Some(VerificationCheck::planner(
            "failed",
            "Planner rejected candidate.",
        )),
    );
    let result = combine_steps(
        source,
        vec![step("test_rule", source, candidate, verification)],
    );
    assert_eq!(result.verification.status, VerificationStatus::Unproven);
    assert!(!result.success());
    assert!(result
        .verification
        .checks
        .iter()
        .any(|c| c.kind == "planner" && c.outcome == "failed"));
}

#[test]
fn pipeline_does_not_claim_planner_checked_from_a_step_check() {
    let source = "SELECT 1 AS value";
    let candidate = "SELECT 2 AS value";
    let verification = verify_rewrite(
        source,
        candidate,
        Some(VerificationCheck::planner(
            "passed",
            "The step pair planned.",
        )),
    );
    assert_eq!(verification.status, VerificationStatus::PlannerChecked);
    let result = combine_steps(
        source,
        vec![step("test_rule", source, candidate, verification)],
    );
    assert_eq!(result.verification.status, VerificationStatus::Unproven);
    assert!(!result.success());
}

#[test]
fn a_rejected_formatting_step_is_never_rescued_by_later_steps() {
    let original = "SELECT 1 AS x";
    let changed = "SELECT 2 AS x";
    let mut bad = verify_rewrite(original, changed, None);
    bad.checks.push(VerificationCheck::new(
        "independent_check",
        "failed",
        "statement 0: not a layout change",
    ));
    let first = step("format_sql", original, changed, bad);
    let undo = step(
        "test_undo",
        changed,
        original,
        verify_rewrite(changed, original, None),
    );
    let result = combine_steps(original, vec![first, undo]);
    assert_eq!(result.sql, original);
    assert_eq!(result.verification.status, VerificationStatus::Unproven);
    assert!(result.verification.reason.contains("safeguarded"));
}

#[test]
fn pipeline_of_trusted_steps_is_proven_and_keeps_step_checks() {
    let a = "SELECT id FROM `p.d.t` WHERE 1 = 1 AND (id > 1)";
    let b = "SELECT id FROM `p.d.t` WHERE (id > 1)";
    let c = "SELECT id FROM `p.d.t` WHERE id > 1";
    let result = combine_steps(
        a,
        vec![
            step("first", a, b, verify_rewrite(a, b, None)),
            step("second", b, c, verify_rewrite(b, c, None)),
        ],
    );
    assert_eq!(result.verification.status, VerificationStatus::Proven);
    assert!(result
        .verification
        .checks
        .iter()
        .any(|c| c.detail.starts_with("second: ")));
    let planner = result
        .verification
        .checks
        .iter()
        .find(|c| c.kind == "planner")
        .unwrap();
    assert_eq!(planner.evidence_str("scope"), Some("step"));
    assert_eq!(planner.evidence_str("rule"), Some("first"));
}

#[test]
fn verification_json_has_one_shape() {
    let v = verify_rewrite("SELECT 1 AS x", "SELECT 2 AS x", None);
    let j = v.to_json();
    assert_eq!(j["status"], json!("unproven"));
    assert!(j["details"].is_array() && j["checks"].is_array());
    assert_eq!(j["checks"][0]["kind"], json!("equivalence_proof"));
}

// --- planner evidence through a mock transport --------------------------------

fn planned(fields: Value, bytes: &str) -> (u16, Value) {
    (
        200,
        json!({
            "statistics": {"totalBytesProcessed": bytes, "query": {"schema": {"fields": fields}}},
        }),
    )
}

fn rejected(message: &str) -> (u16, Value) {
    (
        400,
        json!({"error": {"message": message, "errors": [{"reason": "invalidQuery", "message": message}]}}),
    )
}

fn fake(responses: Vec<(&str, (u16, Value))>) -> MockTransport {
    let transport = MockTransport::new();
    let table: Vec<(String, u16, Value)> = responses
        .into_iter()
        .map(|(q, (s, b))| (q.to_string(), s, b))
        .collect();
    transport.set_handler(move |request| {
        let sql = request.sql()?;
        table
            .iter()
            .find(|(q, _, _)| q == sql)
            .map(|(_, s, b)| Ok(HttpResponse::new(*s, b.clone())))
    });
    transport
}

fn queries(transport: &MockTransport) -> Vec<String> {
    transport
        .requests()
        .iter()
        .filter_map(|r| r.sql().map(str::to_string))
        .collect()
}

fn changed_result(before: &str, after: &str) -> RewriteResult {
    step(
        "test_rule",
        before,
        after,
        verify_rewrite(before, after, None),
    )
}

fn end_to_end<'a>(v: &'a Verification, outcome: &str) -> &'a VerificationCheck {
    v.checks
        .iter()
        .find(|c| {
            c.kind == "planner"
                && c.outcome == outcome
                && c.evidence_str("scope") == Some("end_to_end")
        })
        .expect("an end-to-end planner check")
}

#[test]
fn same_plan_and_schema_adds_only_planner_checked_evidence() {
    let (before, after) = ("SELECT 1 AS value", "SELECT 2 AS value");
    let transport = fake(vec![
        (
            before,
            planned(json!([{"name": "value", "type": "INTEGER"}]), "1000"),
        ),
        (
            after,
            planned(json!([{"name": "value", "type": "INTEGER"}]), "1300"),
        ),
    ]);
    let result = attach_planner_check(
        &changed_result(before, after),
        "billing",
        &transport,
        "token",
        &PlannerOptions::default(),
    )
    .unwrap();
    assert_eq!(
        result.verification.status,
        VerificationStatus::PlannerChecked
    );
    assert!(!result.success());
    let check = end_to_end(&result.verification, "passed");
    assert_eq!(check.evidence["original_planned"], json!(true));
    assert_eq!(check.evidence["rewritten_planned"], json!(true));
    assert_eq!(check.evidence["schema_matches"], json!(true));
    assert_eq!(check.evidence["schema_differences"], json!([]));
    assert_eq!(check.evidence["estimated_bytes_delta"], json!(300));
    assert_eq!(check.evidence["results_compared"], json!(false));
    assert_eq!(queries(&transport), [before, after]);
    assert!(check.detail.contains("results were not compared"));
}

#[test]
fn schema_mismatch_downgrades_even_a_proven_rewrite() {
    let (before, after) = ("SELECT 1 AS value", "SELECT\n  1 AS value");
    let base = changed_result(before, after);
    assert_eq!(base.verification.status, VerificationStatus::Proven);
    let transport = fake(vec![
        (
            before,
            planned(json!([{"name": "value", "type": "INTEGER"}]), "1"),
        ),
        (
            after,
            planned(json!([{"name": "value", "type": "STRING"}]), "1"),
        ),
    ]);
    let result = attach_planner_check(
        &base,
        "billing",
        &transport,
        "token",
        &PlannerOptions::default(),
    )
    .unwrap();
    assert_eq!(result.verification.status, VerificationStatus::Unproven);
    assert!(!result.success());
    let check = end_to_end(&result.verification, "failed");
    assert_eq!(check.evidence["schema_matches"], json!(false));
    assert_ne!(check.evidence["schema_differences"], json!([]));
}

#[test]
fn planning_failures_identify_the_side_without_proving_results() {
    for (responses, reason, original, rewritten) in [
        (
            vec![
                ("SELECT 1 AS value", rejected("Bad input")),
                ("SELECT 2 AS value", planned(json!([]), "1")),
            ],
            "original SQL could not be planned",
            false,
            true,
        ),
        (
            vec![
                ("SELECT 1 AS value", planned(json!([]), "1")),
                ("SELECT 2 AS value", rejected("Bad output")),
            ],
            "rewritten SQL could not be planned",
            true,
            false,
        ),
    ] {
        let transport = fake(responses);
        let result = attach_planner_check(
            &changed_result("SELECT 1 AS value", "SELECT 2 AS value"),
            "billing",
            &transport,
            "token",
            &PlannerOptions::default(),
        )
        .unwrap();
        assert_eq!(result.verification.status, VerificationStatus::Unproven);
        let check = end_to_end(&result.verification, "failed");
        assert!(check.detail.contains(reason), "{}", check.detail);
        assert_eq!(check.evidence["original_planned"], json!(original));
        assert_eq!(check.evidence["rewritten_planned"], json!(rewritten));
        assert_eq!(check.evidence["schema_matches"], Value::Null);
        assert_eq!(check.evidence["results_compared"], json!(false));
    }
}

#[test]
fn pipeline_planner_label_uses_end_to_end_pair_and_replaces_old_check() {
    let (original, intermediate, last) = (
        "SELECT 1 AS value",
        "SELECT 2 AS value",
        "SELECT 3 AS value",
    );
    let first = step(
        "first_rule",
        original,
        intermediate,
        verify_rewrite(
            original,
            intermediate,
            Some(VerificationCheck::planner(
                "passed",
                "Only the step pair planned.",
            )),
        ),
    );
    let second = step(
        "second_rule",
        intermediate,
        last,
        verify_rewrite(intermediate, last, None),
    );
    let pipeline = combine_steps(original, vec![first, second]);
    assert_eq!(pipeline.verification.status, VerificationStatus::Unproven);

    let transport = fake(vec![
        (
            original,
            planned(json!([{"name": "value", "type": "INTEGER"}]), "1000"),
        ),
        (
            last,
            planned(json!([{"name": "value", "type": "INTEGER"}]), "1000"),
        ),
    ]);
    let result = attach_planner_check(
        &pipeline,
        "billing",
        &transport,
        "token",
        &PlannerOptions::default(),
    )
    .unwrap();
    assert_eq!(
        result.verification.status,
        VerificationStatus::PlannerChecked
    );
    assert_eq!(queries(&transport), [original, last]);
    let step_planner = result
        .verification
        .checks
        .iter()
        .find(|c| c.kind == "planner" && c.evidence_str("scope") == Some("step"))
        .unwrap();
    assert_eq!(step_planner.outcome, "passed");

    let again = fake(vec![
        (
            original,
            planned(json!([{"name": "value", "type": "INTEGER"}]), "1000"),
        ),
        (
            last,
            planned(json!([{"name": "value", "type": "INTEGER"}]), "1100"),
        ),
    ]);
    let rechecked = attach_planner_check(
        &result,
        "billing",
        &again,
        "token",
        &PlannerOptions::default(),
    )
    .unwrap();
    let end_to_end: Vec<&VerificationCheck> = rechecked
        .verification
        .checks
        .iter()
        .filter(|c| c.kind == "planner" && c.evidence_str("scope") == Some("end_to_end"))
        .collect();
    assert_eq!(end_to_end.len(), 1);
    assert_eq!(end_to_end[0].evidence["estimated_bytes_delta"], json!(100));
}

#[test]
fn sqlx_is_not_planned_until_both_compiled_inputs_are_supplied() {
    let before = "config { type: \"view\" }\nSELECT 1 AS value";
    let after = "config { type: \"view\" }\nSELECT 2 AS value";
    let source = changed_result(before, after);
    let silent = MockTransport::new();
    let skipped = attach_planner_check(
        &source,
        "billing",
        &silent,
        "token",
        &PlannerOptions::default(),
    )
    .unwrap();
    assert_eq!(silent.request_count(), 0, "SQLX must not reach the planner");
    assert_eq!(skipped.verification.status, VerificationStatus::Unproven);
    let check = skipped
        .verification
        .checks
        .iter()
        .find(|c| c.kind == "planner")
        .unwrap();
    assert_eq!(check.outcome, "not_run");
    assert!(check.detail.contains("SQLX must be compiled"));
    assert_eq!(check.evidence["compiled_sql_used"], json!(false));

    let (compiled_before, compiled_after) = ("SELECT 1 AS value", "SELECT 2 AS value");
    let transport = fake(vec![
        (
            compiled_before,
            planned(json!([{"name": "value", "type": "INTEGER"}]), "1"),
        ),
        (
            compiled_after,
            planned(json!([{"name": "value", "type": "INTEGER"}]), "1"),
        ),
    ]);
    let checked = attach_planner_check(
        &source,
        "billing",
        &transport,
        "token",
        &PlannerOptions {
            compiled_original_sql: Some(compiled_before.into()),
            compiled_rewritten_sql: Some(compiled_after.into()),
            ..PlannerOptions::default()
        },
    )
    .unwrap();
    assert_eq!(
        checked.verification.status,
        VerificationStatus::PlannerChecked
    );
    assert_eq!(
        end_to_end(&checked.verification, "passed").evidence["compiled_sql_used"],
        json!(true)
    );
}

#[test]
fn multi_statement_and_dml_are_explicitly_not_planned() {
    let result = step(
        "test_rule",
        "UPDATE source SET value = 1 WHERE TRUE",
        "UPDATE source SET value = 2 WHERE TRUE",
        Verification::new(
            VerificationStatus::Unproven,
            "equivalence could not be established",
        ),
    );
    let silent = MockTransport::new();
    let checked = attach_planner_check(
        &result,
        "billing",
        &silent,
        "token",
        &PlannerOptions::default(),
    )
    .unwrap();
    assert_eq!(silent.request_count(), 0);
    let check = checked
        .verification
        .checks
        .iter()
        .find(|c| c.kind == "planner")
        .unwrap();
    assert_eq!(checked.verification.status, VerificationStatus::Unproven);
    assert_eq!(check.outcome, "not_run");
    assert!(
        check.detail.contains("single SELECT statements"),
        "{}",
        check.detail
    );
}

#[test]
fn compiled_overrides_are_refused_for_plain_sql_and_unchanged_results_are_skipped() {
    let silent = MockTransport::new();
    let checked = attach_planner_check(
        &changed_result("SELECT 1 AS value", "SELECT 2 AS value"),
        "billing",
        &silent,
        "token",
        &PlannerOptions {
            compiled_original_sql: Some("SELECT 1".into()),
            compiled_rewritten_sql: Some("SELECT 2".into()),
            ..PlannerOptions::default()
        },
    )
    .unwrap();
    assert_eq!(silent.request_count(), 0);
    assert!(checked
        .verification
        .checks
        .iter()
        .any(|c| c.kind == "planner" && c.detail.contains("only accepted for SQLX")));

    let same = changed_result("SELECT 1", "SELECT 1");
    let skipped = attach_planner_check(
        &same,
        "billing",
        &silent,
        "token",
        &PlannerOptions::default(),
    )
    .unwrap();
    assert_eq!(silent.request_count(), 0);
    assert_eq!(skipped.verification.status, VerificationStatus::Unchanged);
}

#[test]
fn a_transport_failure_is_reported_as_not_run() {
    let down = MockTransport::new();
    let checked = attach_planner_check(
        &changed_result("SELECT 1 AS value", "SELECT 2 AS value"),
        "billing",
        &down,
        "token",
        &PlannerOptions::default(),
    )
    .unwrap();
    let check = checked
        .verification
        .checks
        .iter()
        .find(|c| c.kind == "planner")
        .unwrap();
    assert_eq!(check.outcome, "not_run");
    assert!(check.detail.starts_with("Planner check was not run"));
    assert_eq!(checked.verification.status, VerificationStatus::Unproven);
}

#[test]
fn a_project_is_required() {
    let transport = MockTransport::new();
    assert!(attach_planner_check(
        &changed_result("SELECT 1", "SELECT 2"),
        " ",
        &transport,
        "token",
        &PlannerOptions::default()
    )
    .is_err());
}

#[test]
fn an_unproven_rewrite_says_why_where_and_what_would_settle_it() {
    use kumosql_prover::{ResolutionKind, UnknownReasonCode};

    // LIMIT without ORDER BY picks different rows on each run: unresolved, not refuted
    let v = verify_rewrite("SELECT a FROM t LIMIT 1", "SELECT a FROM t LIMIT 2", None);
    assert_eq!(v.status, VerificationStatus::Unproven, "{v:#?}");
    let reason = v.unknown_reason.as_ref().expect("a typed reason");
    assert_eq!(
        reason.code,
        UnknownReasonCode::Nondeterministic,
        "{reason:#?}"
    );
    assert!(
        reason.location.scope.starts_with("statement 0"),
        "{reason:#?}"
    );
    assert_eq!(reason.resolution.kind, ResolutionKind::ReviseInput);
    assert_eq!(
        v.to_json()["unknown_reason"]["code"],
        json!("nondeterministic")
    );

    // a proven or unchanged rewrite carries none
    let same = verify_rewrite("SELECT a FROM t", "SELECT a FROM t", None);
    assert!(same.unknown_reason.is_none());
    let proven = verify_rewrite(
        "SELECT a FROM t WHERE b = 1 AND c = 2",
        "SELECT a FROM t WHERE c = 2 AND b = 1",
        None,
    );
    assert!(proven.unknown_reason.is_none(), "{proven:#?}");

    // a change outside the query is named as such
    let moved = verify_rewrite("SELECT 1; SELECT 2", "SELECT 1", None);
    assert_eq!(
        moved.unknown_reason.expect("a reason").code,
        UnknownReasonCode::StatementMismatch
    );
}
