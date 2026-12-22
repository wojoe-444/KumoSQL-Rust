//! Stable-per-query calls (`CURRENT_DATE()`, `CURRENT_TIMESTAMP()`, `SESSION_USER()`) in
//! minimization, composition, factoring and stacked plans: refused by default, admitted with the
//! `stable_query` execution assumption attached under `admit_execution`. Truly nondeterministic
//! constructs stay refused either way. Synthetic `shop` tables, offline.

use std::collections::BTreeMap;

use kumosql_prover::admission::{AdmissionCode, AdmissionPolicy};
use kumosql_prover::volatile::STABLE_QUERY_ASSUMPTION;
use kumosql_refactor::pipeline_equivalence::STABLE_QUERY_REFUSAL;
use kumosql_refactor::project_reduction::stack::{apply_plan, parse_plan};
use kumosql_refactor::project_reduction::ReduceOptions;
use kumosql_refactor::table_minimizer::{
    minimize_tables, verify_tables, MinimizeOptions, ProtectedProof, TableMinimization,
};
use serde_json::{json, Value};

fn own(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(n, s)| (n.to_string(), s.to_string()))
        .collect()
}

fn sources() -> serde_json::Map<String, Value> {
    json!({
        "shop.orders": {"columns": {"order_id": "INT64", "customer_id": "INT64",
                                    "amount": "INT64", "status": "STRING"}},
        "shop.customers": {"columns": {"customer_id": "INT64", "region": "STRING"}},
        "shop.events": {"columns": {"event_id": "INT64", "customer_id": "INT64",
                                    "kind": "STRING"}},
    })
    .as_object()
    .cloned()
    .unwrap()
}

/// Runtime errors are out of scope (`--admit universal`) in every run here, so the only premise
/// that decides is the stable-per-query one.
const SCOPE: AdmissionPolicy = AdmissionPolicy {
    authorized_facts: false,
    accept_error_scope: true,
    authorized_column_types: false,
};

fn options(admit_execution: bool) -> MinimizeOptions {
    MinimizeOptions {
        sources: sources(),
        admission: SCOPE,
        admit_execution,
        max_seconds: Some(120.0),
        ..MinimizeOptions::default()
    }
}

fn verify(
    original: &[(&str, &str)],
    candidate: &[(&str, &str)],
    protected: &str,
    admit_execution: bool,
) -> ProtectedProof {
    verify_tables(
        &own(original),
        &own(candidate),
        &[protected.to_string()],
        &options(admit_execution),
    )
    .unwrap()
    .remove(protected)
    .unwrap()
}

fn admitted_stable(proof: &ProtectedProof) -> bool {
    proof
        .assumptions
        .iter()
        .any(|a| a == STABLE_QUERY_ASSUMPTION)
        && proof.admission.permitted
        && proof.admission.reasons.iter().any(|r| {
            r.code == AdmissionCode::AuthorizedPremise && r.detail == STABLE_QUERY_ASSUMPTION
        })
}

fn refused_for_stable(proof: &ProtectedProof) -> bool {
    !proof.holds()
        && proof
            .admission
            .reasons
            .iter()
            .any(|r| r.detail == STABLE_QUERY_REFUSAL)
}

// ---------------------------------------------------------------------------------- compose

/// `paid` is edited (proved locally), `dated` calls CURRENT_DATE() and is unchanged, `report`
/// reads it unchanged.
fn dated_pipeline() -> [(&'static str, &'static str); 3] {
    [
        (
            "paid",
            "SELECT order_id, customer_id, amount FROM shop.orders WHERE status = 'paid'",
        ),
        (
            "dated",
            "SELECT order_id, amount, CURRENT_DATE() AS as_of FROM paid",
        ),
        ("report", "SELECT order_id, amount, as_of FROM dated"),
    ]
}

fn dated_candidate() -> [(&'static str, &'static str); 3] {
    [
        (
            "paid",
            "SELECT order_id, customer_id, amount FROM shop.orders WHERE status = 'paid' AND TRUE",
        ),
        dated_pipeline()[1],
        dated_pipeline()[2],
    ]
}

#[test]
fn compose_refuses_a_current_date_model_by_default() {
    let proof = verify(&dated_pipeline(), &dated_candidate(), "report", false);
    assert_ne!(proof.provenance.method, "composed", "{}", proof.reason);
    assert!(refused_for_stable(&proof), "{proof:?}");
    // the refusal names the assumption, never the SQL
    assert!(!proof.reason.contains("shop.orders"), "{}", proof.reason);
}

#[test]
fn compose_admits_a_current_date_model_with_the_assumption_attached() {
    let proof = verify(&dated_pipeline(), &dated_candidate(), "report", true);
    assert_eq!(proof.status, "proved", "{}", proof.reason);
    assert_eq!(proof.provenance.method, "composed", "{proof:?}");
    assert!(admitted_stable(&proof), "{proof:?}");
    let dated = proof
        .provenance
        .chain
        .iter()
        .find(|l| l["model"] == "dated")
        .expect("dated is a link of the chain");
    assert_eq!(dated["link"], "unchanged_query_over_equal_inputs");
    assert!(
        dated["reason"]
            .as_str()
            .unwrap()
            .contains(STABLE_QUERY_ASSUMPTION),
        "{dated}"
    );
}

#[test]
fn an_edited_session_user_model_is_proved_locally_only_with_execution_admission() {
    let original = [
        (
            "who",
            "SELECT customer_id, region, SESSION_USER() AS viewer FROM shop.customers",
        ),
        ("report", "SELECT customer_id, viewer FROM who"),
    ];
    let candidate = [
        (
            "who",
            "SELECT customer_id, region, SESSION_USER() AS viewer FROM shop.customers WHERE TRUE",
        ),
        original[1],
    ];
    let refused = verify(&original, &candidate, "report", false);
    assert!(refused_for_stable(&refused), "{refused:?}");
    let admitted = verify(&original, &candidate, "report", true);
    assert_eq!(admitted.status, "proved", "{}", admitted.reason);
    assert!(admitted_stable(&admitted), "{admitted:?}");
}

#[test]
fn truly_nondeterministic_models_stay_refused_under_execution_admission() {
    for call in ["RAND()", "GENERATE_UUID()", "ANY_VALUE(status) OVER ()"] {
        let model = format!("SELECT order_id, {call} AS v FROM paid");
        let original = [
            dated_pipeline()[0],
            ("noisy", model.as_str()),
            ("report", "SELECT order_id, v FROM noisy"),
        ];
        let candidate = [dated_candidate()[0], original[1], original[2]];
        let proof = verify(&original, &candidate, "report", true);
        assert!(!proof.holds(), "{call}: {proof:?}");
        assert_ne!(proof.provenance.method, "composed", "{call}");
    }
}

// ---------------------------------------------------------------------------------- moves

fn minimize(
    tables: &[(&str, &str)],
    protect: &[&str],
    options: &MinimizeOptions,
) -> TableMinimization {
    let protect: Vec<String> = protect.iter().map(|p| p.to_string()).collect();
    minimize_tables(&own(tables), &protect, options).unwrap()
}

#[test]
fn a_current_timestamp_model_is_rewritten_only_with_execution_admission() {
    let tables = [
        (
            "recent",
            "SELECT order_id, amount, CURRENT_TIMESTAMP() AS seen_at FROM shop.orders WHERE amount > 0",
        ),
        ("report", "SELECT order_id, seen_at FROM recent"),
    ];
    let touches_recent = |m: &String| m.contains("recent");
    let strict = minimize(&tables, &["report"], &options(false));
    assert!(
        !strict.moves.iter().any(touches_recent),
        "{:?}",
        strict.moves
    );
    assert_eq!(strict.tables["recent"], tables[0].1);
    let admitted = minimize(&tables, &["report"], &options(true));
    assert!(
        admitted.moves.iter().any(touches_recent),
        "{:?} {:?}",
        admitted.moves,
        admitted.rejected_moves
    );
    let proof = &admitted.proofs["report"];
    assert_eq!(proof.status, "proved", "{proof:?}");
    assert!(admitted_stable(proof), "{proof:?}");
    let json = admitted.to_json();
    let listed = json["proofs"]["report"]["assumptions"].as_array().unwrap();
    assert!(listed.contains(&json!(STABLE_QUERY_ASSUMPTION)), "{json}");
    // the proof record carries it too
    let recorded = json["proofs"]["report"]["record"]["assumptions"]
        .as_array()
        .unwrap();
    assert!(recorded.contains(&json!(STABLE_QUERY_ASSUMPTION)), "{json}");
}

/// The same query, with a stable call, repeated in two tables.
fn repeated(call: &str) -> Vec<(String, String)> {
    let body = format!(
        "SELECT o.customer_id, c.region, o.amount, {call} AS as_of FROM shop.orders AS o JOIN shop.customers AS c ON o.customer_id = c.customer_id WHERE o.status = 'paid'"
    );
    vec![
        (
            "by_region".to_string(),
            format!("SELECT region, SUM(amount) AS total, MAX(as_of) AS as_of FROM ({body}) AS q GROUP BY region"),
        ),
        (
            "by_customer".to_string(),
            format!("SELECT customer_id, SUM(amount) AS total, MAX(as_of) AS as_of FROM ({body}) AS q GROUP BY customer_id"),
        ),
    ]
}

fn factor_options(admit_execution: bool) -> MinimizeOptions {
    MinimizeOptions {
        factor: true,
        ..options(admit_execution)
    }
}

#[test]
fn factor_moves_share_a_current_date_query_only_with_execution_admission() {
    let tables = repeated("CURRENT_DATE()");
    let protect = vec!["by_region".to_string(), "by_customer".to_string()];
    let strict = minimize_tables(&tables, &protect, &factor_options(false)).unwrap();
    assert!(
        !strict.moves.iter().any(|m| m.starts_with("factor ")),
        "{:?}",
        strict.moves
    );
    assert!(strict.added.is_empty(), "{:?}", strict.added);
    let admitted = minimize_tables(&tables, &protect, &factor_options(true)).unwrap();
    assert!(
        admitted.moves.iter().any(|m| m.starts_with("factor ")),
        "{:?} {:?}",
        admitted.moves,
        admitted.rejected_moves
    );
    assert_eq!(admitted.added.len(), 1, "{:?}", admitted.added);
    for table in &protect {
        assert!(
            admitted_stable(&admitted.proofs[table]),
            "{table}: {:?}",
            admitted.proofs[table]
        );
    }
}

#[test]
fn factor_moves_never_share_a_random_or_unordered_query() {
    for call in [
        "RAND()",
        "GENERATE_UUID()",
        "ARRAY_AGG(o.order_id) OVER (PARTITION BY o.customer_id)",
    ] {
        let tables = repeated(call);
        let protect = vec!["by_region".to_string(), "by_customer".to_string()];
        let admitted = minimize_tables(&tables, &protect, &factor_options(true)).unwrap();
        assert!(admitted.added.is_empty(), "{call}: {:?}", admitted.moves);
    }
}

#[test]
fn ordered_aggregates_can_move_and_unordered_ones_cannot() {
    let tables = |agg: &str| {
        own(&[
            (
                "lists",
                &format!("SELECT customer_id, {agg} AS items FROM shop.orders WHERE amount > 0 GROUP BY customer_id"),
            ),
            ("report", "SELECT customer_id, items FROM lists"),
        ])
    };
    let protect = vec!["report".to_string()];
    for agg in [
        "ARRAY_AGG(order_id ORDER BY order_id)",
        "STRING_AGG(status, ',' ORDER BY status)",
    ] {
        let result = minimize_tables(&tables(agg), &protect, &options(false)).unwrap();
        assert!(
            result.moves.iter().any(|m| m.starts_with("fold lists")),
            "{agg}: {:?} {:?}",
            result.moves,
            result.rejected_moves
        );
    }
    for agg in [
        "ARRAY_AGG(order_id)",
        "STRING_AGG(status, ',')",
        "ARRAY_AGG(order_id ORDER BY status)",
        "ANY_VALUE(status)",
        "APPROX_COUNT_DISTINCT(status)",
    ] {
        for admit in [false, true] {
            let result = minimize_tables(&tables(agg), &protect, &options(admit)).unwrap();
            assert!(
                !result.moves.iter().any(|m| m.starts_with("fold lists")),
                "{agg} admit={admit}: {:?}",
                result.moves
            );
        }
    }
}

#[test]
fn identifiers_that_spell_volatile_words_do_not_pin_a_table() {
    let tables = [
        (
            "seeded",
            "SELECT event_id AS rand_seed, customer_id AS current_date_key, kind AS uuid_text, 'TABLESAMPLE' AS label FROM shop.events WHERE event_id > 0",
        ),
        (
            "report",
            "SELECT rand_seed, current_date_key, uuid_text, label FROM seeded",
        ),
    ];
    let result = minimize(&tables, &["report"], &options(false));
    assert!(
        result.moves.iter().any(|m| m.starts_with("fold seeded")),
        "{:?} {:?}",
        result.moves,
        result.rejected_moves
    );
    assert!(result.proofs["report"].holds());
    assert!(!result.proofs["report"]
        .assumptions
        .iter()
        .any(|a| a == STABLE_QUERY_ASSUMPTION));
}

// ---------------------------------------------------------------------------------- apply-plan

fn project() -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    let mut put = |path: &str, text: &str| {
        files.insert(path.to_string(), text.to_string());
    };
    put(
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: shop\n",
    );
    put(
        "definitions/orders.sqlx",
        "config { type: \"declaration\", database: \"p\", schema: \"shop\", name: \"orders\" }\n",
    );
    put(
        "definitions/stg_today.sqlx",
        "config { type: \"view\" }\nSELECT order_id, amount, CURRENT_DATE() AS as_of FROM ${ref(\"orders\")} WHERE status = 'paid'\n",
    );
    put(
        "definitions/mart_today.sqlx",
        "config { type: \"table\" }\nSELECT order_id, amount, as_of FROM ${ref(\"stg_today\")}\n",
    );
    files
}

fn plan() -> kumosql_refactor::project_reduction::stack::PlanDocument {
    parse_plan(
        &json!({
            "schema": "kumosql/plan/v1",
            "keep": ["mart_today"],
            "steps": [{
                "op": "edit",
                "files": {
                    "definitions/stg_today.sqlx": "config { type: \"view\" }\nSELECT order_id, amount, CURRENT_DATE() AS as_of FROM ${ref(\"orders\")} WHERE status = 'paid' AND TRUE\n"
                }
            }]
        })
        .to_string(),
    )
    .unwrap()
}

fn plan_options(admit_execution: bool) -> ReduceOptions {
    ReduceOptions {
        max_seconds: 120.0,
        admission: SCOPE,
        admit_execution,
        ..ReduceOptions::default()
    }
}

#[test]
fn apply_plan_refuses_a_current_date_edit_by_default() {
    let run = apply_plan(project(), &plan(), &[], &plan_options(false)).unwrap();
    assert!(!run.verification.verified(), "{:?}", run.verification);
    let mart = run
        .verification
        .outputs
        .iter()
        .find(|o| o.model.ends_with("mart_today"))
        .unwrap();
    assert_eq!(mart.label, "unknown", "{mart:?}");
    assert!(mart.reason.contains("--admit execution"), "{}", mart.reason);
}

#[test]
fn apply_plan_proves_a_current_date_edit_with_the_assumption_attached() {
    let run = apply_plan(project(), &plan(), &[], &plan_options(true)).unwrap();
    assert!(run.verification.verified(), "{:?}", run.verification);
    assert_eq!(run.verification.verdict(), "proven_with_assumptions");
    assert!(
        run.verification
            .assumptions()
            .iter()
            .any(|a| a == STABLE_QUERY_ASSUMPTION),
        "{:?}",
        run.verification.assumptions()
    );
}
