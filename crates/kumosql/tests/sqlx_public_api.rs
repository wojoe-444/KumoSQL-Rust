//! One complete Dataform model, supplied unchanged through the public crate.

use kumosql::{prover, rewrite, sql, types};

const MODEL: &str = r#"config { type: "incremental", description: "" }
js { const threshold = 3; }
select   e.id as id, 42 as answer
from ${ref("events")} as e
left join ${self()} as prior on prior.id = e.id
${when(incremental(), "WHERE e.id > 3", "")}"#;

fn assert_preserved(output: &str) {
    for fragment in [
        r#"config { type: "incremental", description: "" }"#,
        "js { const threshold = 3; }",
        r#"${ref("events")}"#,
        "${self()}",
        r#"${when(incremental(), "WHERE e.id > 3", "")}"#,
    ] {
        assert_eq!(
            output.matches(fragment).count(),
            1,
            "{fragment} in {output}"
        );
    }
    assert!(!output.to_ascii_lowercase().contains("__sqlx_"), "{output}");
}

#[test]
fn query_and_script_parsers_accept_the_model() {
    sql::parse_query(MODEL).unwrap();
    sql::parse_statement(MODEL).unwrap();
    assert_eq!(sql::parse_statements(MODEL).unwrap().len(), 1);
    assert_eq!(sql::parse_script(MODEL).unwrap().statements.len(), 1);
}

#[test]
fn formatting_changes_layout_once_and_preserves_complexity() {
    let prefs = sql::FormatPreferences::default();
    let formatted = sql::format_sql(MODEL, &prefs).unwrap();
    assert_preserved(&formatted);
    assert_ne!(formatted, MODEL);
    assert_eq!(sql::format_sql(&formatted, &prefs).unwrap(), formatted);
    let score = sql::complexity(MODEL).unwrap();
    assert_eq!(
        score.to_json(),
        sql::complexity(&formatted).unwrap().to_json()
    );
}

#[test]
fn empty_catalog_still_allows_analysis() {
    let catalog = types::TypeCatalog::new();
    let inference = types::infer_query(MODEL, &catalog);
    assert_eq!(inference.error, None);
    assert_eq!(inference.columns.unwrap().len(), 2);
    assert_preserved(&types::qualify_sql(MODEL, &catalog).unwrap().sql);
    let checks = types::run_static_checks(MODEL, &types::StaticCheckContext::new());
    assert!(
        checks
            .gaps
            .iter()
            .all(|(rule, _)| rule != "static checks not run"),
        "{:?}",
        checks.gaps
    );
}

#[test]
fn proofs_distinguish_relation_references() {
    let options = prover::ProveOptions::default();
    let other = MODEL.replace("events", "archive");
    for prove in [prover::prove_equivalent, prover::prove_statements] {
        let same = prove(MODEL, MODEL, &options);
        assert!(same.proven(), "{same:?}");
        assert!(!prove(MODEL, &other, &options).proven());
    }
    let same = prover::check_containment(MODEL, MODEL, None);
    assert!(same.contained(), "{same:?}");
    assert!(!prover::check_containment(MODEL, &other, None).contained());
}

#[test]
fn structural_analysis_accepts_the_model() {
    let lift = prover::lift_subqueries(MODEL);
    assert!(lift.success(), "{:?}", lift.diagnostics);
    assert_preserved(&lift.sql);
    let ties = prover::check_tie_determinism(MODEL, &Default::default());
    assert_eq!(ties.unsupported, None);
}

#[test]
fn individual_and_pipeline_rewrites_agree_on_layout() {
    let step = rewrite::apply_rule("format_sql", MODEL).unwrap();
    // The layout proof can succeed independently of a semantic proof about
    // the JavaScript expansion. The latter must not be manufactured.
    assert!(step.rule_success, "{:?}", step.diagnostics);
    assert!(step
        .verification
        .checks
        .iter()
        .any(|check| { check.kind == "independent_check" && check.outcome == "passed" }));
    assert!(!step.verification.trusted());
    assert_eq!(
        step.sql,
        sql::format_sql(MODEL, &Default::default()).unwrap()
    );
    let rules = rewrite::canonical_rule_order();
    let first = rewrite::apply_rules(&rules, MODEL).unwrap();
    assert!(
        first.steps.iter().all(|s| s.rule_success),
        "{:?}",
        first.steps
    );
    assert_preserved(&first.sql);
    let second = rewrite::apply_rules(&rules, &first.sql).unwrap();
    assert!(
        second.steps.iter().all(|s| s.rule_success),
        "{:?}",
        second.steps
    );
    assert_eq!(first.sql, second.sql);
}

#[test]
fn optimizer_accepts_the_model_even_if_no_rule_applies() {
    let result = rewrite::optimize(MODEL, &Default::default(), &Default::default());
    assert!(
        !result.reason.contains("not one query that parses"),
        "{}",
        result.reason
    );
    if let Some(output) = result.sql {
        assert_preserved(&output);
    }
}
