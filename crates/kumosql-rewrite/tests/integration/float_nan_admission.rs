//! #301: negating an ordered FLOAT64 comparison is not the opposite comparison when a value can
//! be NaN. `NOT (x < 0)` keeps a NaN row that `x >= 0` drops, so neither the prover nor the
//! rewrite gate may accept the change without evidence that excludes NaN. Offline only.

use std::sync::Arc;

use kumosql_eval::{evaluate, Database, EvalOptions, EvalType, Table, Value};
use kumosql_prover::{
    prove_equivalent, ConditionKind, EquivalenceResult, EquivalenceStatus, ProveOptions,
    ProverSchema, TableSchema,
};
use kumosql_rewrite::{
    apply_rule_in, apply_rules_in, verify_rewrite, verify_rewrite_admitting, verify_rewrite_with,
    AdmissionPolicy, RewriteRule, RuleRegistry, StatementRewrite, Verification, VerificationStatus,
};
use kumosql_sql::ast::*;

const NEGATED: &str = "SELECT x FROM t WHERE NOT (x < 0)";
const OPPOSITE: &str = "SELECT x FROM t WHERE x >= 0";

fn typed(ty: &str) -> ProveOptions {
    ProveOptions::default().with_schema(
        ProverSchema::new().with_table("t", TableSchema::new(["x"]).with_types([("x", ty)])),
    )
}

fn untyped() -> ProveOptions {
    ProveOptions::default()
        .with_schema(ProverSchema::new().with_table("t", TableSchema::new(["x"])))
}

/// The pair stays unproven, with the missing no-NaN obligation recorded as a condition.
fn assert_conditional_on_nan(result: &EquivalenceResult) {
    assert_eq!(result.status, EquivalenceStatus::Unknown, "{result:#?}");
    assert!(!result.proven());
    assert_eq!(result.conditions.len(), 1, "{result:#?}");
    let condition = &result.conditions[0];
    assert_eq!(condition.kind, ConditionKind::NotNan);
    assert_eq!(condition.table, "t");
    assert_eq!(condition.columns, ["x"]);
    let json = serde_json::to_value(result).unwrap();
    assert_eq!(json["status"], "unknown");
    assert_eq!(json["conditions"][0]["kind"], "not_nan");
    assert!(json["conditions"][0]["check_sql"]
        .as_str()
        .unwrap()
        .contains("IS_NAN"));
}

/// The rewrite gate refuses the change and names the unmet obligation in Rust and JSON.
fn assert_refused(v: &Verification) {
    assert_eq!(v.status, VerificationStatus::Unproven, "{v:#?}");
    assert!(!v.trusted());
    let proof = v
        .checks
        .iter()
        .find(|c| c.kind == "equivalence_proof")
        .expect("a proof record");
    assert_eq!(proof.outcome, "not_proven");
    let conditions = proof.evidence["conditions"].as_array().expect("conditions");
    assert_eq!(conditions[0]["kind"], "not_nan");
    assert_eq!(conditions[0]["statement_index"], 0);
    let json = v.to_json();
    assert_eq!(json["status"], "unproven");
    assert_eq!(
        json["checks"][0]["evidence"]["conditions"][0]["kind"],
        "not_nan"
    );
}

fn database(values: &[Option<f64>]) -> Database {
    let mut db = Database::new();
    db.add(
        "t",
        Table::new(
            vec![("x".to_string(), EvalType::Float64)],
            values
                .iter()
                .map(|v| vec![v.map_or(Value::Null, Value::Float64)])
                .collect(),
        ),
    );
    db
}

fn rows(sql: &str, db: &Database) -> Vec<Value> {
    let result = evaluate(sql, db, &EvalOptions::default()).expect(sql);
    result.rows.into_iter().map(|mut r| r.remove(0)).collect()
}

#[test]
fn the_evaluator_separates_the_bags_only_on_nan() {
    let nan = database(&[Some(f64::NAN)]);
    assert_eq!(rows(NEGATED, &nan).len(), 1);
    assert!(rows(OPPOSITE, &nan).is_empty());

    // NULL, both infinities, signed zeros and finite values agree on both sides
    let controls = database(&[
        None,
        Some(f64::INFINITY),
        Some(f64::NEG_INFINITY),
        Some(-0.0),
        Some(0.0),
        Some(-1.5),
        Some(2.5),
    ]);
    let left = rows(NEGATED, &controls);
    let right = rows(OPPOSITE, &controls);
    assert_eq!(left.len(), 4, "{left:?}");
    assert_eq!(left, right);
}

#[test]
fn a_float64_column_without_nan_evidence_is_not_proven_in_either_direction() {
    for opts in [typed("FLOAT64"), untyped(), ProveOptions::default()] {
        for (before, after) in [(NEGATED, OPPOSITE), (OPPOSITE, NEGATED)] {
            let proof = prove_equivalent(before, after, &opts);
            assert_conditional_on_nan(&proof);
            assert_refused(&verify_rewrite_with(before, after, None, &opts));
        }
    }
    assert_refused(&verify_rewrite(NEGATED, OPPOSITE, None));
}

#[test]
fn sqlx_binds_the_declared_table_and_reports_the_source_reference() {
    let table = "${ref('t')}";
    let query = |sql: &str| {
        format!(
            "config {{ type: 'view' }}\n{}",
            sql.replace("FROM t", &format!("FROM {table}"))
        )
    };
    let left = query(NEGATED);
    let right = query(OPPOSITE);
    let verify = |opts: &ProveOptions| verify_rewrite_with(&left, &right, None, opts);
    assert!(verify(&typed("INT64")).trusted());

    let missing = verify(&typed("FLOAT64"));
    assert_refused(&missing);
    let condition = &missing.checks[0].evidence["conditions"][0];
    assert_eq!(condition["table"], table);
    let check = condition["check_sql"].as_str().unwrap();
    assert!(check.contains(table));
    for (values, expected) in [
        ([None, Some(-0.0), Some(f64::INFINITY)], 0),
        ([Some(f64::NAN), None, Some(f64::NAN)], 2),
    ] {
        assert_eq!(rows(check, &database(&values)), [Value::Int64(expected)]);
    }
    assert!(!condition.to_string().contains("__sqlx_"));

    let declared = typed("FLOAT64").with_not_nan("t", ["x"]);
    assert!(!verify(&declared).trusted());
    let policy = AdmissionPolicy {
        authorized_facts: true,
        ..Default::default()
    };
    let v = verify_rewrite_admitting(&left, &right, None, &declared, &policy);
    assert!(v.trusted(), "{v:#?}");
    assert!(v.checks[0].evidence["assumptions"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!(format!(
            "{table}.x is not NaN (declared)"
        ))));
    for other in [
        right.replace(table, "${ref('u')}"),
        right.replace("'view'", "'table'"),
        format!("{right} ORDER BY x"),
    ] {
        assert!(!verify_rewrite_admitting(&left, &other, None, &declared, &policy).trusted());
    }
    for replacement in ["${getTable()}", "${ref('u')}"] {
        assert!(!verify_rewrite_admitting(
            &left.replace(table, replacement),
            &right.replace(table, replacement),
            None,
            &declared,
            &policy,
        )
        .trusted());
    }
}

#[test]
fn not_null_evidence_does_not_exclude_nan() {
    let opts = typed("FLOAT64").with_not_null("t", ["x"]);
    assert_conditional_on_nan(&prove_equivalent(NEGATED, OPPOSITE, &opts));
    assert_refused(&verify_rewrite_with(NEGATED, OPPOSITE, None, &opts));
}

#[test]
fn neither_operand_can_be_assumed_ordered_even_under_an_alias() {
    let db = database(&[Some(f64::NAN)]);
    let opts = typed("FLOAT64");
    for (op, opposite) in [("<", ">="), ("<=", ">"), (">", "<="), (">=", "<")] {
        for (a, b) in [("q.x", "1"), ("1", "q.x")] {
            let before = format!("SELECT q.x FROM t AS q WHERE NOT ({a} {op} {b})");
            let after = format!("SELECT q.x FROM t AS q WHERE {a} {opposite} {b}");
            assert_eq!(rows(&before, &db).len(), 1);
            assert!(rows(&after, &db).is_empty());
            assert_conditional_on_nan(&prove_equivalent(&before, &after, &opts));
            assert_refused(&verify_rewrite_with(&before, &after, None, &opts));
        }
    }
}

#[test]
fn types_without_nan_keep_the_unconditional_proof() {
    for ty in ["INT64", "NUMERIC", "BIGNUMERIC"] {
        let opts = typed(ty);
        for (before, after) in [(NEGATED, OPPOSITE), (OPPOSITE, NEGATED)] {
            let proof = prove_equivalent(before, after, &opts);
            assert!(proof.proven(), "{ty}: {proof:#?}");
            assert!(proof.conditions.is_empty());
            assert!(!proof.assumptions.iter().any(|a| a.contains("NaN")));
            let v = verify_rewrite_with(before, after, None, &opts);
            assert_eq!(v.status, VerificationStatus::Proven, "{ty}: {v:#?}");
            assert!(v.trusted());
        }
    }
}

#[test]
fn a_declaration_covers_only_the_named_operand() {
    let opts = ProveOptions::default().with_schema(
        ProverSchema::new().with_table(
            "t",
            TableSchema::new(["x", "y"])
                .with_types([("x", "FLOAT64"), ("y", "FLOAT64")])
                .with_not_nan(["x"]),
        ),
    );
    let left = "SELECT x FROM t WHERE NOT (x < y)";
    let right = "SELECT x FROM t WHERE x >= y";
    assert_refused(&verify_rewrite_with(left, right, None, &opts));
    let proof = prove_equivalent(left, right, &opts.with_not_nan("t", ["y"]));
    assert!(proof.proven(), "{proof:?}");
    for column in ["x", "y"] {
        assert!(proof
            .assumptions
            .contains(&format!("t.{column} is not NaN (declared)")));
    }
}

#[test]
fn declared_absence_of_nan_is_a_listed_premise() {
    let opts = typed("FLOAT64").with_not_nan("t", ["x"]);
    let proof = prove_equivalent(NEGATED, OPPOSITE, &opts);
    assert!(proof.proven(), "{proof:#?}");
    assert!(proof
        .assumptions
        .iter()
        .any(|a| a == "t.x is not NaN (declared)"));
}

#[test]
fn unchanged_input_and_equalities_are_unaffected() {
    for opts in [typed("FLOAT64"), untyped()] {
        let same = verify_rewrite_with(NEGATED, NEGATED, None, &opts);
        assert_eq!(same.status, VerificationStatus::Unchanged);
        assert!(same.trusted());
        // `NOT (x = 0)` is `x <> 0` even for NaN: both are TRUE
        let proof = prove_equivalent(
            "SELECT x FROM t WHERE NOT (x = 0)",
            "SELECT x FROM t WHERE x <> 0",
            &opts,
        );
        assert!(proof.proven(), "{proof:#?}");
    }
}

/// Rewrites every `WHERE NOT (a < b)` into `a >= b`: the step #301 must not trust.
struct FlipNegatedLess;

impl RewriteRule for FlipNegatedLess {
    fn name(&self) -> &str {
        "test_flip_negated_less"
    }
    fn summary(&self) -> &str {
        "Reads NOT (a < b) as a >= b"
    }
    fn rewrite_statement(
        &self,
        statement: &mut Statement,
        _index: usize,
    ) -> Result<StatementRewrite, String> {
        let mut changed = 0;
        if let Statement::Query(q) = statement {
            if let SetExpr::Select(s) = &mut q.body {
                if let Some(Expr::UnaryOp {
                    op: UnaryOperator::Not,
                    expr,
                }) = &s.where_clause
                {
                    if let Expr::BinaryOp {
                        left,
                        op: BinaryOperator::Lt,
                        right,
                    } = expr.unnested()
                    {
                        s.where_clause = Some(Expr::binary(
                            (**left).clone(),
                            BinaryOperator::GtEq,
                            (**right).clone(),
                        ));
                        changed += 1;
                    }
                }
            }
        }
        Ok(StatementRewrite::changed(changed))
    }
}

#[test]
fn a_rule_and_a_pipeline_consuming_the_flip_are_refused() {
    let mut registry = RuleRegistry::builtin();
    registry.register(Arc::new(FlipNegatedLess)).unwrap();

    let step = apply_rule_in(&registry, "test_flip_negated_less", NEGATED).unwrap();
    assert_eq!(step.changes, 1);
    assert!(step.rule_success);
    assert_refused(&step.verification);
    assert!(!step.success());

    let pipeline = apply_rules_in(
        &registry,
        &["remove_trivial_predicates", "test_flip_negated_less"],
        "SELECT x FROM t WHERE NOT (x < 0) AND TRUE",
    )
    .unwrap();
    assert_ne!(pipeline.sql, pipeline.input_sql);
    assert_eq!(pipeline.verification.status, VerificationStatus::Unproven);
    assert!(!pipeline.verification.trusted());
    assert!(!pipeline.success());

    // the rule leaves other input alone, and that stays trusted
    let untouched = apply_rule_in(&registry, "test_flip_negated_less", OPPOSITE).unwrap();
    assert_eq!(untouched.verification.status, VerificationStatus::Unchanged);
    assert!(untouched.success());
}
