//! Assertions in a reduction: one that guards a table a kept action reads stays, one that guards
//! nothing a kept output uses goes with its reason, and `strict` drops none. Facts a proof used
//! name the assertion that supplies them. Synthetic projects, offline.

use std::collections::BTreeMap;

use kumosql_prover::admission::AdmissionPolicy;
use kumosql_refactor::project_reduction::{
    reduce_files, AssertionMode, ProjectReduction, ReduceOptions,
};
use serde_json::{json, Value};

fn project(report: &str) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    let mut put = |path: &str, text: &str| {
        files.insert(path.to_string(), text.to_string());
    };
    put(
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: d\n",
    );
    for name in ["orders", "lookup", "other"] {
        put(
            &format!("definitions/{name}.sqlx"),
            &format!(
                "config {{ type: \"declaration\", database: \"p\", schema: \"raw\", name: \"{name}\" }}\n"
            ),
        );
    }
    put("definitions/report.sqlx", report);
    // an intermediate a kept output reads and the reduction may fold away
    put(
        "definitions/paid.sqlx",
        "config { type: \"view\" }\nSELECT id, amount, lookup_id FROM ${ref(\"orders\")} WHERE amount > 0\n",
    );
    put(
        "definitions/lookup_unique.sqlx",
        "config { type: \"assertion\" }\nSELECT id FROM ${ref(\"lookup\")} GROUP BY id HAVING COUNT(*) > 1\n",
    );
    put(
        "definitions/orders_have_ids.sqlx",
        "config { type: \"assertion\" }\nSELECT id FROM ${ref(\"paid\")} WHERE id IS NULL\n",
    );
    put(
        "definitions/other_unique.sqlx",
        "config { type: \"assertion\" }\nSELECT id FROM ${ref(\"other\")} GROUP BY id HAVING COUNT(*) > 1\n",
    );
    put(
        "definitions/dedup_lookup.sqlx",
        "config { type: \"view\" }\nSELECT DISTINCT id, label FROM ${ref(\"lookup\")}\n",
    );
    put(
        "definitions/plain_lookup.sqlx",
        "config { type: \"view\" }\nSELECT id, label FROM ${ref(\"lookup\")}\n",
    );
    files
}

/// Reads the lookup's label, so the join stays.
const JOIN_REPORT: &str = "config { type: \"table\" }\nSELECT p.id, p.amount, l.label FROM ${ref(\"paid\")} p LEFT JOIN ${ref(\"lookup\")} l ON p.lookup_id = l.id\n";
/// Reads the lookup twice, once de-duplicated: the two copies are one table when the lookup's key is a fact.
const MERGEABLE_REPORT: &str = "config { type: \"table\" }\nSELECT d.id, d.label, p.label AS plain_label FROM ${ref(\"dedup_lookup\")} d JOIN ${ref(\"plain_lookup\")} p ON d.id = p.id\n";

fn options(facts: bool) -> ReduceOptions {
    let sources = json!({
        "p.raw.orders": {"columns": {"id": "INT64", "amount": "INT64", "lookup_id": "INT64"}},
        "p.raw.lookup": {"columns": {"id": "INT64", "label": "STRING"}, "key": ["id"]},
        "p.raw.other": {"columns": {"id": "INT64"}, "key": ["id"]},
    });
    ReduceOptions {
        source_columns: sources.as_object().unwrap().clone(),
        max_seconds: 120.0,
        admission: AdmissionPolicy {
            authorized_facts: facts,
            ..AdmissionPolicy::default()
        },
        ..ReduceOptions::default()
    }
}

fn run(report: &str, options: &ReduceOptions) -> ProjectReduction {
    reduce_files(project(report), &["report".to_string()], options).unwrap()
}

fn entry<'a>(list: &'a [Value], name: &str) -> Option<&'a Value> {
    list.iter()
        .find(|e| e["model"].as_str().is_some_and(|m| m.ends_with(name)))
}

fn kinds(entry: &Value) -> Vec<String> {
    entry["kept_by"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["kind"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn an_assertion_on_a_source_a_kept_model_joins_is_retained() {
    let r = run(JOIN_REPORT, &options(false));
    assert!(r.verified, "{}", r.to_json());
    let kept = entry(&r.retained_assertions, "lookup_unique").expect("lookup_unique is kept");
    assert_eq!(kinds(kept)[0], "checks_kept_input");
    assert_eq!(kept["kept_by"][0]["table"], "p.raw.lookup");
    assert_eq!(kept["kept_by"][0]["read_by"], json!(["p.d.report"]));
    assert!(entry(&r.dropped_assertions, "lookup_unique").is_none());
    // the patch does not delete the file
    assert!(!r
        .files
        .iter()
        .any(|f| f.path.ends_with("lookup_unique.sqlx") && f.action == "delete"));
    assert_eq!(r.assertion_mode, "guarding");
}

#[test]
fn an_assertion_on_a_folded_intermediate_is_retained_and_still_checks_the_same_rows() {
    let r = run(JOIN_REPORT, &options(false));
    let kept = entry(&r.retained_assertions, "orders_have_ids").expect("kept");
    assert_eq!(kept["kept_by"][0]["table"], "p.d.paid");
    assert!(
        r.removed
            .iter()
            .all(|e| e["model"] != "p.d.orders_have_ids"),
        "{:?}",
        r.removed
    );
    assert!(r.verified);
}

#[test]
fn an_assertion_that_guards_nothing_a_kept_output_reads_is_dropped_with_its_reason() {
    let r = run(JOIN_REPORT, &options(false));
    let dropped = entry(&r.dropped_assertions, "other_unique").expect("dropped");
    assert_eq!(dropped["code"], "checks_unneeded_tables");
    assert_eq!(dropped["checks"], json!(["p.raw.other"]));
    assert!(dropped["why"]
        .as_str()
        .unwrap()
        .contains("no kept output reads"));
    assert!(entry(&r.retained_assertions, "other_unique").is_none());
}

#[test]
fn strict_mode_drops_no_assertion_and_names_why_each_stays() {
    let r = run(
        JOIN_REPORT,
        &ReduceOptions {
            assertions: AssertionMode::Strict,
            ..options(false)
        },
    );
    assert!(r.verified, "{}", r.to_json());
    assert!(
        r.dropped_assertions.is_empty(),
        "{:?}",
        r.dropped_assertions
    );
    assert_eq!(r.assertion_mode, "strict");
    for name in ["lookup_unique", "orders_have_ids", "other_unique"] {
        let kept = entry(&r.retained_assertions, name).unwrap_or_else(|| panic!("{name}"));
        assert!(kinds(kept).contains(&"strict_mode".to_string()), "{kept}");
        if name == "lookup_unique" {
            assert_eq!(kinds(kept)[0], "checks_kept_input", "{kept}");
        }
    }
    assert!(!r
        .files
        .iter()
        .any(|f| f.path.contains("_unique") && f.action == "delete"));
    // the declaration a kept assertion reads stays
    assert!(!r
        .files
        .iter()
        .any(|f| f.path.ends_with("other.sqlx") && f.action == "delete"));
}

#[test]
fn a_proof_that_used_a_declared_key_names_the_assertion_that_supplies_it() {
    let r = run(MERGEABLE_REPORT, &options(true));
    assert!(r.verified, "{}", r.to_json());
    assert!(
        r.moves.iter().any(|m| m.starts_with("merge")),
        "the key makes the two copies one table: {:?}",
        r.moves
    );
    let doc = r.to_json();
    let fact = doc["fact_dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["table"] == "p.raw.lookup")
        .expect("the key is listed");
    assert_eq!(fact["fact"], "key (id)");
    assert_eq!(fact["supplied_by"][0]["model"], "p.d.lookup_unique");
    assert_eq!(fact["used_by_proofs"], json!(["p.d.report"]));
    // the join is gone from the report, but the assertion that backs its fact stays, as written:
    // a proof under the fact must never rewrite the check of that fact
    let kept = entry(&r.retained_assertions, "lookup_unique").unwrap();
    assert!(kinds(kept).contains(&"supplies_fact".to_string()), "{kept}");
    assert_eq!(kept["handling"], "as_written");
    assert!(!r
        .files
        .iter()
        .any(|f| f.path.ends_with("lookup_unique.sqlx")));
}

#[test]
fn without_the_fact_the_same_move_is_not_made() {
    // the policy authorizes no declared fact: nothing may rest on the key
    let r = run(MERGEABLE_REPORT, &options(false));
    assert!(r.verified, "{}", r.to_json());
    assert!(
        !r.moves.iter().any(|m| m.starts_with("merge")),
        "{:?}",
        r.moves
    );
    let doc = r.to_json();
    let fact = doc["fact_dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["table"] == "p.raw.lookup")
        .unwrap();
    assert_eq!(fact["used_by_proofs"], json!([]));
}

#[test]
fn a_fact_whose_assertion_is_dropped_is_removed_before_the_search() {
    // `other` has a declared key and an assertion, but no kept output reads it
    let r = run(JOIN_REPORT, &options(true));
    assert!(r.verified, "{}", r.to_json());
    assert!(entry(&r.dropped_assertions, "other_unique").is_some());
    assert!(
        r.notes
            .iter()
            .any(|n| n.contains("p.raw.other: key (id)") && n.contains("no running assertion")),
        "{:?}",
        r.notes
    );
    let doc = r.to_json();
    let other = doc["fact_dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["table"] == "p.raw.other")
        .unwrap();
    assert_eq!(other["used_by_proofs"], json!([]));
    assert_eq!(other["stripped"], true);
}

#[test]
fn a_table_with_config_assertions_that_a_kept_action_reads_is_not_folded_away() {
    let mut files =
        project("config { type: \"table\" }\nSELECT id, amount FROM ${ref(\"stage\")}\n");
    files.insert(
        "definitions/stage.sqlx".into(),
        "config { type: \"view\", assertions: { nonNull: [\"id\"] } }\nSELECT id, amount FROM ${ref(\"orders\")} WHERE amount > 0\n".into(),
    );
    let r = reduce_files(files, &["report".to_string()], &options(false)).unwrap();
    assert!(r.verified, "{}", r.to_json());
    let kept = entry(&r.retained_assertions, "stage").expect("stage keeps its assertions");
    assert_eq!(kept["kind"], "config_assertions");
    assert!(r.removed.iter().all(|e| e["model"] != "p.d.stage"));
    assert!(r.dropped_assertions.iter().all(|e| e["config"] != true));
}

#[test]
fn a_fact_checked_only_by_a_disabled_assertion_is_not_used_by_a_proof() {
    // the assertion exists but never runs, so nothing checks the declared key: the merge that
    // needs it is not made
    let mut files = project(MERGEABLE_REPORT);
    files.insert(
        "definitions/lookup_unique.sqlx".into(),
        "config { type: \"assertion\", disabled: true }\nSELECT id FROM ${ref(\"lookup\")} GROUP BY id HAVING COUNT(*) > 1\n".into(),
    );
    let r = reduce_files(files, &["report".to_string()], &options(true)).unwrap();
    assert!(r.verified, "{}", r.to_json());
    assert!(
        !r.moves.iter().any(|m| m.starts_with("merge")),
        "{:?}",
        r.moves
    );
    assert!(
        r.notes
            .iter()
            .any(|n| n.contains("p.raw.lookup: key (id)") && n.contains("no running assertion")),
        "{:?}",
        r.notes
    );
    let doc = r.to_json();
    let fact = doc["fact_dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["table"] == "p.raw.lookup")
        .unwrap();
    assert_eq!(fact["stripped"], true);
    assert_eq!(fact["used_by_proofs"], json!([]));
}

/// A declared source `src.orders`, a kept model reading it and an assertion on it, nothing else.
fn declared_orders_project() -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    let mut put = |path: &str, text: &str| {
        files.insert(path.to_string(), text.to_string());
    };
    put(
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: d\n",
    );
    put(
        "definitions/orders.sqlx",
        "config { type: \"declaration\", database: \"p\", schema: \"src\", name: \"orders\" }\n",
    );
    put(
        "definitions/report.sqlx",
        "config { type: \"table\" }\nSELECT id, amount FROM ${ref(\"src\", \"orders\")} WHERE amount > 0\n",
    );
    put(
        "definitions/orders_have_ids.sqlx",
        "config { type: \"assertion\" }\nSELECT id FROM ${ref(\"src\", \"orders\")} WHERE id IS NULL\n",
    );
    files
}

fn reduce_declared_orders(keep_assertions: bool, assertions: AssertionMode) -> ProjectReduction {
    let options = ReduceOptions {
        keep_assertions,
        assertions,
        max_seconds: 60.0,
        ..ReduceOptions::default()
    };
    reduce_files(declared_orders_project(), &["report".to_string()], &options).unwrap()
}

#[test]
fn keep_assertions_retains_an_assertion_on_a_declared_source_a_kept_model_reads() {
    for mode in [AssertionMode::Guarding, AssertionMode::Strict] {
        let r = reduce_declared_orders(true, mode);
        assert!(r.verified, "{}", r.to_json());
        let kept = entry(&r.retained_assertions, "orders_have_ids")
            .unwrap_or_else(|| panic!("the assertion is kept in {mode:?}: {}", r.to_json()));
        assert_eq!(kinds(kept)[0], "checks_kept_input");
        assert_eq!(kept["kept_by"][0]["table"], "p.src.orders");
        assert_eq!(kept["kept_by"][0]["read_by"], json!(["p.d.report"]));
        assert!(
            r.dropped_assertions.is_empty(),
            "{:?}",
            r.dropped_assertions
        );
        assert!(
            !r.files
                .iter()
                .any(|f| f.path.ends_with("orders_have_ids.sqlx") && f.action == "delete"),
            "the patch must not delete the assertion"
        );
        // the declaration it reads stays too
        assert!(!r
            .files
            .iter()
            .any(|f| f.path.ends_with("orders.sqlx") && f.action == "delete"));
    }
}

#[test]
fn without_keep_assertions_the_same_project_reduces_the_same_way() {
    let with = reduce_declared_orders(true, AssertionMode::Guarding);
    let without = reduce_declared_orders(false, AssertionMode::Guarding);
    assert_eq!(with.retained_assertions, without.retained_assertions);
    assert_eq!(with.dropped_assertions, without.dropped_assertions);
    assert_eq!(with.removed, without.removed);
    assert_eq!(with.files.len(), without.files.len());
}
