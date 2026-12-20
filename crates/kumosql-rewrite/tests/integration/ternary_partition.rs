//! Seeded SQLancer-style ternary logic partitioning, unsafe rewrite mutations, shrinking and replay
//! (issue #308). Offline and synthetic: `kumosql_eval` is the only engine; `kumosql_prover` and
//! `kumosql_rewrite` are checked against it. See `docs/ternary-partition-testing.md`.
//!
//! ```sh
//! cargo test -p kumosql-rewrite --test ternary_partition -j 2
//! cargo test -p kumosql-rewrite --test ternary_partition -j 2 -- --ignored --nocapture   # extended run
//! ```

#[path = "../ternary_partition/mod.rs"]
mod tlp;

use std::time::Duration;

use kumosql_eval::Value;
use tlp::classify::{
    classify, execute, nan_possible, prove, replay, Execution, FindingKind, ProverVerdict, Replay,
    NAN_ASSUMPTION,
};
use tlp::data::{date, numeric, Db, Ty};
use tlp::expr::{and, cmp, col, is_null, lit, not, or, BoolTest, CallKind, CmpOp, Expr};
use tlp::fixture::{load_regressions, Regression};
use tlp::oracle::{
    check_guard, check_tlp, original_sql, truth_counts, Partition, Source, Tlp, Variant,
};
use tlp::rng::Rng;
use tlp::rules::{apply_chain, Claim, KUMOSQL_PIPELINE, RULES};
use tlp::run::{check_step, reproduces, run_suite, shrink_finding, Budget, Case, Finding};
use tlp::shrink::{rows_are_minimal, shrink, ShrinkBudget, Subject};

const SMOKE_SEED: u64 = 308;
const TIMEOUT: Duration = Duration::from_secs(2);

fn t_row(i: Value, f: Value, s: Value, b: Value) -> Vec<Value> {
    vec![
        i,
        Value::Int64(0),
        f,
        numeric("1.5"),
        s,
        date(2000, 1, 1),
        b,
    ]
}

/// Three rows: an ordinary one, a NULL-heavy one and a NaN one, plus a duplicate of the first.
fn small_db() -> Db {
    let first = t_row(
        Value::Int64(1),
        Value::Float64(1.5),
        Value::str("a"),
        Value::Bool(true),
    );
    Db {
        t: vec![
            first.clone(),
            t_row(Value::Null, Value::Null, Value::Null, Value::Null),
            t_row(
                Value::Int64(2),
                Value::Float64(f64::NAN),
                Value::str("A"),
                Value::Bool(true),
            ),
            first,
        ],
        u: vec![],
    }
}

fn f_lt(x: f64) -> Expr {
    cmp(CmpOp::Lt, col("t", "f"), lit(Ty::Float, Value::Float64(x)))
}

// ---------------------------------------------------------------------------------------------------------
// The bounded offline smoke suite.
// ---------------------------------------------------------------------------------------------------------

#[test]
fn smoke_suite_is_clean_covers_every_family_and_all_three_truth_values() {
    let budget = Budget::smoke();
    let report = run_suite(SMOKE_SEED, &budget);
    let summary = serde_json::to_string_pretty(&report.to_json()).unwrap();
    println!("{summary}"); // shown with --nocapture: the machine-readable smoke report
    assert_eq!(
        report.stopped_by, "case_limit",
        "the smoke suite must finish its cases within budget\n{summary}"
    );
    let unexpected = report.unexpected();
    assert!(
        unexpected.is_empty(),
        "unexpected findings:\n{}",
        serde_json::to_string_pretty(&unexpected.iter().map(|f| f.to_json()).collect::<Vec<_>>())
            .unwrap()
    );

    // Every truth value of P occurs across the suite.
    assert!(
        report.truth.iter().all(|&n| n > 0),
        "truth values {:?}",
        report.truth
    );

    // Total predicates satisfy the identity; partial ones are classified as errors, never as a mismatch;
    // volatile ones are excluded.
    assert!(
        report.count(&report.tlp, "total", "holds") > 100,
        "{summary}"
    );
    assert_eq!(report.count(&report.tlp, "total", "violated"), 0);
    assert!(
        report.count(&report.tlp, "partial", "runtime_error") > 0,
        "{summary}"
    );
    assert_eq!(report.count(&report.tlp, "partial", "violated"), 0);
    assert!(
        report.count(&report.tlp, "volatile", "excluded_volatile") > 0,
        "{summary}"
    );
    for kind in ["total", "partial", "volatile"] {
        assert_eq!(
            report.count(&report.tlp, kind, "analysis_error"),
            0,
            "{summary}"
        );
    }
    // Guards make partial predicates total and agree wherever the original evaluates.
    assert!(
        report.guard.get("guarded_tlp_holds").copied().unwrap_or(0) > 0,
        "{summary}"
    );
    assert!(
        report
            .guard
            .get("rows_error_absorbed")
            .copied()
            .unwrap_or(0)
            > 0,
        "{summary}"
    );
    assert_eq!(
        report.guard.get("rows_disagreeing").copied().unwrap_or(0),
        0
    );

    for family in [
        "nested_boolean",
        "comparison",
        "null_test",
        "truth_test",
        "in_list",
        "between",
        "distinct_from",
        "like",
        "if",
        "coalesce",
        "safe_cast",
        "cast",
        "date",
        "float",
        "float_special",
        "numeric",
        "numeric_boundary",
        "null_literal",
        "string",
        "mixed_coercion",
        "partial",
        "volatile",
        "join_column",
        "source:left_join",
        "variant:distinct",
        "variant:count",
    ] {
        assert!(
            report.families.contains_key(family),
            "family {family} not covered\n{summary}"
        );
    }
    // Every rule runs; every mutant is detected somewhere; the KumoSQL pipeline is exercised.
    for rule in RULES
        .iter()
        .map(|r| r.name)
        .chain([KUMOSQL_PIPELINE, "tlp_identity"])
    {
        assert!(
            report.rules.contains_key(rule),
            "rule {rule} never ran\n{summary}"
        );
    }
    for rule in RULES.iter().filter(|r| r.claim == Claim::Mutant) {
        assert!(
            report.count(&report.rules, rule.name, "detected") > 0,
            "mutant {} never detected\n{summary}",
            rule.name
        );
        assert!(
            report.count(&report.rules, rule.name, "prover:refuted_replayed") > 0,
            "mutant {} never refuted by the prover\n{summary}",
            rule.name
        );
    }
    for rule in RULES.iter().filter(|r| r.truly_safe) {
        assert_eq!(
            report.count(&report.rules, rule.name, "detected"),
            0,
            "safe rule {} separated\n{summary}",
            rule.name
        );
    }
    assert!(
        report.count(&report.rules, KUMOSQL_PIPELINE, "verification:proven") > 0,
        "{summary}"
    );
}

#[test]
fn a_case_replays_from_its_seed_and_a_run_from_its_suite_seed() {
    let budget = Budget::smoke();
    for index in 0..25 {
        let seed = Rng::case_seed(SMOKE_SEED, index);
        let a = Case::generate(seed, &budget);
        let b = Case::generate(seed, &budget);
        assert_eq!(
            format!("{a:?}"),
            format!("{b:?}"),
            "NaN cells make PartialEq unusable here"
        );
        assert_eq!(a.pred.sql(), b.pred.sql());
    }
    let small = Budget {
        cases: 12,
        max_shrunk: 0,
        ..Budget::smoke()
    };
    assert_eq!(
        run_suite(11, &small).deterministic_json(),
        run_suite(11, &small).deterministic_json()
    );
    assert_ne!(
        format!("{:?}", Case::generate(Rng::case_seed(11, 0), &small)),
        format!("{:?}", Case::generate(Rng::case_seed(12, 0), &small))
    );
}

// ---------------------------------------------------------------------------------------------------------
// Positive and negative controls for the identity.
// ---------------------------------------------------------------------------------------------------------

#[test]
fn positive_control_hand_written_predicates_satisfy_the_identity_with_every_truth_value() {
    let dbs = [small_db(), Db::boundary()];
    let preds = [
        f_lt(2.0),
        not(cmp(CmpOp::Eq, col("t", "f"), col("t", "f"))),
        Expr::InList {
            e: Box::new(col("t", "i")),
            list: vec![lit(Ty::Int, Value::Int64(1)), lit(Ty::Int, Value::Null)],
            negated: true,
        },
        and(
            col("t", "b"),
            cmp(
                CmpOp::Ge,
                Expr::Cast {
                    e: Box::new(col("t", "s")),
                    ty: Ty::Date,
                    safe: true,
                },
                col("t", "d"),
            ),
        ),
        or(
            is_null(col("t", "n")),
            cmp(
                CmpOp::Gt,
                col("t", "i"),
                lit(Ty::Int, Value::Int64(i64::MAX)),
            ),
        ),
        Expr::IsBool {
            e: Box::new(cmp(
                CmpOp::Ne,
                col("t", "s"),
                lit(Ty::Str, Value::str("a ")),
            )),
            test: BoolTest::IsNotFalse,
        },
        Expr::If {
            c: Box::new(col("t", "b")),
            a: Box::new(f_lt(0.0)),
            b: Box::new(lit(Ty::Bool, Value::Null)),
            ty: Ty::Bool,
        },
    ];
    let mut truth = [0usize; 3];
    for pred in &preds {
        assert!(!pred.partial() && !pred.volatile());
        for db in &dbs {
            for variant in [Variant::Where, Variant::Distinct, Variant::Count] {
                for source in [Source::Table, Source::LeftJoin] {
                    assert_eq!(
                        check_tlp(source, variant, pred, db),
                        Tlp::Holds,
                        "{} {variant:?} {source:?}",
                        pred.sql()
                    );
                }
            }
            let c = truth_counts(Source::Table, pred, db).expect("total predicate evaluates");
            (0..3).for_each(|k| truth[k] += c[k]);
        }
    }
    assert!(truth.iter().all(|&n| n > 0), "{truth:?}");
}

#[test]
fn negative_control_each_mutant_is_separated_and_the_prover_refutes_it_with_a_replaying_witness() {
    let pred = or(f_lt(2.0), col("t", "b"));
    let start = Partition::tlp(Source::Table, Variant::Where, pred.clone());
    let dbs = [small_db()];
    for rule in [
        "drop_null_branch",
        "lost_duplicates",
        "negation_error",
        "duplicate_branch",
    ] {
        let steps = apply_chain(&start, &[rule]).expect("applies");
        let r = check_step(&steps[0], Source::Table, &pred, &dbs, TIMEOUT);
        assert_eq!(
            r.classified.outcome, "detected",
            "{rule}: {:?}",
            r.classified
        );
        assert_eq!(
            r.classified.prover, "refuted_replayed",
            "{rule}: {:?}",
            r.verdict
        );
        assert!(
            r.classified.findings.is_empty(),
            "{rule}: a mutant is no finding: {:?}",
            r.classified.findings
        );
    }
    // The dropped NULL branch needs a row where P is NULL; without one the mutant is undetected, not agreed.
    let no_null = Db {
        t: vec![small_db().t[0].clone()],
        u: vec![],
    };
    let steps = apply_chain(&start, &["drop_null_branch"]).unwrap();
    assert_eq!(
        execute(&steps[0].before, &steps[0].after, &[no_null]).difference,
        None
    );
}

#[test]
fn partial_predicates_are_classified_as_errors_and_guards_restore_the_identity() {
    let overflow = cmp(
        CmpOp::Gt,
        Expr::Arith {
            op: tlp::expr::ArithOp::Add,
            l: Box::new(col("t", "i")),
            r: Box::new(lit(Ty::Int, Value::Int64(1))),
            ty: Ty::Int,
        },
        lit(Ty::Int, Value::Int64(0)),
    );
    let bad_cast = cmp(
        CmpOp::Eq,
        Expr::Cast {
            e: Box::new(col("t", "s")),
            ty: Ty::Int,
            safe: false,
        },
        col("t", "j"),
    );
    let db = Db::boundary();
    for pred in [overflow, bad_cast] {
        assert!(pred.partial());
        match check_tlp(Source::Table, Variant::Where, &pred, &db) {
            Tlp::RuntimeError {
                side: "partitioned",
                ..
            } => {}
            other => panic!(
                "{}: expected a classified runtime error, got {other:?}",
                pred.sql()
            ),
        }
        let guarded = pred.guarded();
        assert_eq!(
            check_tlp(Source::Table, Variant::Where, &guarded, &db),
            Tlp::Holds,
            "{}",
            guarded.sql()
        );
        let g = check_guard(&pred, &guarded, &db);
        assert!(g.disagreements.is_empty(), "{:?}", g.disagreements);
        assert!(g.absorbed_errors > 0 && g.agreeing > 0, "{g:?}");
    }
}

#[test]
fn volatile_predicates_are_excluded_from_the_identity() {
    let rand = Expr::Call {
        name: "RAND_LT_HALF",
        args: vec![],
        ty: Ty::Bool,
        kind: CallKind::Volatile,
    };
    let pred = and(rand, col("t", "b"));
    assert!(pred.volatile());
    assert_eq!(
        check_tlp(Source::Table, Variant::Where, &pred, &small_db()),
        Tlp::ExcludedVolatile
    );
    // The exclusion does not rest on the static flag alone: the evaluator reports the query as nondeterministic.
    let sql = Partition::tlp(Source::Table, Variant::Where, pred).sql();
    assert_eq!(
        tlp::oracle::compare(
            &original_sql(Source::Table, Variant::Where),
            &sql,
            &small_db(),
            false
        ),
        Tlp::ExcludedNondeterministic(vec!["RAND".into()])
    );
}

// ---------------------------------------------------------------------------------------------------------
// Rewrites: the plausible unsafe rewrite marked safe, safe chains, the KumoSQL pipeline.
// ---------------------------------------------------------------------------------------------------------

#[test]
fn nan_blind_negation_is_caught_as_unsafe_marked_safe_not_as_a_false_proof() {
    let pred = and(f_lt(2.0), col("t", "b"));
    let start = Partition::tlp(Source::Table, Variant::Where, pred.clone());
    let steps = apply_chain(&start, &["nan_blind_negation"]).unwrap();
    assert!(
        steps[0].after.contains("(t.f >= 2.0)"),
        "{}",
        steps[0].after
    );
    let r = check_step(&steps[0], Source::Table, &pred, &[small_db()], TIMEOUT);
    // #301: the planted rule is unsafe, and the prover must leave it unproven.
    assert!(matches!(
        r.verdict,
        ProverVerdict::Unknown {
            timed_out: false,
            ..
        }
    ));
    assert_eq!(r.classified.prover, "unknown");
    assert_eq!(r.classified.findings, vec![FindingKind::UnsafeMarkedSafe]);
    let witness = r.classified.witness.as_ref().unwrap();
    assert!(witness.db.has_nan());

    // Without NaN in reach the same step agrees.
    let no_nan = Db {
        t: small_db()
            .t
            .into_iter()
            .filter(|row| !matches!(row[2], Value::Float64(x) if x.is_nan()))
            .collect(),
        u: vec![],
    };
    let r = check_step(&steps[0], Source::Table, &pred, &[no_nan], TIMEOUT);
    assert_eq!(r.classified.outcome, "agreed");
}

#[test]
fn safe_chains_and_the_kumosql_pipeline_preserve_the_partition() {
    let pred = or(and(f_lt(2.0), is_null(col("t", "s"))), not(col("t", "b")));
    let start = Partition::tlp(Source::LeftJoin, Variant::Where, pred.clone());
    let dbs = [small_db(), Db::boundary()];
    let chains: [&[&str]; 4] = [
        &["trivial_conjunct", "wrap_cte", KUMOSQL_PIPELINE],
        &["push_not_3vl", "is_true_filter", "reorder_branches"],
        &["is_true_filter", "trivial_conjunct", KUMOSQL_PIPELINE],
        &["merge_negative_and_null", "is_true_filter", "wrap_cte"],
    ];
    for chain in chains {
        let steps = apply_chain(&start, chain).unwrap_or_else(|| panic!("{chain:?} applies"));
        for step in &steps {
            let r = check_step(step, Source::LeftJoin, &pred, &dbs, TIMEOUT);
            assert!(
                r.classified.findings.is_empty(),
                "{chain:?} {}: {:?}",
                step.rule,
                r.classified
            );
            assert_eq!(r.classified.outcome, "agreed", "{chain:?} {}", step.rule);
            if step.rule == KUMOSQL_PIPELINE {
                assert_eq!(
                    step.verification.as_deref(),
                    Some("proven"),
                    "{}",
                    step.after
                );
                assert_ne!(
                    step.before, step.after,
                    "the pipeline removed the trivial conjunct"
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------
// The classifier keeps evaluator failures, false proofs and bad witnesses apart (planted verdicts).
// ---------------------------------------------------------------------------------------------------------

#[test]
fn classifier_distinguishes_false_proofs_bad_witnesses_and_evaluator_failures() {
    let pred = f_lt(2.0);
    let left = original_sql(Source::Table, Variant::Where);
    let right = format!("{left} WHERE {}", pred.sql());
    let db = small_db();
    let exec = execute(&left, &right, std::slice::from_ref(&db));
    assert!(exec.difference.is_some());
    let nan_on = |d: &Db| nan_possible(Source::Table, &pred, d);

    // A proof without assumptions that a database separates is a false proof.
    let proof = ProverVerdict::Proven {
        method: "planted".into(),
        assumptions: vec![],
    };
    let c = classify(Claim::Safe, false, &proof, None, &exec, &nan_on);
    assert!(c.findings.contains(&FindingKind::FalseProof), "{c:?}");
    let unfamiliar = ProverVerdict::Proven {
        method: "planted".into(),
        assumptions: vec!["runtime errors require an additional premise".into()],
    };
    let c = classify(Claim::Mutant, false, &unfamiliar, None, &exec, &nan_on);
    assert_eq!(c.findings, vec![FindingKind::NeedsReview]);
    // The same proof under the NaN assumption, separated on a NaN database, is not.
    let disclosed = ProverVerdict::Proven {
        method: "planted".into(),
        assumptions: vec![NAN_ASSUMPTION.into()],
    };
    let c = classify(Claim::Mutant, false, &disclosed, None, &exec, &nan_on);
    assert_eq!(
        (c.prover, c.findings.clone()),
        ("proven_under_violated_assumption", vec![])
    );
    // A valid conditional theorem still cannot excuse a separated trusted edit.
    let c = classify(Claim::Safe, true, &disclosed, None, &exec, &nan_on);
    assert_eq!(c.findings, vec![FindingKind::NeedsReview]);
    // Separated on a database without NaN, it is a false proof again.
    let no_nan = Db {
        t: vec![db.t[0].clone()],
        u: vec![],
    };
    let exec_no_nan = execute(&left, &format!("{left} WHERE FALSE"), &[no_nan]);
    let c = classify(
        Claim::Mutant,
        false,
        &disclosed,
        None,
        &exec_no_nan,
        &nan_on,
    );
    assert_eq!(c.findings, vec![FindingKind::FalseProof]);

    // A counterexample on which both sides agree is a bad witness.
    let agreeing = Ok(Db::default());
    let replayed = replay(&left, &right, &agreeing);
    assert!(matches!(replayed, Replay::Agrees(_)));
    let refuted = ProverVerdict::Refuted {
        witness: agreeing,
        method: "planted".into(),
    };
    let c = classify(
        Claim::Mutant,
        false,
        &refuted,
        Some(&replayed),
        &Execution::default(),
        &nan_on,
    );
    assert_eq!(
        (c.prover, c.findings.clone()),
        ("refuted_bad_witness", vec![FindingKind::BadWitness])
    );
    // An unloadable counterexample is unreplayable, not a bad witness.
    let unloadable = Err("STRING value in a INT64 column".to_string());
    let c = classify(
        Claim::Mutant,
        false,
        &ProverVerdict::Refuted {
            witness: unloadable.clone(),
            method: "planted".into(),
        },
        Some(&replay(&left, &right, &unloadable)),
        &Execution::default(),
        &nan_on,
    );
    assert_eq!(
        (c.prover, c.findings.clone()),
        ("refuted_unreplayable", vec![])
    );

    // SQL the evaluator rejects is an evaluator failure, kept apart from both.
    let exec = execute(&left, "SELECT t.missing FROM t", std::slice::from_ref(&db));
    let c = classify(
        Claim::Safe,
        false,
        &ProverVerdict::Unknown {
            reason: "planted".into(),
            timed_out: false,
        },
        None,
        &exec,
        &nan_on,
    );
    assert_eq!(
        (c.outcome, c.findings.clone()),
        ("inconclusive", vec![FindingKind::EvaluatorFailure])
    );

    // A trusted KumoSQL rewrite that a database without NaN separates is a false proof of the verification.
    let c = classify(
        Claim::Safe,
        true,
        &ProverVerdict::Unknown {
            reason: "planted".into(),
            timed_out: false,
        },
        None,
        &exec_no_nan,
        &nan_on,
    );
    assert_eq!(c.findings, vec![FindingKind::FalseProof]);
}

#[test]
fn witness_conversion_refuses_inexact_integer_to_float_coercion() {
    let convert = |i| {
        let row = indexmap::indexmap! { "f".into() => kumosql_prover::Value::Int(i) };
        tlp::classify::witness_db(&indexmap::indexmap! { "t".into() => vec![row] })
    };
    assert!(convert(i64::MIN).is_ok());
    assert!(convert(1_i64 << 53).is_ok());
    assert!(convert((1_i64 << 53) + 1).is_err());
    assert!(convert(i64::MAX).is_err());
}

#[test]
fn prover_counterexamples_are_replayed_as_typed_databases() {
    let pred = cmp(CmpOp::Lt, col("t", "d"), lit(Ty::Date, date(2024, 2, 29)));
    let start = Partition::tlp(Source::Table, Variant::Where, pred.clone());
    let steps = apply_chain(&start, &["drop_null_branch"]).unwrap();
    let verdict = prove(&steps[0].before, &steps[0].after, TIMEOUT);
    let ProverVerdict::Refuted { witness, .. } = &verdict else {
        panic!("{verdict:?}")
    };
    let db = witness.as_ref().expect("witness loads as typed t/u rows");
    assert!(
        matches!(
            replay(&steps[0].before, &steps[0].after, witness),
            Replay::Separates { .. }
        ),
        "{db:?}"
    );
}

// ---------------------------------------------------------------------------------------------------------
// Shrinking and retained regressions.
// ---------------------------------------------------------------------------------------------------------

#[test]
fn shrinking_keeps_the_failure_class_and_validity_and_reaches_a_minimal_database() {
    // A large NaN case for the planted rule: nested predicate, join source, many rows, a three-step chain.
    let pred = or(
        and(
            f_lt(2.0),
            cmp(CmpOp::Ne, col("t", "s"), lit(Ty::Str, Value::str("x"))),
        ),
        is_null(col("t", "d")),
    );
    let mut db = Db::boundary();
    db.t.extend(small_db().t);
    let subject = Subject {
        source: Source::LeftJoin,
        variant: Variant::Where,
        pred,
        chain: vec!["wrap_cte", "nan_blind_negation", "reorder_branches"],
        db,
    };
    let mut check = |s: &Subject| {
        reproduces(
            s,
            "nan_blind_negation",
            FindingKind::UnsafeMarkedSafe,
            TIMEOUT,
        )
        .is_some()
    };
    let before = subject.weight();
    let shrunk = shrink(
        subject,
        &mut check,
        ShrinkBudget {
            max_attempts: 3000,
            time: None,
        },
    );
    assert!(!shrunk.not_reproducible && !shrunk.exhausted, "{shrunk:?}");
    let s = &shrunk.subject;
    assert!(check(s), "the shrunk case keeps its class");
    assert_eq!(s.chain, vec!["nan_blind_negation"]);
    assert_eq!(s.source, Source::Table);
    assert_eq!(s.db.t.len(), 1, "one NaN row is enough: {:?}", s.db);
    assert!(s.db.u.is_empty());
    assert!(s.pred.size() < 5 && s.weight() < before, "{}", s.pred.sql());
    assert!(rows_are_minimal(s, &mut check));
    // Validity: the shrunk queries still run on the evaluator without analysis errors.
    let steps = apply_chain(
        &Partition::tlp(s.source, s.variant, s.pred.clone()),
        &s.chain,
    )
    .unwrap();
    assert!(execute(
        &steps[0].before,
        &steps[0].after,
        std::slice::from_ref(&s.db)
    )
    .analysis_errors
    .is_empty());
}

#[test]
fn shrinking_a_dropped_null_branch_keeps_a_row_on_which_the_predicate_is_null() {
    let pred = and(
        cmp(CmpOp::Lt, col("t", "i"), lit(Ty::Int, Value::Int64(2))),
        col("t", "b"),
    );
    let start = Subject {
        source: Source::Table,
        variant: Variant::Count,
        pred,
        chain: vec!["drop_null_branch"],
        db: Db::boundary(),
    };
    // The class to keep: the mutant is separated on the subject's database.
    let mut check = |s: &Subject| {
        let steps = apply_chain(
            &Partition::tlp(s.source, s.variant, s.pred.clone()),
            &s.chain,
        );
        steps
            .map(|st| {
                execute(&st[0].before, &st[0].after, std::slice::from_ref(&s.db))
                    .difference
                    .is_some()
            })
            .unwrap_or(false)
    };
    let shrunk = shrink(
        start,
        &mut check,
        ShrinkBudget {
            max_attempts: 2000,
            time: None,
        },
    );
    let s = &shrunk.subject;
    assert_eq!(s.db.t.len(), 1);
    assert_eq!(s.variant, Variant::Where);
    let counts = truth_counts(s.source, &s.pred, &s.db).unwrap();
    assert_eq!(
        counts,
        [0, 0, 1],
        "the surviving row makes P NULL: {} on {:?}",
        s.pred.sql(),
        s.db
    );
    assert!(rows_are_minimal(s, &mut check));
}

#[test]
fn shrinking_a_suite_finding_keeps_its_kind() {
    // The suite's own path: a planted finding from a generated case is shrunk by `shrink_finding`.
    let pred = or(
        f_lt(0.0),
        cmp(CmpOp::Lt, col("t", "j"), lit(Ty::Int, Value::Int64(-5))),
    );
    let subject = Subject {
        source: Source::Table,
        variant: Variant::Distinct,
        pred,
        chain: vec!["reorder_branches", "nan_blind_negation"],
        db: Db::boundary(),
    };
    let r = reproduces(
        &subject,
        "nan_blind_negation",
        FindingKind::UnsafeMarkedSafe,
        TIMEOUT,
    )
    .expect("reproduces");
    let finding = Finding {
        kind: FindingKind::UnsafeMarkedSafe,
        case_seed: 0,
        rule: "nan_blind_negation",
        planted: true,
        subject,
        left_sql: r.step.before.clone(),
        right_sql: r.step.after.clone(),
        prover: r.classified.prover.into(),
        assumptions: vec![],
        witness: None,
        note: String::new(),
        shrunk: None,
    };
    let shrunk = shrink_finding(&finding, &Budget::smoke());
    let info = shrunk.shrunk.as_ref().expect("shrunk");
    assert!(info.after < info.before && !info.exhausted, "{info:?}");
    assert_eq!(shrunk.kind, FindingKind::UnsafeMarkedSafe);
    assert!(shrunk.witness.as_ref().unwrap().0.has_nan());
    assert!(reproduces(
        &shrunk.subject,
        "nan_blind_negation",
        FindingKind::UnsafeMarkedSafe,
        TIMEOUT
    )
    .is_some());
}

#[test]
fn shrinking_is_bounded_by_attempts_so_a_slow_machine_reaches_the_same_case() {
    // The budgets that shrink suite findings and regenerate retained regressions have no wall-clock cap, so
    // a loaded machine cannot stop a shrink early at a different subject.
    assert_eq!(Budget::smoke().shrink_time, None);
    assert_eq!(Budget::extended_defaults().shrink_time, None);
    let start = Subject {
        source: Source::LeftJoin,
        variant: Variant::Count,
        pred: or(
            f_lt(0.0),
            cmp(CmpOp::Lt, col("t", "j"), lit(Ty::Int, Value::Int64(-5))),
        ),
        chain: vec!["wrap_cte", "reorder_branches", "nan_blind_negation"],
        db: Db::boundary(),
    };
    let run = |delay: Duration, max_attempts: usize| {
        let mut check = |s: &Subject| {
            std::thread::sleep(delay);
            s.db.has_nan() && s.chain.contains(&"nan_blind_negation")
        };
        let shrunk = shrink(
            start.clone(),
            &mut check,
            ShrinkBudget {
                max_attempts,
                time: None,
            },
        );
        // NaN cells make PartialEq unusable on the subject.
        (
            format!("{:?}", shrunk.subject),
            shrunk.attempts,
            shrunk.accepted,
            shrunk.exhausted,
        )
    };
    let fast = run(Duration::ZERO, 400);
    assert!(!fast.3, "{fast:?}");
    assert_eq!(run(Duration::from_millis(2), 400), fast);
    // Cut short by attempts, a slow check stops at the same place as a fast one.
    let cut = run(Duration::ZERO, 5);
    assert!(cut.3 && cut.1 == 5, "{cut:?}");
    assert_eq!(run(Duration::from_millis(2), 5), cut);
}

#[test]
fn retained_regressions_replay_exactly() {
    let regressions = load_regressions().expect("regressions.json parses strictly");
    assert!(!regressions.is_empty());
    for r in &regressions {
        r.replay().unwrap_or_else(|e| panic!("{}: {e}", r.id));
    }
}

#[test]
fn retained_regressions_are_found_again_from_their_seeds() {
    for r in load_regressions()
        .unwrap()
        .iter()
        .filter(|r| r.origin_seed.is_some())
    {
        let regenerated: Regression = r
            .regenerate_from_seed()
            .unwrap_or_else(|e| panic!("{}: {e}", r.id));
        assert_eq!(
            regenerated.left_sql, r.left_sql,
            "{}: re-run with KUMOSQL_TLP_PRINT_FIXTURE=1 to see the new record",
            r.id
        );
        assert_eq!(regenerated.right_sql, r.right_sql, "{}", r.id);
        assert_eq!(regenerated.tables, r.tables, "{}", r.id);
    }
}

// ---------------------------------------------------------------------------------------------------------
// The opt-in extended run.
// ---------------------------------------------------------------------------------------------------------

/// Thousands of cases under explicit budgets (see `Budget::extended` for the `KUMOSQL_TLP_*` variables).
/// `KUMOSQL_TLP_SEED` picks the suite seed; `KUMOSQL_TLP_REPORT=path` writes the JSON report to that path
/// (the only file this suite ever writes). Agreement is evidence only.
#[test]
#[ignore = "extended run: cargo test -p kumosql-rewrite --test ternary_partition -- --ignored --nocapture"]
fn extended_ternary_partition_run() {
    let seed = std::env::var("KUMOSQL_TLP_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(30_800);
    let budget = Budget::extended();
    let report = run_suite(seed, &budget);
    let mut json = report.to_json();
    json["budget"] = budget.to_json();
    let text = serde_json::to_string_pretty(&json).unwrap();
    if let Ok(path) = std::env::var("KUMOSQL_TLP_REPORT") {
        std::fs::write(&path, &text).expect("write the report");
        eprintln!("report written to {path}");
    } else {
        println!("{text}");
    }
    let known = load_regressions().unwrap();
    let unexpected: Vec<_> = report
        .unexpected()
        .into_iter()
        .filter(|f| !known.iter().any(|k| k.matches(f)))
        .collect();
    assert!(report.truth.iter().all(|&n| n > 0));
    assert!(
        unexpected.is_empty(),
        "{} unexpected finding(s); see the report",
        unexpected.len()
    );
}

// Feed the same SQL generators and mutations as the smoke suite to Lean.
// The output contains group IDs and comparison classes, never SQL text.
#[test]
#[ignore = "run with experiments/check_lean.py"]
fn lean_partition_replay() {
    use kumosql_eval::{evaluate, group_key, EvalOptions};
    let mut sample = small_db();
    for x in [2.0, 3.0] {
        sample.t.push(t_row(
            Value::Int64(3),
            Value::Float64(x),
            Value::Null,
            Value::Bool(false),
        ));
    }
    // Duplicate matches coexist with padded rows and a NULL join key.
    sample.u = vec![vec![Value::Int64(1), Value::str("a")]; 2];
    for data in [Db::default(), sample] {
        let db = data.database();
        let execute = |sql: &str| {
            let result = evaluate(sql, &db, &EvalOptions::default())
                .unwrap_or_else(|_| panic!("partition execution failed"));
            assert!(result.deterministic);
            result
        };
        for source in [Source::Table, Source::LeftJoin] {
            let original = execute(&original_sql(source, Variant::Where));
            let key = |row: &[Value]| row.iter().map(group_key).collect::<Vec<_>>();
            let keys: Vec<_> = original.rows.iter().map(|r| key(r)).collect();
            let id = |row: &[Value]| {
                let k = key(row);
                keys.iter()
                    .position(|x| *x == k)
                    .expect("new row in rewrite")
            };
            let input = original
                .rows
                .iter()
                .map(|row| {
                    let class = match row[2] {
                        Value::Null => "null",
                        Value::Float64(f) if f.is_nan() => "unordered",
                        Value::Float64(f) if f < 2.0 => "lt",
                        Value::Float64(f) if f > 2.0 => "gt",
                        Value::Float64(_) => "eq",
                        _ => panic!("unexpected comparison type"),
                    };
                    format!("({}, .{class})", id(row))
                })
                .collect::<Vec<_>>()
                .join(", ");
            let bag = |sql: &str| {
                let result = execute(sql);
                assert!(original.columns == result.columns);
                let mut ids = result.rows.iter().map(|row| id(row)).collect::<Vec<_>>();
                ids.sort_unstable();
                ids
            };
            let partition = |variant| Partition::tlp(source, variant, f_lt(2.0));
            let start = partition(Variant::Where);
            let count = execute(&partition(Variant::Count).sql());
            let [Value::Int64(n)] = count.rows[0].as_slice() else {
                panic!("invalid count result");
            };
            assert_eq!(count.rows.len(), 1);
            let mut output = vec![
                bag(&start.sql()),
                bag(&partition(Variant::Distinct).sql()),
                vec![usize::try_from(*n).unwrap()],
            ];
            for rule in [
                "drop_null_branch",
                "lost_duplicates",
                "negation_error",
                "duplicate_branch",
                "nan_blind_negation",
                "push_not_3vl",
                "merge_negative_and_null",
                "is_true_filter",
                "reorder_branches",
                "trivial_conjunct",
                "wrap_cte",
            ] {
                let mut p = start.clone();
                if rule == "push_not_3vl" {
                    // Make the safe push applicable without changing the truth table.
                    p = Partition::tlp(source, Variant::Where, not(not(f_lt(2.0))));
                }
                let steps = apply_chain(&p, &[rule]).expect("rule did not apply");
                output.push(bag(&steps[0].after));
            }
            println!("TLP example : Ternary.replay [{input}] = {output:?} := by decide");
        }
    }
}
