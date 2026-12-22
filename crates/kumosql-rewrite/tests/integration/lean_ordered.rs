//! Offline comparison certificates for experiments/check_lean.py.
use kumosql_prover::admission::{assess, Discharge, PremiseKind, ProofAssessment, ProofOutcome};
use kumosql_prover::{
    prove_equivalent, ConditionKind, EquivalenceStatus, ProveOptions, ProverSchema, TableSchema,
};
use kumosql_rewrite::{
    verify_rewrite_admitting, verify_rewrite_with, Admission, AdmissionPolicy, Verification,
    VerificationStatus,
};

fn term(a: &ProofAssessment) -> String {
    let outcome = match a.outcome {
        ProofOutcome::Unconditional => ".unconditional",
        ProofOutcome::Scoped => ".scoped",
        ProofOutcome::Conditional => ".conditional",
        ProofOutcome::WitnessedDifference => ".witness",
        ProofOutcome::Unresolved => ".unresolved",
    };
    let premises = a
        .premises
        .iter()
        .map(|p| match p.discharge {
            Discharge::Input => ".input",
            Discharge::Proved(_) => ".proved",
            Discharge::Scope => ".scope",
            Discharge::External if p.kind == PremiseKind::DeclaredFact => ".fact",
            Discharge::External => ".external",
        })
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "⟨{outcome},{},{},{},{},{},[{premises}]⟩",
        a.observation.names,
        a.observation.order_change_ignored,
        a.deterministic,
        a.deterministic_given_facts,
        a.missing.len()
    )
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Source {
    Known,
    Declared,
    Column,
    Computed,
}

impl Source {
    fn term(self) -> &'static str {
        match self {
            Self::Known => ".known",
            Self::Declared => ".declared",
            Self::Column => ".column",
            Self::Computed => ".opaqueExpr",
        }
    }

    fn expr(self, name: &str) -> String {
        if self == Self::Computed {
            format!("IEEE_DIVIDE(q.{name}, 0.0)")
        } else {
            format!("q.{name}")
        }
    }

    fn ty(self) -> &'static str {
        if self == Self::Known {
            "INT64"
        } else {
            "FLOAT64"
        }
    }
}

fn options(a: Source, b: Source) -> ProveOptions {
    let mut t = TableSchema::new(["x", "y"]).with_types([("x", a.ty()), ("y", b.ty())]);
    for (source, name) in [(a, "x"), (b, "y")] {
        match source {
            // A declaration about an input does not cover a computed NaN.
            Source::Declared | Source::Computed => t = t.with_not_nan([name]),
            Source::Column => t = t.with_not_null([name]),
            Source::Known => {}
        }
    }
    ProveOptions::default().with_schema(ProverSchema::new().with_table("t", t))
}

#[test]
#[ignore = "consumed by experiments/check_lean.py"]
fn replay_evidence() {
    for (status, name) in [
        (VerificationStatus::Unchanged, ".unchanged"),
        (VerificationStatus::Proven, ".proven"),
        (VerificationStatus::Failed, ".failed"),
        (VerificationStatus::PlannerChecked, ".plannerChecked"),
        (VerificationStatus::Unproven, ".unproven"),
    ] {
        let v = Verification::new(status, "test");
        println!(
            "LABEL example : bare {name} = {} := by decide +kernel",
            v.trusted()
        );
        for permitted in [false, true] {
            let decision = Admission {
                permitted,
                reasons: vec![],
            };
            println!(
                "LABEL example : trusted {name} {permitted} = {} := by decide +kernel",
                v.clone().with_admission(decision).trusted()
            );
        }
    }
    let sources = [
        Source::Known,
        Source::Declared,
        Source::Column,
        Source::Computed,
    ];
    for (tag, table) in [("NANSQL", "t"), ("NANX", r#"${ref("t")}"#)] {
        for a in sources {
            for b in sources {
                let opts = options(a, b);
                for (op, cmp, opposite) in [
                    ("lt", "<", ">="),
                    ("le", "<=", ">"),
                    ("gt", ">", "<="),
                    ("ge", ">=", "<"),
                    ("eq", "=", "<>"),
                    ("ne", "<>", "="),
                ] {
                    let (x, y) = (a.expr("x"), b.expr("y"));
                    let select = format!("SELECT q.x FROM {table} AS q WHERE");
                    let left = format!("{select} NOT ({x} {cmp} {y})");
                    let right = format!("{select} {x} {opposite} {y}");
                    let proof = prove_equivalent(&left, &right, &opts);
                    let gate = verify_rewrite_with(&left, &right, None, &opts);
                    let ok = proof.proven();
                    let evidence = &gate
                        .checks
                        .iter()
                        .find(|c| c.kind == "equivalence_proof")
                        .unwrap()
                        .evidence;
                    if gate.trusted() {
                        assert_eq!(
                            evidence["assumptions"],
                            serde_json::json!(proof.assumptions)
                        );
                    }
                    assert!(!evidence.values().any(|v| v.to_string().contains("__sqlx_")));
                    let conditions = evidence
                        .get("conditions")
                        .and_then(|v| v.as_array())
                        .map_or(&[][..], |v| v.as_slice());
                    assert_eq!(conditions.len(), proof.conditions.len());
                    assert!(matches!(
                        proof.status,
                        EquivalenceStatus::Proven | EquivalenceStatus::Unknown
                    ));
                    let mut missing = [false; 2];
                    for (condition, reported) in proof.conditions.iter().zip(conditions) {
                        let mut expected = serde_json::json!(condition);
                        expected["statement_index"] = serde_json::json!(0);
                        assert_eq!(reported, &expected);
                        assert_eq!(condition.kind, ConditionKind::NotNan);
                        assert_eq!(condition.table, table);
                        assert!(condition.check_sql.contains("IS_NAN("));
                        let index = match condition.columns[0].as_str() {
                            "x" => 0,
                            "y" => 1,
                            _ => panic!("unexpected column"),
                        };
                        assert!(!missing[index]);
                        missing[index] = true;
                    }
                    let used = ["x", "y"].map(|col| {
                        proof
                            .assumptions
                            .iter()
                            .any(|s| s == &format!("{table}.{col} is not NaN (declared)"))
                    });
                    println!("{tag} example : plan .{op} {} {} = ({ok}, ({}, {}), ({}, {})) := by decide +kernel",
                        a.term(), b.term(), used[0], used[1], missing[0], missing[1]);
                    let assessment = assess(&left, &right, &proof, &opts);
                    for authorized_facts in [false, true] {
                        for accept_error_scope in [false, true] {
                            let policy = AdmissionPolicy {
                                authorized_facts,
                                accept_error_scope,
                                authorized_column_types: false,
                            };
                            let v = verify_rewrite_admitting(&left, &right, None, &opts, &policy);
                            let permitted = v.trusted();
                            if !authorized_facts && !accept_error_scope {
                                assert_eq!(permitted, gate.trusted());
                            }
                            let record = &v.checks[0].evidence["proofs"][0];
                            assert_eq!(record["permitted"], permitted);
                            assert_eq!(record["premises"], serde_json::json!(assessment.premises));
                            assert!(!permitted || ok);
                            assert_eq!(
                                v.status,
                                if permitted {
                                    VerificationStatus::Proven
                                } else {
                                    VerificationStatus::Unproven
                                }
                            );
                            let p = format!("⟨{authorized_facts},{accept_error_scope}⟩");
                            println!("POLICY example : permits {p} {} = {permitted} := by decide +kernel",term(&assessment));
                            if a != Source::Computed && b != Source::Computed {
                                println!("FLIP{tag} example : ProofAdmission.flip {p} .{op} {} {} = {permitted} := by decide +kernel", a.term(), b.term());
                            }
                        }
                    }
                }
            }
        }
    }
}
