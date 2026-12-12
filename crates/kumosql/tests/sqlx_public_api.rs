//! One complete Dataform model, supplied unchanged through the public crate.

use std::path::Path;
use std::time::Duration;

use kumosql::prover::{fd_rewrite, sqlsolver, z3};
use kumosql::{pipeline, prover, rewrite, sql, types};

const MODEL: &str = r#"config { type: "incremental", description: "" }
js { const threshold = 3; }
with unused as (select 1 as n)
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
    let mut before = sql::complexity(MODEL).unwrap();
    let after = sql::complexity(&formatted).unwrap();
    // Reflow changes physical lines. All structural metrics should agree.
    assert_eq!(before.metrics.lines, 5);
    assert_eq!(before.metrics.ctes, 1);
    assert_eq!(before.metrics.joins, 1);
    before.metrics.lines = after.metrics.lines;
    assert_eq!(before, after);
}

#[test]
fn empty_catalog_still_allows_analysis() {
    let catalog = types::TypeCatalog::new();
    let inference = types::infer_query(MODEL, &catalog);
    assert_eq!(inference.error, None);
    assert_eq!(inference.columns.unwrap().len(), 2);
    assert_preserved(&types::qualify_sql(MODEL, &catalog).unwrap().sql);
    let (typed, _) = types::check_operands_sql(MODEL, &catalog).unwrap();
    assert_eq!(typed.error, None);
    let (findings, _) = types::partition_pruning::check_sql(MODEL, &|_| None).unwrap();
    assert!(findings.is_empty());
    let empty = pipeline::Pipeline::default();
    let context = pipeline::ratios::PipelineRatios::new(&empty);
    let ratios = types::ratio_check::check_sql(MODEL, &context).unwrap();
    assert!(ratios.findings.is_empty());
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
    let smt = prover::SmtOptions::default();
    for prove in [
        prover::prove_equivalent_smt,
        prover::prove_equivalent_smt_extended,
    ] {
        assert!(prove(MODEL, MODEL, &smt).proven());
        assert!(!prove(MODEL, &other, &smt).proven());
    }
    assert!(prover::find_difference_surface(MODEL, MODEL, &options).is_none());
    assert!(prover::build_bag_verifier_sql(MODEL, &other).is_none());
}

#[test]
fn structural_analysis_accepts_the_model() {
    let lift = prover::lift_subqueries(MODEL);
    assert!(lift.success(), "{:?}", lift.diagnostics);
    assert_preserved(&lift.sql);
    let canonical = prover::canonicalize_sql(MODEL, &Default::default()).unwrap();
    assert_eq!(canonical.text, MODEL);
    let simplified =
        fd_rewrite::simplify_sql(MODEL, &prover::ProverSchema::new(), &Default::default()).unwrap();
    assert_eq!(simplified.sql(), MODEL);

    // The conditional can change the rows. Only the static control is fully known.
    let ties = prover::check_tie_determinism(MODEL, &Default::default());
    assert!(ties.unsupported.unwrap().contains("dynamic SQLX"));
    let static_model = MODEL.split_once("${when(").unwrap().0;
    assert_eq!(
        prover::check_tie_determinism(static_model, &Default::default()).unsupported,
        None
    );
}

struct NoExecution;

impl sqlsolver::SqlSolverRunner for NoExecution {
    fn run(
        &self,
        _: &[(String, String)],
        _: &str,
        _: &sqlsolver::SqlSolverRuntime,
        _: Duration,
    ) -> Result<Vec<String>, String> {
        panic!("uncompiled SQLX reached SQLSolver")
    }
}

impl z3::Z3Runner for NoExecution {
    fn version(&self, _: &Path, _: Duration) -> Result<Option<String>, String> {
        panic!("uncompiled SQLX triggered a Z3 probe")
    }
    fn run(&self, _: &Path, _: &str, _: Duration) -> Result<z3::Z3Output, String> {
        panic!("uncompiled SQLX reached Z3")
    }
}

#[test]
fn external_solvers_recognize_dynamic_sqlx_before_execution() {
    let timeout = Duration::from_secs(5);
    let schema = sqlsolver::SqlSolverSchema::new();
    for result in [
        sqlsolver::prove_equivalent_sqlsolver(MODEL, MODEL, &schema, None, timeout, &NoExecution),
        z3::prove_equivalent_z3(MODEL, MODEL, None, timeout, &NoExecution, None),
    ] {
        assert!(!result.proven());
        assert!(result.reason.contains("dynamic SQLX"), "{result:?}");
    }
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
    let checked = rewrite::attach_synthetic_check(
        &step,
        &prover::SyntheticSchema::new(),
        &Default::default(),
    )
    .unwrap();
    assert!(checked
        .verification
        .checks
        .iter()
        .any(|check| check.kind == rewrite::SYNTHETIC_KIND
            && check.outcome == "not_run"
            && check.detail.contains("SQLX")));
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
fn rewrite_alternatives_and_filter_advice_preserve_the_template_boundary() {
    assert_preserved(&rewrite::tidy(MODEL, None));
    let candidates = rewrite::rewrite_candidates(MODEL, &Default::default());
    assert!(!candidates.is_empty());
    for candidate in candidates {
        assert_preserved(&candidate.sql);
        for snapshot in candidate.snapshots {
            assert_preserved(&snapshot);
        }
    }
    let forms = rewrite::simpler_forms(MODEL, None);
    assert!(!forms.is_empty());
    for form in forms {
        assert_preserved(&form);
    }
    for advice in [
        rewrite::find_upstream_filter_proposals_sql([("current", MODEL)], None, &[]),
        rewrite::find_upstream_filter_proposals_script(MODEL, None, &[]),
    ] {
        assert!(advice.proposals.is_empty());
        assert!(advice
            .refusals
            .iter()
            .any(|r| r.reason == "graph_incomplete"));
        assert!(!advice.to_json().to_string().contains("__sqlx_"));
    }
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
