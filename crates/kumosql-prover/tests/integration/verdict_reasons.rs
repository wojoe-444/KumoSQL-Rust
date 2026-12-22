//! Every unknown carries a typed reason, a location and a resolution; a report that compares two
//! byte-identical sources proves them by reflexivity (`EquivalenceResult::reflexive`), while the
//! prover itself keeps them unknown when it cannot prove them.
use std::time::Duration;

use kumosql_prover::{
    prove_equivalent, prove_statements, AdmissionPolicy, EquivalenceResult, EquivalenceStatus,
    ProveOptions, ProverSchema, ResolutionKind, TableSchema, UnknownReasonCode,
    IDENTICAL_SOURCE_PREMISE,
};

fn bare() -> ProveOptions {
    // no counterexample search and no conditions: a pair that differs stays unknown
    ProveOptions {
        counterexamples: false,
        conditional: false,
        ..ProveOptions::default()
    }
}

fn assert_complete(result: &EquivalenceResult, what: &str) {
    assert_eq!(
        result.status,
        EquivalenceStatus::Unknown,
        "{what}: {result:#?}"
    );
    let reason = result
        .unknown_reason
        .as_ref()
        .unwrap_or_else(|| panic!("{what}: unknown without a reason: {result:#?}"));
    assert!(!reason.code.as_str().is_empty(), "{what}");
    assert!(
        !reason.location.scope.trim().is_empty(),
        "{what}: {reason:#?}"
    );
    assert!(
        !reason.resolution.detail.trim().is_empty(),
        "{what}: {reason:#?}"
    );
    if reason.resolution.kind == ResolutionKind::ProverRule {
        assert!(
            reason
                .resolution
                .rule_family
                .as_deref()
                .is_some_and(|f| !f.is_empty()),
            "{what}: a missing rule names its family: {reason:#?}"
        );
    }
    let json = serde_json::to_value(result).unwrap();
    assert_eq!(json["unknown_reason"]["code"], reason.code.as_str());
}

#[test]
fn identical_sources_are_proven_by_reflexivity_in_reports() {
    let sources = [
        "SELECT a FROM t WHERE b = 1",
        // nondeterministic values and row selection
        "SELECT RAND() AS x",
        "SELECT a FROM t LIMIT 1",
        "SELECT ROW_NUMBER() OVER (ORDER BY b) AS n, a FROM t",
        "SELECT CURRENT_TIMESTAMP() AS now, a FROM t",
        // a routine the prover cannot see into
        "SELECT my_ds.f(a) AS v FROM t",
        // does not parse
        "SELECT a FROM t WHERE (",
        // masked templates, including a dynamic expression and an ambiguous one
        "SELECT a FROM t ${when(incremental(), \"WHERE x > 1\")}",
        "config { type: \"table\" }\nSELECT ${self()}.a FROM ${ref(\"t\")}",
        // more than one statement
        "SELECT 1 AS x; SELECT RAND() AS y",
        "UPDATE t SET a = CAST(RAND() * 10 AS INT64) WHERE TRUE",
        "",
    ];
    for sql in sources {
        for options in [ProveOptions::default(), bare()] {
            for attempt in [
                prove_equivalent(sql, sql, &options),
                prove_statements(sql, sql, &options),
            ] {
                // the prover itself never turns an unproven pair into a proof
                if attempt.status == EquivalenceStatus::Unknown {
                    assert!(attempt.unknown_reason.is_some(), "{sql:?}: {attempt:#?}");
                }
                let result = EquivalenceResult::reflexive(attempt, sql, sql);
                assert_eq!(
                    result.status,
                    EquivalenceStatus::Proven,
                    "{sql:?}: {result:#?}"
                );
                assert!(result.unknown_reason.is_none());
                assert!(!result.timed_out);
            }
        }
    }
}

#[test]
fn identical_text_discloses_that_it_says_nothing_about_two_executions() {
    let sql = "SELECT RAND() AS x";
    let options = ProveOptions::default();
    let attempt = prove_equivalent(sql, sql, &options);
    assert_eq!(attempt.status, EquivalenceStatus::Unknown);
    let result = EquivalenceResult::reflexive(attempt, sql, sql);
    assert_eq!(result.proof_method.as_deref(), Some("identical"));
    assert!(result
        .assumptions
        .iter()
        .any(|a| a == IDENTICAL_SOURCE_PREMISE));
    assert!(IDENTICAL_SOURCE_PREMISE.contains("nondeterministic"));
    // a proof about the text is no permission to treat the query as stable
    let admission = result.admission(sql, sql, &options, &AdmissionPolicy::default());
    assert!(!admission.permitted, "{admission:?}");
    let admission = result.admission(
        sql,
        sql,
        &options,
        &AdmissionPolicy {
            authorized_facts: true,
            accept_error_scope: true,
            authorized_column_types: false,
        },
    );
    assert!(!admission.permitted, "{admission:?}");
    // a query that is deterministic on its own is not blocked by the extra premise
    let sql = "SELECT a FROM t";
    let result = prove_equivalent(sql, sql, &options);
    assert!(result.proven());
}

#[test]
fn different_text_is_not_rescued_by_the_identity_rule() {
    let result = prove_equivalent("SELECT RAND() AS x", "SELECT RAND() AS y", &bare());
    assert_complete(&result, "volatile pair");
    assert_eq!(
        result.unknown_reason.unwrap().code,
        UnknownReasonCode::Nondeterministic
    );
    // whitespace is a different source; the ordinary proof still applies
    assert!(prove_equivalent("SELECT a  FROM t", "SELECT a FROM t", &bare()).proven());
}

struct Case {
    what: &'static str,
    left: &'static str,
    right: &'static str,
    code: UnknownReasonCode,
    family: Option<&'static str>,
}

fn cases() -> Vec<Case> {
    let rule = |what, left, right, family| Case {
        what,
        left,
        right,
        code: UnknownReasonCode::MissingRule,
        family: Some(family),
    };
    vec![
        rule(
            "filter above an aggregate",
            "SELECT k2, c FROM (SELECT k + 1 AS k2, COUNT(*) AS c FROM t GROUP BY k + 1) WHERE k2 > 1",
            "SELECT k + 1 AS k2, COUNT(*) AS c FROM t WHERE k + 1 > 1 GROUP BY k + 1",
            "filter on a grouping key above an aggregate",
        ),
        rule(
            "filter above an aggregating CTE",
            "WITH g AS (SELECT k + 1 AS k2, COUNT(*) AS c FROM t GROUP BY k + 1) SELECT k2, c FROM g WHERE k2 > 1",
            "SELECT k + 1 AS k2, COUNT(*) AS c FROM t WHERE k + 1 > 1 GROUP BY k + 1",
            "filter on a grouping key above an aggregate",
        ),
        rule(
            "union branch dropped",
            "SELECT a FROM t UNION ALL SELECT a FROM u",
            "SELECT a FROM t",
            "set operation rewrite",
        ),
        rule(
            "semi join",
            "SELECT a FROM t WHERE a IN (SELECT a FROM u)",
            "SELECT t.a FROM t JOIN u ON t.a = u.a",
            "semi-join and subquery decorrelation",
        ),
        rule(
            "distinct and group by",
            "SELECT DISTINCT a, b FROM t",
            "SELECT a, b FROM t GROUP BY a, b HAVING COUNT(*) > 0",
            "DISTINCT and GROUP BY interchange",
        ),
        rule(
            "outer join dropped",
            "SELECT t.a FROM t LEFT JOIN u ON t.a = u.a",
            "SELECT a FROM t",
            "outer join reordering or elimination",
        ),
        rule(
            "inner join dropped",
            "SELECT t.a FROM t JOIN u ON t.a = u.a",
            "SELECT a FROM t",
            "inner join reordering or elimination",
        ),
        rule(
            "window against aggregate",
            "SELECT a, SUM(b) OVER (PARTITION BY a) AS s FROM t",
            "SELECT a, SUM(b) AS s FROM t GROUP BY a",
            "window function rewrite",
        ),
        rule(
            "different relations",
            "SELECT a FROM t",
            "SELECT a FROM u",
            "relation substitution",
        ),
        rule(
            "different aggregate",
            "SELECT k, SUM(v) AS s FROM t GROUP BY k",
            "SELECT k, MAX(v) AS s FROM t GROUP BY k",
            "aggregate function rewrite",
        ),
        rule(
            "different scalar function",
            "SELECT UPPER(a) AS a FROM t",
            "SELECT LOWER(a) AS a FROM t",
            "scalar function rewrite",
        ),
        rule(
            "same shape, different predicate",
            "SELECT a FROM t WHERE b > 1",
            "SELECT a FROM t WHERE b > 2",
            "expression equivalence beyond the predicate solver",
        ),
        Case {
            what: "unparseable left",
            left: "SELECT a FROM t WHERE (",
            right: "SELECT a FROM t",
            code: UnknownReasonCode::ParseError,
            family: None,
        },
        Case {
            what: "limit without order",
            left: "SELECT a FROM t LIMIT 1",
            right: "SELECT a FROM t LIMIT 2",
            code: UnknownReasonCode::Nondeterministic,
            family: None,
        },
        Case {
            what: "window with ties",
            left: "SELECT ROW_NUMBER() OVER (ORDER BY b) AS n FROM t",
            right: "SELECT ROW_NUMBER() OVER (ORDER BY b DESC) AS n FROM t",
            code: UnknownReasonCode::Nondeterministic,
            family: None,
        },
        Case {
            what: "different masked templates",
            left: "SELECT a FROM t ${when(incremental(), \"WHERE x > 1\")}",
            right: "SELECT a FROM t ${when(incremental(), \"WHERE x > 2\")}",
            code: UnknownReasonCode::MaskedTemplate,
            family: None,
        },
        Case {
            what: "sqlx blocks differ",
            left: "config { type: \"table\" }\nSELECT a FROM t",
            right: "config { type: \"view\" }\nSELECT a FROM t",
            code: UnknownReasonCode::StatementMismatch,
            family: None,
        },
    ]
}

#[test]
fn every_unknown_in_the_corpus_has_a_code_a_location_and_a_resolution() {
    let mut seen = std::collections::BTreeSet::new();
    for case in cases() {
        let result = prove_equivalent(case.left, case.right, &bare());
        assert_complete(&result, case.what);
        let reason = result.unknown_reason.as_ref().unwrap();
        assert_eq!(reason.code, case.code, "{}: {reason:#?}", case.what);
        if let Some(family) = case.family {
            assert_eq!(
                reason.resolution.rule_family.as_deref(),
                Some(family),
                "{}: {reason:#?}",
                case.what
            );
        }
        // the free-text reason stays
        assert!(!result.reason.is_empty(), "{}", case.what);
        seen.insert(reason.code);
        // the same pair through the script entry point
        let script = prove_statements(case.left, case.right, &bare());
        assert_complete(&script, case.what);
    }
    assert!(seen.len() >= 5, "{seen:?}");
}

#[test]
fn a_missing_rule_points_at_the_place_the_queries_differ() {
    let result = prove_equivalent(
        "SELECT k2, c FROM (SELECT k + 1 AS k2, COUNT(*) AS c FROM t GROUP BY k + 1) WHERE k2 > 1",
        "SELECT k + 1 AS k2, COUNT(*) AS c FROM t WHERE k + 1 > 1 GROUP BY k + 1",
        &bare(),
    );
    let reason = result.unknown_reason.unwrap();
    assert!(reason.location.scope.contains("outer WHERE"), "{reason:#?}");
    assert!(reason.location.left_fragment.is_some(), "{reason:#?}");
    let result = prove_equivalent(
        "WITH d AS (SELECT a FROM t WHERE b > 1) SELECT a FROM d",
        "WITH d AS (SELECT a FROM t WHERE b > 2) SELECT a FROM d",
        &bare(),
    );
    let reason = result.unknown_reason.unwrap();
    assert!(reason.location.scope.contains("CTE `d`"), "{reason:#?}");
    assert!(reason.location.scope.contains("WHERE"), "{reason:#?}");
}

#[test]
fn locations_never_carry_literals() {
    let result = prove_equivalent(
        "SELECT a FROM t WHERE email = 'ada@example.com' AND n > 424242",
        "SELECT a FROM t WHERE email = 'grace@example.com' AND n > 515151",
        &bare(),
    );
    let reason = result.unknown_reason.unwrap();
    let json = serde_json::to_string(&reason).unwrap();
    for secret in ["ada", "grace", "424242", "515151", "example.com"] {
        assert!(!json.contains(secret), "{json}");
    }
    assert!(json.contains('?'), "{json}");
}

#[test]
fn missing_schema_timeout_and_declarations_are_told_apart() {
    // a column the declared table does not have
    let schema = ProverSchema::new().with_table("t", TableSchema::new(["a"]));
    let options = ProveOptions {
        schema: Some(schema),
        ..bare()
    };
    let result = prove_equivalent(
        "SELECT t.z FROM t",
        "SELECT t.z FROM t WHERE TRUE",
        &options,
    );
    assert_complete(&result, "missing column");
    let reason = result.unknown_reason.unwrap();
    assert_eq!(reason.code, UnknownReasonCode::MissingSchema);
    assert_eq!(reason.resolution.kind, ResolutionKind::SchemaColumn);

    let result = prove_equivalent(
        "SELECT a FROM t WHERE b > 1",
        "SELECT a FROM t WHERE b > 2",
        &ProveOptions {
            timeout: Some(Duration::ZERO),
            ..bare()
        },
    );
    assert_complete(&result, "timeout");
    assert!(result.timed_out);
    let reason = result.unknown_reason.unwrap();
    assert_eq!(reason.code, UnknownReasonCode::Timeout);
    assert_eq!(reason.resolution.kind, ResolutionKind::RaiseLimit);

    // a pair that holds under a unique key: the declaration to add is the resolution
    let result = prove_equivalent(
        "SELECT a FROM orders WHERE b IS NOT NULL",
        "SELECT a FROM orders",
        &ProveOptions {
            counterexamples: false,
            ..ProveOptions::default()
        },
    );
    assert_complete(&result, "conditions");
    let reason = result.unknown_reason.unwrap();
    assert_eq!(reason.code, UnknownReasonCode::MissingDeclaration);
    assert_eq!(reason.resolution.kind, ResolutionKind::Declaration);
    assert!(reason.resolution.detail.contains("orders"), "{reason:#?}");

    // an exact sequence comparison needs an ORDER BY
    let result = prove_equivalent(
        "SELECT a FROM t",
        "SELECT a FROM t WHERE TRUE",
        &ProveOptions {
            ignore_row_order: false,
            ..bare()
        },
    );
    assert_complete(&result, "order");
    assert_eq!(
        result.unknown_reason.unwrap().code,
        UnknownReasonCode::InvalidRequest
    );
}

#[test]
fn scripts_name_the_statement() {
    let result = prove_statements(
        "SELECT 1 AS x; SELECT a FROM t WHERE b > 1",
        "SELECT 1 AS x; SELECT a FROM t WHERE b > 2",
        &bare(),
    );
    assert_complete(&result, "script");
    let reason = result.unknown_reason.unwrap();
    assert!(
        reason.location.scope.starts_with("statement 2"),
        "{reason:#?}"
    );

    let result = prove_statements("SELECT 1; SELECT 2", "SELECT 1", &bare());
    assert_complete(&result, "statement count");
    assert_eq!(
        result.unknown_reason.unwrap().code,
        UnknownReasonCode::StatementMismatch
    );
}

#[test]
fn containment_unknowns_carry_a_reason_too() {
    use kumosql_prover::{check_containment, ContainmentStatus};

    let unparseable = check_containment("SELECT a FROM t WHERE (", "SELECT a FROM t", None);
    assert_eq!(unparseable.status, ContainmentStatus::Unknown);
    let reason = unparseable.unknown_reason.as_ref().expect("a reason");
    assert_eq!(reason.code, UnknownReasonCode::ParseError);
    assert!(!reason.location.scope.is_empty());
    let json = serde_json::to_value(&unparseable).unwrap();
    assert_eq!(json["unknown_reason"]["code"], "parse_error");

    let volatile = check_containment("SELECT RAND() AS x", "SELECT RAND() AS x", None);
    if volatile.status == ContainmentStatus::Unknown {
        assert!(volatile.unknown_reason.is_some(), "{volatile:#?}");
    }
    let proven = check_containment("SELECT a FROM t WHERE b > 1", "SELECT a FROM t", None);
    assert!(proven.contained());
    assert!(proven.unknown_reason.is_none());
}
