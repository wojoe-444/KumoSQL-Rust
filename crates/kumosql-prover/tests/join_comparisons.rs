use kumosql_prover::*;

const BASE: &str = "SELECT a.x FROM probes a";

fn check(left: &str, right: &str, schema: ProverSchema, proven: bool) {
    let opts = ProveOptions {
        counterexamples: false,
        ..Default::default()
    }
    .with_schema(schema);
    for (a, b) in [(left, right), (right, left)] {
        let r = prove_equivalent(a, b, &opts);
        assert_eq!(
            r.status,
            if proven {
                EquivalenceStatus::Proven
            } else {
                EquivalenceStatus::Unknown
            },
            "{a} vs {b}: {r:#?}"
        );
        assert!(r.conditions.is_empty(), "{a} vs {b}: {r:#?}");
    }
}

#[test]
fn collated_probe_can_match_two_ordinary_keys() {
    // One ABC probe matches both ABC and abc.
    for unique in [true, false] {
        let mut schema = ProverSchema::new();
        schema.add_table(
            "probes",
            TableSchema::new(["x"]).with_types([("x", "STRING")]),
        );
        let dim = TableSchema::new(["k"]).with_types([("k", "STRING")]);
        schema.add_table(
            "dim",
            if unique {
                dim.with_unique_key(["k"])
            } else {
                dim
            },
        );
        check(
            "SELECT a.x FROM probes a LEFT JOIN dim b ON COLLATE(a.x, 'und:ci') = b.k",
            BASE,
            schema,
            false,
        );
    }
}

const LEFT: &str = "SELECT a.x FROM probes a LEFT JOIN dim b ON a.x = b.k";
const INNER: &str = "SELECT a.x FROM probes a JOIN dim b ON a.x = b.k";

fn anti_schema(probe: &str, key: &str) -> ProverSchema {
    ProverSchema::new()
        .with_table("probes", TableSchema::new(["x"]).with_types([("x", probe)]))
        .with_table("dim", TableSchema::new(["k"]).with_types([("k", key)]))
}

#[test]
fn anti_join_keeps_representative_sensitive_groups() {
    // A STRING declaration permits und:ci. Å and a + combining ring can share
    // a group. With probes 1 and 2, either representative leaves one probe
    // unmatched, while the ungrouped input matches both.
    for derived in [
        "SELECT DISTINCT k, 1 AS m FROM dim",
        "SELECT k, 1 AS m FROM dim GROUP BY k",
    ] {
        let schema = anti_schema("INT64", "STRING");
        let anti = format!("{BASE} LEFT JOIN ({derived}) d ON LENGTH(d.k) = a.x WHERE d.m IS NULL");
        check(
            &anti,
            &format!("{BASE} WHERE NOT EXISTS (SELECT 1 FROM dim WHERE LENGTH(k) = a.x)"),
            schema.clone(),
            false,
        );
        check(
            &anti,
            &format!(
                "{BASE} WHERE NOT EXISTS (SELECT 1 FROM ({derived}) d WHERE LENGTH(d.k) = a.x)"
            ),
            schema,
            true,
        );
    }
}

#[test]
fn anti_join_checks_the_whole_match_before_removing_groups() {
    for derived in ["SELECT DISTINCT k FROM dim", "SELECT k FROM dim GROUP BY k"] {
        let anti = format!("{BASE} LEFT JOIN ({derived}) d ON a.x = d.k");
        let raw = format!("{BASE} WHERE NOT EXISTS (SELECT 1 FROM dim WHERE a.x = k");
        for ty in ["INT64", "STRING"] {
            check(
                &format!("{anti} WHERE d.k IS NULL"),
                &format!("{raw})"),
                anti_schema(ty, ty),
                true,
            );
        }
        // 'A' and 'a' can both match the probe. Removing the collation
        // in the residual distinguishes those spellings.
        let left = format!("{anti} AND COLLATE(d.k, '') = 'A' WHERE d.k IS NULL");
        let right = format!("{raw} AND COLLATE(k, '') = 'A')");
        let opts = ProveOptions {
            counterexamples: false,
            ..Default::default()
        }
        .with_schema(anti_schema("STRING", "STRING"));
        for (a, b) in [(&left, &right), (&right, &left)] {
            let r = prove_equivalent(a, b, &opts);
            assert_eq!(r.status, EquivalenceStatus::Unknown, "{r:#?}");
            // A separate retry can remove grouping if dim.k is unique.
            for c in r.conditions {
                assert_eq!(c.kind, ConditionKind::Unique);
                assert_eq!(c.table, "dim");
                assert_eq!(c.columns, ["k"]);
            }
        }
    }
}

fn keys(probe: &str, key: &str, unique: bool, required: bool) -> ProverSchema {
    let mut a = TableSchema::new(["x", "f"])
        .with_types([("x", probe), ("f", "FLOAT64")])
        .with_foreign_key(["x"], "dim", ["k"]);
    let mut b = TableSchema::new(["k"]).with_types([("k", key)]);
    if unique {
        b = b.with_unique_key(["k"]);
    }
    if required {
        a = a.with_not_null(["x"]);
    }
    ProverSchema::new()
        .with_table("probes", a)
        .with_table("dim", b)
}

#[test]
fn lossy_or_unknown_comparisons_do_not_admit_key_or_coverage_retries() {
    let n = 1_i64 << 53;
    assert_eq!(n as f64, (n + 1) as f64);
    assert_ne!(n as f64, (n - 1) as f64);
    for (probe, key) in [
        ("FLOAT64", "INT64"),
        ("INT64", "FLOAT64"),
        ("FLOAT64", "FLOAT64"),
        ("STRING", "STRING"),
        ("UNKNOWN", "UNKNOWN"),
        ("INT64", "NUMERIC"),
    ] {
        for unique in [true, false] {
            let schema = keys(probe, key, unique, true);
            for (a, b) in [(LEFT, BASE), (INNER, BASE), (LEFT, INNER)] {
                check(a, b, schema.clone(), false);
            }
        }
    }
    check(LEFT, BASE, ProverSchema::new(), false);
    let mut missing = keys("INT64", "INT64", true, true);
    missing.tables.get_mut("dim").unwrap().types.clear();
    check(LEFT, BASE, missing, false);
}

#[test]
fn inspect_actual_operands_before_simplifying() {
    for on in [
        "CAST(a.x AS FLOAT64) = b.k",
        "b.k = IF(TRUE, a.x, a.f)",
        "a.x = CASE WHEN TRUE THEN b.k ELSE a.f END",
        "a.x IS NOT DISTINCT FROM b.k",
    ] {
        let sql = format!("{BASE} LEFT JOIN dim b ON {on}");
        check(&sql, BASE, keys("INT64", "INT64", true, true), false);
    }
    let grouped =
        format!("{BASE} JOIN (SELECT k FROM dim GROUP BY k) b ON b.k = IF(TRUE, a.x, a.f)");
    let exists =
        format!("{BASE} WHERE EXISTS (SELECT 1 FROM dim b WHERE b.k = IF(TRUE, a.x, a.f))");
    check(
        &grouped,
        &exists,
        keys("INT64", "INT64", false, false),
        false,
    );
}

#[test]
fn join_removal_checks_both_bound_types_separately_from_the_key() {
    let authorized = AdmissionPolicy {
        authorized_facts: true,
        ..Default::default()
    };
    for (probe, ty) in [
        ("BIGINT", "INT64"),
        ("DATE", "DATE"),
        ("DECIMAL(12,2)", "NUMERIC"),
    ] {
        let opts = ProveOptions::default().with_schema(keys(probe, ty, true, false));
        let proof = prove_equivalent(LEFT, BASE, &opts);
        let assessment = assess(LEFT, BASE, &proof, &opts);
        assert_eq!(assessment.outcome, ProofOutcome::Conditional, "{proof:?}");
        for column in ["dim.k", "probes.x"] {
            assert!(
                assessment.premises.iter().any(|p| p.text
                    == format!("{column} holds {ty} values (declared type)")
                    && p.kind == PremiseKind::DeclaredType
                    && p.discharge == Discharge::Input),
                "{assessment:?}"
            );
        }
        assert!(!decide(&assessment, &AdmissionPolicy::default()).permitted);
        assert!(decide(&assessment, &authorized).permitted, "{assessment:?}");

        // A type premise that no longer matches the inputs must fail closed,
        // even if the caller authorizes every key in the catalog.
        for table in ["dim", "probes"] {
            let mut incomplete = opts.clone();
            incomplete
                .schema
                .as_mut()
                .unwrap()
                .tables
                .get_mut(table)
                .unwrap()
                .types
                .clear();
            let decision = proof.admission(LEFT, BASE, &incomplete, &authorized);
            assert!(!decision.permitted);
            assert!(decision
                .reasons
                .iter()
                .any(|r| r.code == AdmissionCode::ExternalPremise));
        }
    }
}

#[test]
fn coverage_and_multiplicity_are_independent() {
    let complete = keys("BIGINT", "INT64", true, true);
    check(INNER, BASE, complete.clone(), true);
    check(LEFT, INNER, complete, true);
    let nullable = keys("INT64", "INT64", true, false);
    check(LEFT, BASE, nullable.clone(), true);
    let duplicates = keys("INT64", "INT64", false, true);
    check(LEFT, INNER, duplicates.clone(), true);
    for (schema, missing) in [
        (nullable, ConditionKind::NotNull),
        (duplicates, ConditionKind::Unique),
    ] {
        let opts = ProveOptions {
            counterexamples: false,
            ..Default::default()
        }
        .with_schema(schema);
        for (a, b) in [(INNER, BASE), (BASE, INNER)] {
            let r = prove_equivalent(a, b, &opts);
            assert!(!r.proven());
            assert_eq!(r.conditions.len(), 1, "{r:#?}");
            assert_eq!(r.conditions[0].kind, missing);
        }
    }
}

#[test]
fn composite_comparisons_require_each_component() {
    let left = "SELECT a.x FROM probes a LEFT JOIN dim b ON b.j = a.y AND a.x = b.k";
    let inner = left.replace("LEFT JOIN", "JOIN");
    for (y, required) in [("INT64", true), ("FLOAT64", true), ("INT64", false)] {
        let mut a = TableSchema::new(["x", "y"])
            .with_types([("x", "INT64"), ("y", y)])
            .with_not_null(["x"])
            .with_foreign_key(["x", "y"], "dim", ["k", "j"]);
        if required {
            a = a.with_not_null(["y"]);
        }
        let b = TableSchema::new(["k", "j"])
            .with_types([("k", "INT64"), ("j", "INT64")])
            .with_unique_key(["k", "j"]);
        let schema = ProverSchema::new()
            .with_table("probes", a)
            .with_table("dim", b);
        // A new single-column uniqueness assumption could independently suffice.
        let opts = ProveOptions {
            counterexamples: false,
            conditional: false,
            ..Default::default()
        }
        .with_schema(schema);
        for (a, b, expected) in [
            (left, BASE, y == "INT64"),
            (&inner, BASE, y == "INT64" && required),
            (left, &inner, y == "INT64" && required),
            (LEFT, BASE, false),
        ] {
            let r = prove_equivalent(a, b, &opts);
            assert_eq!(r.proven(), expected, "{a} vs {b}: {r:#?}");
        }
    }
}

#[test]
fn coverage_requires_the_whole_predicate_on_a_preserved_child() {
    let schema = ProverSchema::new()
        .with_table(
            "probes",
            TableSchema::new(["x", "y"])
                .with_types([("x", "INT64"), ("y", "INT64")])
                .with_not_null(["x"])
                .with_foreign_key(["x", "x"], "dim", ["k", "k"]),
        )
        .with_table("dim", TableSchema::new(["k"]).with_types([("k", "INT64")]));
    // A repeated x -> k fact says nothing about y. An additional ON term
    // can exclude the only parent even when the FK holds.
    let left = "SELECT a.x, b.k FROM probes a LEFT JOIN dim b ON a.x=b.k AND a.y=b.k";
    check(left, &left.replace("LEFT JOIN", "JOIN"), schema, false);

    let schema = keys("INT64", "INT64", false, true).with_table(
        "seed",
        TableSchema::new(["id"]).with_types([("id", "INT64")]),
    );
    // An unmatched seed row supplies NULL for a.x despite its base declaration.
    let left =
        "SELECT s.id, b.k FROM (seed s LEFT JOIN probes a ON s.id=a.x) LEFT JOIN dim b ON a.x=b.k";
    check(
        left,
        &left.replace("LEFT JOIN dim", "JOIN dim"),
        schema,
        false,
    );
}

#[test]
fn semi_join_preserves_residual_coercion() {
    // With x = k = 2^53 and y = x + 1, IF returns FLOAT64 and rounds y to k.
    // The integer comparison in EXISTS instead rejects this probe.
    for unique in [true, false] {
        let dim = TableSchema::new(["k"]).with_types([("k", "INT64")]);
        let schema = ProverSchema::new()
            .with_table(
                "probes",
                TableSchema::new(["x", "y", "f"]).with_types([
                    ("x", "INT64"),
                    ("y", "INT64"),
                    ("f", "FLOAT64"),
                ]),
            )
            .with_table(
                "dim",
                if unique {
                    dim.with_unique_key(["k"])
                } else {
                    dim
                },
            );
        for derived in ["SELECT DISTINCT k FROM dim", "SELECT k FROM dim GROUP BY k"] {
            let join = |on: &str| format!("{BASE} JOIN ({derived}) d ON {on}");
            let exists = |on: &str| {
                format!("{BASE} WHERE EXISTS (SELECT 1 FROM (SELECT k FROM dim) d WHERE {on})")
            };
            let exact = "d.k=a.x AND a.y=d.k";
            check(&join(exact), &exists(exact), schema.clone(), true);
            for (on, predicate) in [
                ("d.k=a.x AND IF(TRUE,a.y,a.f)=d.k", exact),
                (
                    "d.k=CASE WHEN TRUE THEN a.y ELSE a.f END AND a.x=d.k",
                    exact,
                ),
                ("d.k=a.x AND IF(TRUE,a.y,a.f)=a.x", "d.k=a.x AND a.y=a.x"),
                ("d.k=a.x AND IF(TRUE,a.y,a.f)>d.k", "d.k=a.x AND a.y>d.k"),
            ] {
                check(&join(on), &exists(predicate), schema.clone(), false);
            }
        }
    }
}

#[test]
fn grouped_composite_requires_distinct_positions_in_either_orientation() {
    let schema = ProverSchema::new()
        .with_table(
            "probes",
            TableSchema::new(["x", "y"]).with_types([("x", "INT64"), ("y", "INT64")]),
        )
        .with_table(
            "dim",
            TableSchema::new(["k", "j"]).with_types([("k", "INT64"), ("j", "INT64")]),
        );
    for derived in [
        "SELECT DISTINCT k,j FROM dim",
        "SELECT k,j FROM dim GROUP BY k,j",
    ] {
        for (on, expected) in [
            ("d.k=a.x AND a.y=d.j", true),
            ("a.x=d.k AND d.j=a.y", true),
            ("d.k=a.x AND a.y=d.k", false),
        ] {
            // (k,j) = (1,1),(1,2) both match (x,y) = (1,1) in the last case.
            let join = format!("{BASE} JOIN ({derived}) d ON {on}");
            let exists =
                format!("{BASE} WHERE EXISTS (SELECT 1 FROM (SELECT k,j FROM dim) d WHERE {on})");
            check(&join, &exists, schema.clone(), expected);
        }
    }
}
