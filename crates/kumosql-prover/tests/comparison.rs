use kumosql_prover::comparison::{
    compare, composite_bound, Domain::*, Guarantee, NullPair, Relation::*, Transform::*,
};

fn violation(g: Guarantee) {
    assert!(
        matches!(g, Guarantee::Violated(witness) if !witness.is_empty()),
        "{g:?}"
    );
}

#[test]
fn transfer_requires_the_right_direction() {
    for op in [
        Rename(Int64),
        Widen {
            from: Int64,
            to: Numeric,
        },
        Widen {
            from: Numeric,
            to: BigNumeric,
        },
        Widen {
            from: Int64,
            to: BigNumeric,
        },
    ] {
        let t = op.transfer();
        assert!(
            t.preserves.established() && t.reflects.established() && t.null_faithful.established()
        );
    }
    for op in [
        LowerBinaryString,
        DateOfUtcTimestamp,
        CoalesceInt64Zero,
        RoundNumericToUnits,
        ConcatBinaryStrings,
        Int64ToFloat64,
    ] {
        let t = op.transfer();
        assert!(t.preserves.established());
        violation(t.reflects);
    }
    violation(CoalesceInt64Zero.transfer().null_faithful);
    for op in [
        Rename(Unknown),
        Widen {
            from: Numeric,
            to: Int64,
        },
        Widen {
            from: Int64,
            to: Float64,
        },
    ] {
        assert!(matches!(op.transfer().reflects, Guarantee::Unknown(_)));
    }
}

#[test]
fn original_key_orientation_and_effective_type_matter() {
    let n = 1_i64 << 53;
    assert_eq!(n as f64, (n + 1) as f64);
    for relation in [SqlEquality, NullSafeEquality] {
        let key = compare(Int64, Float64, Float64, relation);
        let probe = compare(Float64, Int64, Float64, relation);
        violation(key.reflects_identity);
        violation(probe.reflects_identity);
        violation(key.at_most_one_group);
        assert!(probe.at_most_one_group.established());
        assert!(key.coverage_compatible.established());
        for (k, p) in [(Int64, Numeric), (Numeric, Int64)] {
            let exact = compare(k, p, Numeric, relation);
            assert!(exact.at_most_one_group.established() && exact.reflects_identity.established());
            assert!(exact.coverage_compatible.established());
            assert!(!compare(k, p, Int64, relation)
                .reflects_identity
                .established());
        }
    }
    assert!(!compare(Int64, Numeric, Numeric, ResultIdentity)
        .reflects_identity
        .established());
}

#[test]
fn grouping_and_result_identity_are_different_observations() {
    let binary = compare(BinaryString, UndCiString, UndCiString, SqlEquality);
    violation(binary.at_most_one_group);
    let ci = compare(UndCiString, BinaryString, UndCiString, SqlEquality);
    assert!(ci.at_most_one_group.established());
    violation(ci.reflects_identity);
    let observed = |relation| compare(UndCiString, UndCiString, UndCiString, relation);
    violation(observed(Grouping).reflects_identity);
    assert!(observed(ResultIdentity).reflects_identity.established());
    assert_eq!(SqlEquality.two_nulls(), NullPair::SqlUnknown);
    assert_eq!(SqlEquality.one_null(), NullPair::SqlUnknown);
    let float = |relation| compare(Float64, Float64, Float64, relation);
    violation(float(SqlEquality).coverage_compatible);
    for relation in [NullSafeEquality, Grouping, ResultIdentity] {
        assert_eq!(relation.two_nulls(), NullPair::Matches);
        assert_eq!(relation.one_null(), NullPair::Different);
        assert!(float(relation).coverage_compatible.established());
    }
}

#[test]
fn no_missing_domains_or_key_components() {
    for (k, p, e) in [
        (Unknown, Unknown, Unknown),
        (Int64, Unknown, Int64),
        (Unknown, Int64, Int64),
        (Int64, Int64, Unknown),
        (Bool, Int64, Int64),
    ] {
        let g = compare(k, p, e, SqlEquality);
        for result in [
            g.reflects_identity,
            g.at_most_one_group,
            g.coverage_compatible,
        ] {
            assert!(matches!(result, Guarantee::Unknown(_)));
        }
    }
    let good = Some(compare(Int64, Numeric, Numeric, SqlEquality));
    let bad = Some(compare(Int64, Float64, Float64, SqlEquality));
    assert!(composite_bound(&[good, good]).established());
    for parts in [&[][..], &[good, None], &[bad, good]] {
        assert!(matches!(composite_bound(parts), Guarantee::Unknown(_)));
    }
}
