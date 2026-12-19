//! The congruence option of the refactor and reduction checks: an edit in one CTE of a model with
//! an unchanged unstable clause elsewhere.

use kumosql_refactor::pipeline_equivalence::{prove_sql_models, ProveModelsOptions};
use kumosql_refactor::table_minimizer::{verify_tables, MinimizeOptions};
use serde_json::{json, Map, Value};

fn model(spend_filter: &str) -> String {
    format!(
        "WITH latest AS (SELECT account_id, status, updated_at FROM shop.accounts QUALIFY ROW_NUMBER() OVER (PARTITION BY account_id ORDER BY updated_at) = 1), spend AS (SELECT account_id, SUM(amount) AS total FROM shop.orders WHERE {spend_filter} GROUP BY account_id) SELECT latest.account_id, latest.status, spend.total FROM latest LEFT JOIN spend ON spend.account_id = latest.account_id"
    )
}

fn pair() -> Vec<(&'static str, String)> {
    vec![
        ("report", model("amount > 0")),
        ("report_v2", model("0 < amount")),
    ]
}

#[test]
fn the_refactor_check_proves_an_edit_by_congruence_and_refuses_to_admit_it() {
    let off = prove_sql_models(
        pair(),
        None,
        "report",
        "report_v2",
        &ProveModelsOptions::default(),
    )
    .unwrap();
    assert_eq!(off.status, "unknown", "{off:?}");

    // Without the shared-choice assumption the unchanged window still blocks the proof.
    let stated_nothing = ProveModelsOptions {
        congruence: true,
        ..ProveModelsOptions::default()
    };
    let r = prove_sql_models(pair(), None, "report", "report_v2", &stated_nothing).unwrap();
    assert_eq!(r.status, "unknown", "{r:?}");
    assert!(
        r.reason.contains("congruence did not apply"),
        "{}",
        r.reason
    );

    let options = ProveModelsOptions {
        congruence: true,
        shared_choice: true,
        ..ProveModelsOptions::default()
    };
    let r = prove_sql_models(pair(), None, "report", "report_v2", &options).unwrap();
    assert!(r.proven(), "{r:?}");
    assert_eq!(r.method, "congruence");
    assert!(
        r.lemmas.iter().any(|l| l.contains("with:spend")),
        "{:?}",
        r.lemmas
    );
    assert!(r
        .assumptions
        .iter()
        .any(|a| a == kumosql_prover::SHARED_CHOICE_ASSUMPTION));
    // Proved, never admitted: no policy authorizes the shared-choice premise.
    assert!(!r.admitted(), "{:?}", r.admission);
}

#[test]
fn an_edit_of_the_unstable_clause_is_not_proved_by_congruence() {
    let changed = model("amount > 0").replace("ORDER BY updated_at)", "ORDER BY updated_at DESC)");
    let models = vec![("report", model("amount > 0")), ("report_v2", changed)];
    let options = ProveModelsOptions {
        congruence: true,
        shared_choice: true,
        ..ProveModelsOptions::default()
    };
    let r = prove_sql_models(models, None, "report", "report_v2", &options).unwrap();
    assert!(!r.proven(), "{r:?}");
}

#[test]
fn the_reduction_check_refuses_a_step_that_rests_on_the_shared_choice() {
    let sources: Map<String, Value> = json!({
        "shop.accounts": {"columns": {"account_id": "INT64", "status": "STRING", "updated_at": "TIMESTAMP"}},
        "shop.orders": {"columns": {"account_id": "INT64", "amount": "INT64"}}
    })
    .as_object()
    .unwrap()
    .clone();
    let original = vec![("report".to_string(), model("amount > 0"))];
    let candidate = vec![("report".to_string(), model("0 < amount"))];
    let protected = vec!["report".to_string()];
    let base = MinimizeOptions {
        sources,
        ..MinimizeOptions::default()
    };
    let off = verify_tables(&original, &candidate, &protected, &base).unwrap();
    assert_eq!(off["report"].status, "unknown", "{:?}", off["report"]);
    assert!(
        off["report"].reason.contains("nondeterministic"),
        "{:?}",
        off["report"]
    );

    let on = MinimizeOptions {
        congruence: true,
        shared_choice: true,
        ..base
    };
    let proof = &verify_tables(&original, &candidate, &protected, &on).unwrap()["report"];
    // Proved by congruence, then refused: the premise is external and no policy authorizes it.
    assert!(!proof.holds(), "{proof:?}");
    assert!(
        proof.reason.contains("does not admit the proof"),
        "{proof:?}"
    );
    assert!(
        proof
            .reason
            .contains(kumosql_prover::SHARED_CHOICE_ASSUMPTION),
        "{proof:?}"
    );
}
