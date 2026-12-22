//! Project consumers decide automatic use with `kumosql_prover::admission` (#302): a proof is
//! reported with its outcome and premises, and an edit, a fold, a minimizer step, a shared-model
//! patch or a materialization saving rests on it only when the decision permits it.

use std::collections::BTreeMap;

use kumosql_pipeline::{Model, ModelKind, Pipeline, SourceSchema, Target};
use kumosql_prover::admission::{AdmissionCode, AdmissionPolicy};
use kumosql_prover::{EquivalenceResult, EquivalenceStatus};
use kumosql_refactor::consolidate::{consolidate_tables, ConsolidateOptions};
use kumosql_refactor::pipeline_equivalence::{
    prove_models, prove_queries, prover_schema, Equivalence, ProveModelsOptions,
};
use kumosql_refactor::refactor::{search, SearchOptions};
use kumosql_refactor::shared_models::{
    extract_shared_cte_sql, repeated_ctes_sql, ExtractOptions, PROVEN, PROVEN_WITH_ASSUMPTIONS,
};
use kumosql_refactor::table_minimizer::{verify_tables, MinimizeOptions};
use serde_json::{json, Value};

fn orders_schema() -> SourceSchema {
    let mut schema = SourceSchema::new();
    let mut columns = indexmap::IndexMap::new();
    for (c, t) in [("id", "INT64"), ("amount", "INT64"), ("status", "STRING")] {
        columns.insert(c.to_string(), t.to_string());
    }
    schema.insert("p.raw.orders".into(), columns);
    schema
}

fn pipeline(models: &[(&str, ModelKind, &str)]) -> Pipeline {
    Pipeline::new(
        models
            .iter()
            .map(|(name, kind, sql)| Model::new(Target::new("p", "d", *name), *kind, *sql)),
        vec![Target::new("p", "raw", "orders")],
        orders_schema(),
    )
}

const PAID: &str = "SELECT id, amount FROM `p.raw.orders` WHERE status = 'paid'";
const PAID_FLIPPED: &str = "SELECT id, amount FROM `p.raw.orders` WHERE 'paid' = status";

fn chain() -> Pipeline {
    pipeline(&[
        ("a", ModelKind::View, PAID),
        ("a2", ModelKind::View, PAID_FLIPPED),
        (
            "b",
            ModelKind::Table,
            "SELECT id, amount * 2 AS doubled FROM `p.d.a`",
        ),
        (
            "b2",
            ModelKind::Table,
            "SELECT id, amount * 2 AS doubled FROM `p.d.a2`",
        ),
        ("x", ModelKind::Table, "SELECT id, amount FROM `p.d.a`"),
        ("x2", ModelKind::Table, "SELECT id, amount FROM `p.d.a2`"),
        (
            "distinct_ids",
            ModelKind::Table,
            "SELECT DISTINCT id FROM `p.raw.orders`",
        ),
        ("ids", ModelKind::Table, "SELECT id FROM `p.raw.orders`"),
        // a different filter: equal to `a` only by declaration
        (
            "shipped",
            ModelKind::View,
            "SELECT id, amount FROM `p.raw.orders` WHERE status = 'shipped'",
        ),
        (
            "xs",
            ModelKind::Table,
            "SELECT id, amount FROM `p.d.shipped`",
        ),
        // equal to `ids` only when amount is never NULL
        (
            "counted",
            ModelKind::Table,
            "SELECT id FROM `p.raw.orders` WHERE amount IS NOT NULL",
        ),
    ])
}

fn codes(admission: &Value) -> Vec<String> {
    admission["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["code"].as_str().unwrap().to_string())
        .collect()
}

const SCOPE: AdmissionPolicy = AdmissionPolicy {
    authorized_facts: false,
    accept_error_scope: true,
    authorized_column_types: false,
};
const FACTS: AdmissionPolicy = AdmissionPolicy {
    authorized_facts: true,
    accept_error_scope: false,
    authorized_column_types: false,
};

// ------------------------------------------------------------------ pipeline verdicts

#[test]
fn an_unconditional_model_proof_is_admitted_and_serialized() {
    let p = chain();
    let r = prove_models(&p, "p.d.a", "p.d.a2", &ProveModelsOptions::default()).unwrap();
    assert!(r.proven() && r.admitted(), "{:#}", r.to_json());
    let json = r.to_json();
    assert_eq!(json["admission"]["permitted"], json!(true));
    // no operation can fail, so the prover discharges every premise itself
    for premise in json["proofs"][0]["premises"].as_array().unwrap() {
        assert!(
            matches!(
                premise["discharge"]["status"].as_str(),
                Some("proved" | "input")
            ),
            "{json:#}"
        );
    }
    // the positional proof covers the names only because both lists are known and equal
    assert!(json["admission"]["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["detail"].as_str().unwrap().contains("output names")));
}

#[test]
fn the_same_table_is_unchanged_without_a_proof() {
    let r = prove_models(&chain(), "p.d.b", "p.d.b", &ProveModelsOptions::default()).unwrap();
    assert!(r.admitted());
    assert_eq!(codes(&r.to_json()["admission"]), vec!["unchanged"]);
    assert!(r.proofs.is_empty());
}

#[test]
fn a_proof_scoped_to_successful_runs_is_reported_but_refused() {
    let p = chain();
    // `amount * 2` can overflow: the proof holds only where both tables build
    let strict = prove_models(&p, "p.d.b", "p.d.b2", &ProveModelsOptions::default()).unwrap();
    assert!(strict.proven(), "{strict:?}");
    assert!(!strict.admitted());
    let json = strict.to_json();
    assert_eq!(json["status"], json!("equivalent"));
    assert_eq!(json["admission"]["permitted"], json!(false));
    assert!(
        codes(&json["admission"]).contains(&"out_of_scope".to_string()),
        "{json:#}"
    );
    assert!(
        json["proofs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["outcome"] == json!("scoped")),
        "{json:#}"
    );
    // the caller accepts the scope for this operation
    let scoped = ProveModelsOptions {
        admission: SCOPE,
        ..ProveModelsOptions::default()
    };
    let accepted = prove_models(&p, "p.d.b", "p.d.b2", &scoped).unwrap();
    assert!(accepted.admitted(), "{:#}", accepted.to_json());
    assert!(codes(&accepted.to_json()["admission"]).contains(&"authorized_premise".to_string()));
}

#[test]
fn cached_admission_cannot_survive_removing_the_required_key() {
    use kumosql_refactor::refactor::{check_observable_admitting, ProofCache, Reads};
    let p = chain();
    let reads = Reads::new(&p);
    let cache = ProofCache::default();
    let mut candidate: BTreeMap<_, _> = p
        .models
        .iter()
        .map(|(key, model)| (key.clone(), model.sql.clone()))
        .collect();
    candidate.insert("p.d.distinct_ids".into(), p.models["p.d.ids"].sql.clone());
    let check = |schema| {
        check_observable_admitting(
            &p,
            &candidate,
            &["p.d.distinct_ids".to_string()],
            &reads,
            Some(schema),
            Some(&cache),
            &[],
            None,
            FACTS.into(),
        )
    };
    let keyed = prover_schema(&p)
        .with_unique_key("p.raw.orders", ["id"])
        .with_not_null("p.raw.orders", ["id"]);
    let accepted = check(&keyed);
    assert!(accepted.ok, "{accepted:?}");
    assert!(!check(&prover_schema(&p)).ok);
}

#[test]
fn a_limit_contract_does_not_authorize_window_ties() {
    use kumosql_refactor::pipeline_equivalence::{decide_proof, Authority};
    let opts = kumosql_prover::ProveOptions {
        same_tie_breaking: true,
        ..Default::default()
    };
    let authority = Authority {
        stable_selection: true,
        policy: SCOPE,
        ..Authority::default()
    };
    for (sql, allowed) in [
        ("SELECT id FROM t ORDER BY score LIMIT 1", true),
        (
            "SELECT id, ROW_NUMBER() OVER (ORDER BY score) AS n FROM t",
            false,
        ),
        (
            "SELECT id, ROW_NUMBER() OVER (ORDER BY score) AS n FROM t ORDER BY score LIMIT 2",
            false,
        ),
    ] {
        let proof = kumosql_prover::prove_equivalent(sql, sql, &opts);
        assert!(proof.proven(), "{proof:?}");
        let check = decide_proof("project", sql, sql, &proof, &opts, authority, false);
        assert_eq!(check.admission.permitted, allowed, "{check:?}");
    }
}

#[test]
fn declared_keys_are_refused_until_the_policy_authorizes_them() {
    let p = chain();
    let schema = prover_schema(&p)
        .with_unique_key("p.raw.orders", ["id"])
        .with_not_null("p.raw.orders", ["id"]);
    let declared = ProveModelsOptions {
        schema: Some(schema.clone()),
        ..ProveModelsOptions::default()
    };
    let refused = prove_models(&p, "p.d.distinct_ids", "p.d.ids", &declared).unwrap();
    assert!(refused.proven(), "{refused:?}");
    assert!(!refused.admitted());
    let json = refused.to_json();
    assert!(
        codes(&json["admission"]).contains(&"external_premise".to_string()),
        "{json:#}"
    );
    assert!(json["proofs"][0]["premises"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["kind"] == json!("declared_fact")));
    let authorized = ProveModelsOptions {
        schema: Some(schema),
        admission: FACTS,
        ..ProveModelsOptions::default()
    };
    let admitted = prove_models(&p, "p.d.distinct_ids", "p.d.ids", &authorized).unwrap();
    assert!(admitted.admitted(), "{:#}", admitted.to_json());
}

#[test]
fn an_unmet_constraint_keeps_its_conditions_and_is_refused() {
    let conditional = ProveModelsOptions {
        conditional: true,
        admission: AdmissionPolicy {
            authorized_facts: true,
            accept_error_scope: true,
            authorized_column_types: false,
        },
        ..ProveModelsOptions::default()
    };
    // nothing is declared: the filter can be dropped only if amount is never NULL
    let r = prove_models(&chain(), "p.d.counted", "p.d.ids", &conditional).unwrap();
    assert_eq!(r.status, "conditional", "{r:?}");
    assert!(!r.conditions.is_empty());
    assert!(!r.admitted());
    let json = r.to_json();
    // even the most permissive policy never admits a missing obligation
    assert!(
        codes(&json["admission"]).contains(&"unmet_condition".to_string()),
        "{json:#}"
    );
    assert!(!json["proofs"][0]["missing"].as_array().unwrap().is_empty());
}

#[test]
fn declared_equivalences_are_external_premises() {
    let p = chain();
    // the caller says `shipped` stands for `a`: nothing proves it
    let declared = ProveModelsOptions {
        declared: vec![Equivalence::new("p.d.a", "p.d.shipped")],
        ..ProveModelsOptions::default()
    };
    let r = prove_models(&p, "p.d.x", "p.d.xs", &declared).unwrap();
    assert!(r.proven(), "{r:?}");
    assert!(!r.equivalences.is_empty(), "{r:?}");
    assert!(!r.admitted(), "{:#}", r.to_json());
    assert!(codes(&r.to_json()["admission"]).contains(&"external_premise".to_string()));
    let authorized = ProveModelsOptions {
        admission: FACTS,
        ..declared
    };
    assert!(prove_models(&p, "p.d.x", "p.d.xs", &authorized)
        .unwrap()
        .admitted());
    // without the declaration the tables differ
    let plain = prove_models(&p, "p.d.x", "p.d.xs", &ProveModelsOptions::default()).unwrap();
    assert!(
        !plain.proven() && !plain.admitted(),
        "{:#}",
        plain.to_json()
    );
    // a declared equivalence the prover also proves is not needed: a2 ≡ a is proved as a lemma
    let redundant = ProveModelsOptions {
        declared: vec![Equivalence::new("p.d.a", "p.d.a2")],
        ..ProveModelsOptions::default()
    };
    let r = prove_models(&p, "p.d.x", "p.d.x2", &redundant).unwrap();
    assert!(r.admitted(), "{:#}", r.to_json());
}

#[test]
fn pasted_queries_report_the_admission_next_to_the_status() {
    let data = prove_queries(
        "SELECT id, amount * 2 AS d FROM t",
        "SELECT id, 2 * amount AS d FROM t",
        None,
    )
    .unwrap();
    assert_eq!(data["status"], json!("proven_equivalent"), "{data:#}");
    assert_eq!(data["admission"]["permitted"], json!(false), "{data:#}");
}

// ------------------------------------------------------------------ edits

fn refactor_pipeline(stage: &str) -> Pipeline {
    pipeline(&[
        ("stage", ModelKind::View, stage),
        (
            "report",
            ModelKind::Table,
            "SELECT id, amount FROM `p.d.stage` WHERE amount > 10",
        ),
    ])
}

fn roles() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("p.d.stage".to_string(), "editable".to_string()),
        ("p.d.report".to_string(), "protected".to_string()),
    ])
}

#[test]
fn the_refactor_search_accepts_an_admitted_inline() {
    // an unconditional inline is accepted by default
    let p = refactor_pipeline(PAID);
    let result = search(&p, &roles(), &SearchOptions::default());
    let best = result.front.iter().min_by_key(|s| s.models).unwrap();
    assert_eq!(best.models, 1, "{:#}", result.to_json(&p));
    assert!(best.admission.permitted);
    assert_eq!(
        result.to_json(&p)["front"][0]["admission"]["permitted"],
        json!(true)
    );
    // the baseline is the project as given
    assert_eq!(
        result.baseline.admission.reasons[0].code,
        AdmissionCode::Unchanged
    );

    // inlining a view verbatim leaves the expanded query the same, so even arithmetic is admitted
    let p = refactor_pipeline(
        "SELECT id, amount * 2 AS amount FROM `p.raw.orders` WHERE status = 'paid'",
    );
    let verbatim = search(&p, &roles(), &SearchOptions::default());
    let best = verbatim.front.iter().min_by_key(|s| s.models).unwrap();
    assert_eq!(best.models, 1, "{:#}", verbatim.to_json(&p));
}

/// Two copies of a computed view written differently: merging one into the other changes the
/// expanded SQL, and the arithmetic can overflow.
fn copies() -> (Pipeline, BTreeMap<String, String>) {
    let p = pipeline(&[
        (
            "stage",
            ModelKind::View,
            "SELECT id, amount * 2 AS amount FROM `p.raw.orders` WHERE status = 'paid'",
        ),
        (
            "stage2",
            ModelKind::View,
            "SELECT id, 2 * amount AS amount FROM `p.raw.orders` WHERE 'paid' = status",
        ),
        (
            "report",
            ModelKind::Table,
            "SELECT id, amount FROM `p.d.stage` WHERE amount > 10",
        ),
        (
            "report2",
            ModelKind::Table,
            "SELECT id, amount FROM `p.d.stage2` WHERE amount > 10",
        ),
    ]);
    let roles = BTreeMap::from([
        ("p.d.stage".to_string(), "editable".to_string()),
        ("p.d.stage2".to_string(), "editable".to_string()),
        ("p.d.report".to_string(), "protected".to_string()),
        ("p.d.report2".to_string(), "protected".to_string()),
    ]);
    (p, roles)
}

#[test]
fn the_refactor_search_rejects_a_move_whose_proof_is_not_admitted() {
    let (p, roles) = copies();
    let merges = |result: &kumosql_refactor::refactor::RefactorResult| -> Vec<String> {
        result
            .rejected_moves
            .iter()
            .filter(|m| m["move"].as_str().unwrap().starts_with("merge"))
            .map(|m| m["why"].as_str().unwrap().to_string())
            .collect()
    };
    let strict = search(&p, &roles, &SearchOptions::default());
    let rejected = merges(&strict);
    assert!(!rejected.is_empty(), "{:#}", strict.to_json(&p));
    assert!(
        rejected.iter().all(|why| why.contains("does not admit")),
        "{rejected:?}"
    );
    assert!(strict
        .front
        .iter()
        .all(|s| s.moves.iter().all(|m| !m.starts_with("merge"))));
    // the caller accepts the scope: the merge is no longer rejected
    let scoped = search(
        &p,
        &roles,
        &SearchOptions {
            admission: SCOPE,
            ..SearchOptions::default()
        },
    );
    assert!(merges(&scoped).is_empty(), "{:#}", scoped.to_json(&p));
}

#[test]
fn a_fold_is_equivalent_only_when_admitted() {
    let p = refactor_pipeline(
        "SELECT id, amount * 2 AS amount FROM `p.raw.orders` WHERE status = 'paid'",
    );
    let strict = consolidate_tables(
        &p,
        &["stage".to_string()],
        "report",
        &ConsolidateOptions::default(),
    )
    .unwrap();
    assert_eq!(strict.status, "unknown", "{:#}", strict.to_json());
    assert!(
        strict.reason.contains("does not admit"),
        "{}",
        strict.reason
    );
    assert_eq!(strict.to_json()["admission"]["permitted"], json!(false));
    let scoped = consolidate_tables(
        &p,
        &["stage".to_string()],
        "report",
        &ConsolidateOptions {
            admission: SCOPE,
            ..ConsolidateOptions::default()
        },
    )
    .unwrap();
    assert!(
        scoped.proven() && scoped.admission.permitted,
        "{:#}",
        scoped.to_json()
    );
}

fn tables(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(n, s)| (n.to_string(), s.to_string()))
        .collect()
}

#[test]
fn case_collisions_block_dependent_edits_only() {
    let original = tables(&[
        ("p.D.stage", "SELECT 1 AS id"),
        ("p.d.stage", "SELECT 2 AS id"),
        ("report", "SELECT id FROM `p.D.stage` WHERE TRUE"),
        ("other", "SELECT 3 AS id WHERE TRUE"),
    ]);
    let mut candidate = original.clone();
    candidate[2].1 = "SELECT id FROM `p.D.stage`".into();
    candidate[3].1 = "SELECT 3 AS id".into();
    let verified = verify_tables(
        &original,
        &candidate,
        &["report".into(), "other".into()],
        &MinimizeOptions::default(),
    )
    .unwrap();
    assert!(!verified["report"].holds());
    assert_eq!(
        verified["report"].admission.reasons[0].code,
        AdmissionCode::ExternalPremise
    );
    assert!(verified["other"].holds(), "{verified:?}");
}

#[test]
fn a_protected_table_holds_only_with_an_admitted_proof() {
    let original = tables(&[
        ("stage", "SELECT id, amount * 2 AS d FROM orders"),
        ("report", "SELECT id, d FROM stage WHERE d > 10"),
    ]);
    // inlined and rewritten: the expanded SQL differs, and both sides can overflow
    let inlined = tables(&[(
        "report",
        "SELECT id, d FROM (SELECT id, 2 * amount AS d FROM orders) AS stage WHERE d > 10",
    )]);
    let protected = vec!["report".to_string()];
    let strict =
        verify_tables(&original, &inlined, &protected, &MinimizeOptions::default()).unwrap();
    let proof = &strict["report"];
    assert!(!proof.holds(), "{:#}", proof.to_json());
    assert!(proof.reason.contains("does not admit"), "{}", proof.reason);
    assert_eq!(proof.to_json()["admission"]["permitted"], json!(false));
    let scoped = verify_tables(
        &original,
        &inlined,
        &protected,
        &MinimizeOptions {
            admission: SCOPE,
            ..MinimizeOptions::default()
        },
    )
    .unwrap();
    assert!(scoped["report"].holds(), "{:#}", scoped["report"].to_json());
    // unchanged text is admitted without a proof, and says so
    let same = verify_tables(
        &original,
        &original,
        &protected,
        &MinimizeOptions::default(),
    )
    .unwrap();
    assert_eq!(same["report"].status, "unchanged");
    assert!(same["report"].holds());
    assert_eq!(
        same["report"].admission.reasons[0].code,
        AdmissionCode::Unchanged
    );
}

// ------------------------------------------------------------------ patches

const SHARED: [(&str, &str); 2] = [
    (
        "a",
        "WITH c AS (SELECT id, amount FROM orders WHERE amount > 0) SELECT id FROM c",
    ),
    (
        "b",
        "WITH c AS (SELECT id, amount FROM orders WHERE amount > 0) SELECT amount FROM c",
    ),
];

#[test]
fn a_shared_model_patch_is_proven_only_when_admitted() {
    let groups = repeated_ctes_sql(SHARED, 3);
    let options = ExtractOptions {
        min_nodes: Some(3),
        ..Default::default()
    };
    let patch = extract_shared_cte_sql(SHARED, &groups[0].id, &options).unwrap();
    for check in &patch.checks {
        assert_eq!(
            check.label == PROVEN,
            check.admission.permitted,
            "{check:?}"
        );
    }
    let json = patch.to_json();
    assert_eq!(
        json["admission"]["permitted"],
        json!(patch.verdict() == PROVEN),
        "{json:#}"
    );
    assert!(json["checks"][0].get("admission").is_some());
}

#[test]
fn a_caller_supplied_prover_is_reported_but_never_admitted() {
    let groups = repeated_ctes_sql(SHARED, 3);
    // a prover that claims an unconditional proof for everything
    let claims = |_: &str, _: &str| EquivalenceResult {
        status: EquivalenceStatus::Proven,
        ..EquivalenceResult::unknown("claimed")
    };
    let options = ExtractOptions {
        min_nodes: Some(3),
        prove: Some(&claims),
        admission: AdmissionPolicy {
            authorized_facts: true,
            accept_error_scope: true,
            authorized_column_types: false,
        },
        ..Default::default()
    };
    let patch = extract_shared_cte_sql(SHARED, &groups[0].id, &options).unwrap();
    assert_eq!(
        patch.verdict(),
        PROVEN_WITH_ASSUMPTIONS,
        "{:?}",
        patch.checks
    );
    assert!(!patch.admission().permitted);
    assert!(patch
        .checks
        .iter()
        .all(|c| c.label == PROVEN_WITH_ASSUMPTIONS && !c.admission.permitted));
}

// ------------------------------------------------------------------ materialization labels

#[test]
fn a_shared_schedule_does_not_prove_refresh_order() {
    use kumosql_refactor::{advisor::Freshness, workload::workload};
    let p = pipeline(&[
        ("base", ModelKind::Table, "SELECT 1 AS id"),
        ("daily", ModelKind::Table, "SELECT id FROM `p.d.base`"),
    ]);
    let usage = workload(&p, &[], None);
    let schedules = BTreeMap::from([
        ("p.d.base".into(), vec!["daily".into()]),
        ("p.d.daily".into(), vec!["daily".into()]),
    ]);
    let fresh = Freshness::new(&p, &usage, &schedules);
    let proof = fresh.evidence("p.d.daily", false, &Default::default());
    assert_eq!(proof.label, "conditional", "{proof:?}");
    assert!(proof.reason.contains("refresh order"));
    assert!(!proof.admitted());
    assert!(fresh
        .evidence("p.d.base", false, &Default::default())
        .admitted());
}

#[test]
fn build_history_alone_never_proves_a_table_can_be_unstored() {
    let built = |table: &str, at: &str| json!({"destination_table": table, "creation_time": at, "total_bytes_billed": 10_000_000});
    let report = kumosql_refactor::advisor::advise_script(
        "CREATE TABLE base AS SELECT 1 AS id;
         CREATE TABLE daily AS SELECT id FROM base;",
        &[
            built("base", "2026-01-01T01:00:00Z"),
            built("base", "2026-01-02T01:00:00Z"),
            built("daily", "2026-01-01T01:10:00Z"),
            built("daily", "2026-01-02T01:10:00Z"),
            json!({"referenced_tables": ["daily"], "total_bytes_billed": 25_000_000}),
        ],
    )
    .unwrap();
    let evidence = &report
        .candidates
        .iter()
        .find(|c| c["id"] == "unstore:daily")
        .unwrap_or_else(|| panic!("{:#}", json!(report.candidates)))["evidence"];
    // the runs observed so far are a sample: the label names the condition it rests on
    assert_eq!(evidence["label"], "conditional", "{evidence:#}");
    assert!(
        evidence
            .to_string()
            .contains("keep being built in the same runs"),
        "{evidence:#}"
    );
}
