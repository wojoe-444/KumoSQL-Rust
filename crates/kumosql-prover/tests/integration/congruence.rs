//! Proving an edit by congruence: the changed subtrees plus an identical context.

use kumosql_prover::{
    assess, decide, prove_by_congruence, prove_equivalent, AdmissionPolicy, CongruenceOptions,
    CongruenceResult, EquivalenceStatus, ProveOptions, ProverSchema, TableSchema,
    CONGRUENCE_METHOD, SHARED_CHOICE_ASSUMPTION,
};

const LATEST: &str = "latest AS (SELECT account_id, status, updated_at FROM shop.accounts QUALIFY ROW_NUMBER() OVER (PARTITION BY account_id ORDER BY updated_at) = 1)";
const FINAL: &str = "SELECT l.account_id, l.status, s.total FROM latest l LEFT JOIN spend s ON s.account_id = l.account_id";

/// An unstable window filter in `latest`, and a `spend` CTE whose filter is the edit.
fn model(spend_filter: &str) -> String {
    format!(
        "WITH {LATEST}, spend AS (SELECT account_id, SUM(amount) AS total FROM shop.orders WHERE {spend_filter} GROUP BY account_id) {FINAL}"
    )
}

fn shared() -> CongruenceOptions {
    CongruenceOptions::default().with_shared_choice(true)
}

fn run(l: &str, r: &str, o: &CongruenceOptions) -> CongruenceResult {
    prove_by_congruence(l, r, o)
}

fn assert_proven_by_congruence(c: &CongruenceResult) {
    assert!(c.congruence, "{:?}", c.fallback_reason);
    assert_eq!(c.result.status, EquivalenceStatus::Proven, "{:?}", c.result);
    assert_eq!(c.result.proof_method.as_deref(), Some(CONGRUENCE_METHOD));
    assert!(c.fallback_reason.is_none());
}

fn assert_not_proven(c: &CongruenceResult) {
    assert!(!c.congruence);
    assert_ne!(c.result.status, EquivalenceStatus::Proven, "{:?}", c.result);
    assert!(c.fallback_reason.is_some());
}

// ---------------------------------------------------------------- #562 acceptance

#[test]
fn unstable_window_in_an_unchanged_cte_does_not_block_a_refactor_of_another() {
    let (l, r) = (model("amount > 0"), model("0 < amount"));
    // The whole-query proof is blocked by the window in the unchanged CTE.
    let whole = prove_equivalent(&l, &r, &ProveOptions::default());
    assert_eq!(whole.status, EquivalenceStatus::Unknown);
    let c = run(&l, &r, &shared());
    assert_proven_by_congruence(&c);
    assert_eq!(c.subtrees.len(), 1);
    assert_eq!(c.subtrees[0].path, "with:spend");
    assert_eq!(c.subtrees[0].status, "proven");
    assert!(c.subtrees[0].proof_method.is_some());
    assert_eq!(c.subtrees[0].changed, vec!["WHERE".to_string()]);
}

#[test]
fn a_context_without_blockers_needs_no_shared_choice_assumption() {
    let q = |filter: &str| {
        format!("WITH spend AS (SELECT account_id, SUM(amount) AS total FROM shop.orders WHERE {filter} GROUP BY account_id), big AS (SELECT account_id FROM spend WHERE total > 100) SELECT account_id FROM big")
    };
    let c = run(
        &q("amount > 0"),
        &q("0 < amount"),
        &CongruenceOptions::default(),
    );
    assert_proven_by_congruence(&c);
    assert!(!c
        .result
        .assumptions
        .iter()
        .any(|a| a == SHARED_CHOICE_ASSUMPTION));
    assert!(c.shared_nondeterminism.is_empty());
    // The unchanged `big` reads the changed CTE: only `spend` is a changed subtree.
    assert_eq!(c.subtrees.len(), 1);
    assert_eq!(c.subtrees[0].path, "with:spend");
}

#[test]
fn a_change_read_by_position_proves_only_when_the_column_order_is_preserved() {
    let q = |spend: &str| {
        format!("WITH {LATEST}, base AS ({spend}), both_sources AS (SELECT * FROM base UNION ALL SELECT account_id, amount FROM shop.refunds) SELECT * FROM both_sources")
    };
    let kept = q("SELECT account_id, amount FROM shop.orders WHERE 0 < amount");
    let original = q("SELECT account_id, amount FROM shop.orders WHERE amount > 0");
    let c = run(&original, &kept, &shared());
    assert_proven_by_congruence(&c);
    assert_eq!(c.subtrees[0].path, "with:base");

    // The columns swap: same names in another order, and the same order with other names.
    for swapped in [
        "SELECT amount, account_id FROM shop.orders WHERE amount > 0",
        "SELECT account_id AS amount, amount AS account_id FROM shop.orders WHERE amount > 0",
    ] {
        let c = run(&original, &q(swapped), &shared());
        assert_not_proven(&c);
        assert_eq!(c.subtrees[0].status, "not_proven", "{swapped}");
    }
}

#[test]
fn output_lists_each_changed_subtree_with_its_method_and_assumptions() {
    let q = |a: &str, b: &str| {
        format!("WITH a AS (SELECT id, v FROM shop.t WHERE {a}), b AS (SELECT id, w FROM shop.u WHERE {b}), {LATEST} SELECT a.id, v, w FROM a JOIN b ON a.id = b.id JOIN latest l ON l.account_id = a.id")
    };
    let c = run(&q("v > 0", "w > 0"), &q("0 < v", "0 < w"), &shared());
    assert_proven_by_congruence(&c);
    let paths: Vec<_> = c.subtrees.iter().map(|s| s.path.as_str()).collect();
    assert_eq!(paths, ["with:a", "with:b"]);
    for s in &c.subtrees {
        assert_eq!(s.status, "proven");
        assert!(s.proof_method.is_some());
        assert!(!s.reason.is_empty());
    }
    assert!(c.result.diagnostics.iter().any(|d| d.contains("with:a")));
    assert!(c
        .result
        .assumptions
        .iter()
        .any(|a| a == SHARED_CHOICE_ASSUMPTION));
}

#[test]
fn derived_tables_and_set_operation_branches_are_changed_subtrees() {
    let q = |d: &str, b: &str| {
        format!("WITH {LATEST} SELECT d.id FROM (SELECT id FROM shop.t WHERE {d}) AS d UNION ALL SELECT id FROM shop.u WHERE {b} UNION ALL SELECT account_id FROM latest")
    };
    let c = run(&q("v > 0", "w > 0"), &q("0 < v", "0 < w"), &shared());
    assert_proven_by_congruence(&c);
    let paths: Vec<_> = c.subtrees.iter().map(|s| s.path.as_str()).collect();
    assert_eq!(paths, ["body/branch:1/from:d", "body/branch:2"]);
    assert_eq!(
        c.subtrees[0].kind,
        kumosql_prover::SubtreeKind::DerivedTable
    );
    assert_eq!(
        c.subtrees[1].kind,
        kumosql_prover::SubtreeKind::SetOperationBranch
    );
}

#[test]
fn a_changed_projection_item_is_named_in_its_block() {
    let q = |item: &str| {
        format!("WITH {LATEST}, spend AS (SELECT account_id, {item} AS total FROM shop.orders GROUP BY account_id) {FINAL}")
    };
    let c = run(&q("COUNT(*)"), &q("COUNT(1)"), &shared());
    assert_proven_by_congruence(&c);
    assert_eq!(
        c.subtrees[0].changed,
        vec!["projection item 2 (total)".to_string()]
    );
}

#[test]
fn a_changed_final_query_is_proven_with_the_unchanged_ctes_opaque() {
    let q =
        |join: &str| format!("WITH {LATEST} SELECT l.account_id, l.status FROM latest l {join}");
    let c = run(
        &q("WHERE l.account_id > 0"),
        &q("WHERE 0 < l.account_id"),
        &shared(),
    );
    assert_proven_by_congruence(&c);
    assert_eq!(c.subtrees[0].path, "body");
}

#[test]
fn an_unchanged_cte_is_read_by_definition_when_the_proof_needs_it() {
    // The extra filter is redundant only because `positive` already applies it.
    let q = |filter: &str| {
        format!("WITH positive AS (SELECT id FROM shop.t WHERE id > 0), {LATEST} SELECT p.id FROM positive p {filter}")
    };
    let (l, r) = (q(""), q("WHERE p.id > 0"));
    let c = run(&l, &r, &shared());
    assert_proven_by_congruence(&c);
    assert_eq!(c.subtrees[0].path, "body");
    assert!(c.subtrees[0]
        .proof_method
        .as_deref()
        .unwrap()
        .contains("reads positive by definition"));
}

// ---------------------------------------------------------------- #562 negatives

#[test]
fn a_context_difference_outside_the_changed_subtree_falls_back_and_says_why() {
    // Besides the edit in `spend`, the final join changed from LEFT to INNER.
    let l = model("amount > 0");
    let r = model("0 < amount").replace("LEFT JOIN", "INNER JOIN");
    let c = run(&l, &r, &shared());
    assert_not_proven(&c);
    assert!(c.fallback_reason.as_deref().unwrap().contains("body"));

    // CTE lists that differ cannot be aligned at all.
    let r = model("amount > 0").replace("spend", "spend2");
    let c = run(&l, &r, &shared());
    assert_not_proven(&c);
    assert!(c
        .fallback_reason
        .as_deref()
        .unwrap()
        .contains("contexts differ outside the changed subtrees"));
}

#[test]
fn a_changed_cte_that_is_not_provable_is_not_proven() {
    let c = run(&model("amount > 0"), &model("amount > 1"), &shared());
    assert_not_proven(&c);
    assert_eq!(c.subtrees[0].status, "not_proven");
    assert!(c.fallback_reason.as_deref().unwrap().contains("with:spend"));
}

#[test]
fn a_changed_cte_with_rand_read_twice_is_refused() {
    let q = |filter: &str| {
        format!("WITH x AS (SELECT id, RAND() AS r FROM shop.t WHERE {filter}) SELECT a.id, b.r FROM x a JOIN x b ON a.id = b.id")
    };
    let c = run(&q("id > 0"), &q("0 < id"), &shared());
    assert_not_proven(&c);
    assert_ne!(c.result.status, EquivalenceStatus::Proven);
}

#[test]
fn rand_in_the_unchanged_context_is_refused() {
    let q = |filter: &str| {
        format!("WITH x AS (SELECT id, RAND() AS r FROM shop.t), spend AS (SELECT account_id FROM shop.orders WHERE {filter}) SELECT x.id, x.r FROM x JOIN spend ON spend.account_id = x.id")
    };
    let c = run(&q("amount > 0"), &q("0 < amount"), &shared());
    assert_not_proven(&c);
    assert!(c.fallback_reason.as_deref().unwrap().contains("context"));
}

#[test]
fn a_deterministic_changed_cte_read_twice_proves() {
    let q = |filter: &str| {
        format!("WITH x AS (SELECT id, v FROM shop.t WHERE {filter}) SELECT a.id, b.v FROM x a JOIN x b ON a.id = b.id")
    };
    let c = run(&q("id > 0"), &q("0 < id"), &CongruenceOptions::default());
    assert_proven_by_congruence(&c);
}

#[test]
fn a_choice_site_read_twice_is_refused() {
    let q = |filter: &str| {
        format!("WITH {LATEST}, spend AS (SELECT account_id FROM shop.orders WHERE {filter}) SELECT a.account_id FROM latest a JOIN latest b ON a.account_id = b.account_id JOIN spend s ON s.account_id = a.account_id")
    };
    let c = run(&q("amount > 0"), &q("0 < amount"), &shared());
    assert_not_proven(&c);
    assert!(c
        .fallback_reason
        .as_deref()
        .unwrap()
        .contains("more than once"));
}

#[test]
fn a_cte_named_like_a_declared_table_is_refused() {
    let schema = ProverSchema::new().with_table(
        "orders",
        TableSchema::new(["id", "amount"]).with_unique_key(["id"]),
    );
    let q = |filter: &str| {
        format!("WITH orders AS (SELECT id, amount FROM shop.raw WHERE {filter}) SELECT DISTINCT id FROM orders")
    };
    let opts = CongruenceOptions::new(ProveOptions::default().with_schema(schema));
    let c = run(&q("amount > 0"), &q("0 < amount"), &opts);
    assert!(!c.congruence);
    assert!(c
        .fallback_reason
        .as_deref()
        .unwrap()
        .contains("declared table"));
}

#[test]
fn only_bag_comparisons_with_names_use_congruence() {
    let (l, r) = (model("amount > 0"), model("0 < amount"));
    for prove in [
        ProveOptions {
            ignore_row_order: false,
            ..ProveOptions::default()
        },
        ProveOptions {
            compare_names: false,
            ..ProveOptions::default()
        },
    ] {
        let c = run(
            &l,
            &r,
            &CongruenceOptions::new(prove).with_shared_choice(true),
        );
        assert!(!c.congruence);
    }
}

// ---------------------------------------------------------------- #564

#[test]
fn shared_choice_is_a_named_assumption_that_default_policy_never_admits() {
    let (l, r) = (model("amount > 0"), model("0 < amount"));
    // Not stated: the pair stays unproven, and the finding is still reported.
    let c = run(&l, &r, &CongruenceOptions::default());
    assert_not_proven(&c);
    assert_eq!(c.shared_nondeterminism.len(), 1);
    assert!(c
        .fallback_reason
        .as_deref()
        .unwrap()
        .contains("shared-choice"));

    let c = run(&l, &r, &shared());
    assert_proven_by_congruence(&c);
    assert!(c
        .result
        .assumptions
        .iter()
        .any(|a| a == SHARED_CHOICE_ASSUMPTION));
    let options = ProveOptions::default();
    let assessment = assess(&l, &r, &c.result, &options);
    let admission = decide(&assessment, &AdmissionPolicy::default());
    assert!(!admission.permitted);
    // Not even authorized facts and the error scope admit an unrecognized premise.
    let all = AdmissionPolicy {
        authorized_facts: true,
        accept_error_scope: true,
        authorized_column_types: false,
    };
    assert!(!decide(&assessment, &all).permitted);
}

#[test]
fn changing_the_order_by_of_the_tied_window_stays_unproven() {
    let changed = model("amount > 0").replace("ORDER BY updated_at)", "ORDER BY updated_at DESC)");
    let c = run(&model("amount > 0"), &changed, &shared());
    assert_not_proven(&c);
    assert_eq!(c.subtrees[0].path, "with:latest");
    assert_eq!(c.subtrees[0].status, "not_proven");
    assert_ne!(c.result.status, EquivalenceStatus::Proven);

    // Also when the edit elsewhere is fine and the window is changed alongside it.
    let both = changed.replace("amount > 0", "0 < amount");
    let c = run(&model("amount > 0"), &both, &shared());
    assert_not_proven(&c);
}

#[test]
fn the_finding_lists_the_clause_the_columns_and_a_tiebreak() {
    let c = run(&model("amount > 0"), &model("0 < amount"), &shared());
    let f = &c.shared_nondeterminism[0];
    assert_eq!(f.location, "WITH latest");
    assert_eq!(f.function, "ROW_NUMBER");
    assert!(f
        .clause
        .starts_with("ROW_NUMBER() OVER (PARTITION BY account_id ORDER BY updated_at)"));
    // The partition and order keys are the same in every tied row.
    assert_eq!(f.columns, vec!["status".to_string()]);
    assert!(f.suggestion.contains("ORDER BY updated_at, status"));
}

#[test]
fn a_unique_key_the_ordering_covers_leaves_no_finding_and_no_assumption() {
    let schema = ProverSchema::new().with_table(
        "shop.accounts",
        TableSchema::new(["account_id", "status", "updated_at"])
            .with_unique_key(["account_id", "updated_at"]),
    );
    let opts = CongruenceOptions::new(ProveOptions::default().with_schema(schema));
    let c = run(&model("amount > 0"), &model("0 < amount"), &opts);
    assert_proven_by_congruence(&c);
    assert!(c.shared_nondeterminism.is_empty());
    assert!(!c
        .result
        .assumptions
        .iter()
        .any(|a| a == SHARED_CHOICE_ASSUMPTION));
}

#[test]
fn same_tie_breaking_already_states_the_stronger_assumption() {
    let opts = CongruenceOptions::new(ProveOptions {
        same_tie_breaking: true,
        ..ProveOptions::default()
    });
    let c = run(&model("amount > 0"), &model("0 < amount"), &opts);
    assert_proven_by_congruence(&c);
    assert!(c
        .result
        .assumptions
        .iter()
        .any(|a| a.starts_with(kumosql_prover::smt::SAME_TIE_BREAKING_ASSUMPTION)));
    assert!(!c
        .result
        .assumptions
        .iter()
        .any(|a| a == SHARED_CHOICE_ASSUMPTION));
}

#[test]
fn identical_queries_share_their_choices_under_the_assumption() {
    let q = model("amount > 0");
    let c = run(&q, &q, &shared());
    assert_proven_by_congruence(&c);
    assert!(c.subtrees.is_empty());
    assert!(!run(&q, &q, &CongruenceOptions::default()).congruence);
}

#[test]
fn a_whole_query_change_has_no_smaller_subtree() {
    let c = run(
        "SELECT a FROM shop.t WHERE a > 0",
        "SELECT a FROM shop.t WHERE 0 < a",
        &shared(),
    );
    assert!(!c.congruence);
    assert!(c
        .fallback_reason
        .as_deref()
        .unwrap()
        .contains("whole query"));
    // The fallback is the ordinary whole-query proof.
    assert_eq!(c.result.status, EquivalenceStatus::Proven);
}

#[test]
fn dynamic_sqlx_falls_back() {
    let c = run(
        "SELECT ${when(true, 'a', 'b')} AS x FROM shop.t",
        "SELECT ${when(true, 'a', 'b')} AS x FROM shop.t WHERE TRUE",
        &shared(),
    );
    assert!(!c.congruence);
}

#[test]
fn an_identity_projection_over_a_derived_table_is_read_through() {
    // A derivation query over an inlined model: the same columns, in order.
    let wrap = |sql: String, columns: &str| format!("SELECT {columns} FROM ({sql}) AS target");
    let (l, r) = (model("amount > 0"), model("0 < amount"));
    let wrapped = wrap(r.clone(), "account_id, status, total");
    let c = run(&l, &wrapped, &shared());
    assert_proven_by_congruence(&c);
    assert!(c
        .result
        .diagnostics
        .iter()
        .any(|d| d.contains("identity projection")));
    let c = run(&l, &wrap(r.clone(), "*"), &shared());
    assert_proven_by_congruence(&c);

    // Reordered or renamed columns are not an identity: no alignment, no congruence.
    for columns in [
        "status, account_id, total",
        "account_id, status, total AS spent",
    ] {
        let c = run(&l, &wrap(r.clone(), columns), &shared());
        assert!(!c.congruence, "{columns}");
        assert_ne!(c.result.status, EquivalenceStatus::Proven, "{columns}");
    }
}

#[test]
fn the_result_serializes_with_stable_names() {
    let c = run(&model("amount > 0"), &model("0 < amount"), &shared());
    let json = serde_json::to_value(&c).unwrap();
    assert_eq!(json["congruence"], true);
    assert_eq!(json["subtrees"][0]["kind"], "cte_body");
    assert_eq!(json["subtrees"][0]["path"], "with:spend");
    assert_eq!(json["result"]["proof_method"], CONGRUENCE_METHOD);
    assert_eq!(json["shared_nondeterminism"][0]["location"], "WITH latest");
}
