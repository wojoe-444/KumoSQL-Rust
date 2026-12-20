//! Assuming that enabled, retained assertions pass (`ReduceOptions::assume_assertions`): the
//! reduction, `verify` and `apply-plan` may rest a move on a declared fact that such an assertion
//! states, the proof stays conditional and the report names the assertion. A fact stated only by
//! a declaration, by a disabled or computed-disabled assertion, by a dropped assertion, or that a
//! contract records as violated, is never assumed. Synthetic `shop` projects, offline.

use std::collections::BTreeMap;

use kumosql_refactor::project_reduction::stack::{apply_plan, parse_plan};
use kumosql_refactor::project_reduction::verify::verify_states;
use kumosql_refactor::project_reduction::{
    reduce_files, ProjectReduction, ReduceOptions, WithheldFact,
};
use serde_json::{json, Value};

const UNIQUE: &str = "config { type: \"assertion\" }\nSELECT id FROM ${ref(\"customers\")} GROUP BY id HAVING COUNT(*) > 1\n";

/// `report` reads the customers twice, once de-duplicated: with the key of `shop.customers` the
/// two copies are one table, and the reduction merges them.
fn project(unique_assertion: &str) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    let mut put = |path: &str, text: &str| {
        files.insert(path.to_string(), text.to_string());
    };
    put(
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: d\n",
    );
    for name in ["orders", "customers"] {
        put(
            &format!("definitions/{name}.sqlx"),
            &format!(
                "config {{ type: \"declaration\", database: \"p\", schema: \"shop\", name: \"{name}\" }}\n"
            ),
        );
    }
    put("definitions/customers_unique.sqlx", unique_assertion);
    put(
        "definitions/dedup_customers.sqlx",
        "config { type: \"view\" }\nSELECT DISTINCT id, name FROM ${ref(\"customers\")}\n",
    );
    put(
        "definitions/plain_customers.sqlx",
        "config { type: \"view\" }\nSELECT id, name FROM ${ref(\"customers\")}\n",
    );
    put(
        "definitions/report.sqlx",
        "config { type: \"table\" }\nSELECT d.id, d.name, p.name AS plain_name FROM ${ref(\"dedup_customers\")} d JOIN ${ref(\"plain_customers\")} p ON d.id = p.id\n",
    );
    files
}

fn sources() -> serde_json::Map<String, Value> {
    json!({
        "p.shop.orders": {"columns": {"id": "INT64", "customer_id": "INT64"}, "key": ["id"]},
        "p.shop.customers": {"columns": {"id": "INT64", "name": "STRING"}, "key": ["id"]},
    })
    .as_object()
    .unwrap()
    .clone()
}

/// What the commands use by default: enabled, retained assertions are assumed to pass.
fn assuming() -> ReduceOptions {
    ReduceOptions {
        source_columns: sources(),
        max_seconds: 120.0,
        assume_assertions: true,
        ..ReduceOptions::default()
    }
}

/// `--strict-admission`: no data assumption at all.
fn strict() -> ReduceOptions {
    ReduceOptions {
        assume_assertions: false,
        ..assuming()
    }
}

fn keep() -> Vec<String> {
    vec!["report".to_string()]
}

fn run(files: BTreeMap<String, String>, options: &ReduceOptions) -> ProjectReduction {
    reduce_files(files, &keep(), options).unwrap()
}

fn merged(r: &ProjectReduction) -> bool {
    r.moves.iter().any(|m| m.starts_with("merge"))
}

fn fact<'a>(doc: &'a Value, table: &str) -> &'a Value {
    doc["fact_dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["table"] == table)
        .unwrap_or_else(|| panic!("{table} in {}", doc["fact_dependencies"]))
}

fn patched(files: &BTreeMap<String, String>, r: &ProjectReduction) -> BTreeMap<String, String> {
    let mut out = files.clone();
    for change in &r.files {
        if change.action == "delete" {
            out.remove(&change.path);
        } else {
            out.insert(change.path.clone(), change.after.clone());
        }
    }
    out
}

#[test]
fn a_move_resting_on_an_enabled_retained_assertion_is_taken_and_stays_conditional() {
    let r = run(project(UNIQUE), &assuming());
    assert!(r.verified, "{}", r.to_json());
    assert!(merged(&r), "{:?}", r.moves);
    let doc = r.to_json();
    assert_eq!(doc["proof_outcome"], "conditional");
    let key = fact(&doc, "p.shop.customers");
    assert_eq!(key["fact"], "key (id)");
    assert_eq!(key["admitted_as"], "assumed_passing_assertion");
    assert_eq!(key["supplied_by"][0]["model"], "p.d.customers_unique");
    assert_eq!(key["used_by_proofs"], json!(["p.d.report"]));
    // every assumed assertion is an assumption of the patch, by name
    assert!(
        doc["assumptions"].as_array().unwrap().iter().any(|a| {
            let a = a.as_str().unwrap();
            a.starts_with("assumed to pass") && a.contains("p.d.customers_unique")
        }),
        "{}",
        doc["assumptions"]
    );
    assert_eq!(doc["fact_admission"]["assume_assertions"], true);
    assert_eq!(doc["fact_admission"]["authorized_facts"], true);
    assert_eq!(
        doc["fact_admission"]["assumed"],
        json!(["p.shop.customers: key (id)"])
    );
    // the assertion behind the fact stays exactly as written
    assert!(!r
        .files
        .iter()
        .any(|f| f.path.ends_with("customers_unique.sqlx")));
}

#[test]
fn the_same_move_is_refused_under_strict_admission() {
    let r = run(project(UNIQUE), &strict());
    assert!(r.verified, "{}", r.to_json());
    assert!(!merged(&r), "{:?}", r.moves);
    let doc = r.to_json();
    assert_eq!(doc["proof_outcome"], "unconditional");
    let key = fact(&doc, "p.shop.customers");
    assert_eq!(key["used_by_proofs"], json!([]));
    assert!(key.get("admitted_as").is_none(), "{key}");
    assert_eq!(doc["fact_admission"]["authorized_facts"], false);
    assert_eq!(doc["fact_admission"]["assume_assertions"], false);
}

#[test]
fn a_declaration_without_an_assertion_is_not_assumed() {
    // `shop.orders` has a declared key that no assertion states: with an assumed fact elsewhere
    // the declaration is left out of the search rather than authorized with it
    let r = run(project(UNIQUE), &assuming());
    let doc = r.to_json();
    let orders = fact(&doc, "p.shop.orders");
    assert_eq!(orders["stripped"], true);
    assert_eq!(orders["withheld"], "declaration_only");
    assert!(r
        .notes
        .iter()
        .any(|n| n.contains("p.shop.orders: key (id)") && n.contains("only a declaration")));
}

#[test]
fn a_disabled_assertion_is_never_assumed() {
    let disabled = UNIQUE.replace("type: \"assertion\"", "type: \"assertion\", disabled: true");
    let r = run(project(&disabled), &assuming());
    assert!(r.verified, "{}", r.to_json());
    assert!(!merged(&r), "{:?}", r.moves);
    let doc = r.to_json();
    let key = fact(&doc, "p.shop.customers");
    assert_eq!(key["withheld"], "no_running_assertion");
    assert_eq!(key["used_by_proofs"], json!([]));
    assert_eq!(doc["fact_admission"]["authorized_facts"], false);
}

#[test]
fn a_computed_disabled_assertion_is_never_assumed() {
    let computed = UNIQUE.replace(
        "type: \"assertion\"",
        "type: \"assertion\", disabled: dataform.projectConfig.vars.skip_checks === \"true\"",
    );
    let r = run(project(&computed), &assuming());
    assert!(r.verified, "{}", r.to_json());
    assert!(!merged(&r), "{:?}", r.moves);
    let doc = r.to_json();
    assert_eq!(fact(&doc, "p.shop.customers")["stripped"], true);
}

#[test]
fn a_dropped_assertion_is_never_assumed() {
    // the key is stated by an assertion on a table no kept output reads: it is dropped, and the
    // fact it states goes with it
    let mut files = project(UNIQUE);
    files.insert(
        "definitions/orders_unique.sqlx".into(),
        "config { type: \"assertion\" }\nSELECT id FROM ${ref(\"orders\")} GROUP BY id HAVING COUNT(*) > 1\n".into(),
    );
    let r = run(files, &assuming());
    assert!(r
        .dropped_assertions
        .iter()
        .any(|d| d["model"] == "p.d.orders_unique"));
    let doc = r.to_json();
    let orders = fact(&doc, "p.shop.orders");
    assert_eq!(orders["withheld"], "no_running_assertion");
    assert!(!doc["fact_admission"]["assumed"]
        .as_array()
        .unwrap()
        .contains(&json!("p.shop.orders: key (id)")));
}

#[test]
fn a_fact_with_a_failed_observation_is_never_assumed() {
    let options = ReduceOptions {
        withheld_facts: vec![WithheldFact::Key {
            table: "shop.customers".into(),
            columns: vec!["ID".into()],
        }],
        ..assuming()
    };
    let r = run(project(UNIQUE), &options);
    assert!(r.verified, "{}", r.to_json());
    assert!(!merged(&r), "{:?}", r.moves);
    let doc = r.to_json();
    let key = fact(&doc, "p.shop.customers");
    assert_eq!(key["withheld"], "failed_observation");
    assert_eq!(key["used_by_proofs"], json!([]));
    assert!(r.notes.iter().any(|n| n.contains("failed check")));
}

#[test]
fn check_sql_is_attached_to_each_assertion_backed_fact_when_asked() {
    let options = ReduceOptions {
        fact_check_sql: true,
        ..strict()
    };
    let r = run(project(UNIQUE), &options);
    assert!(!merged(&r));
    let doc = r.to_json();
    let key = fact(&doc, "p.shop.customers");
    let sql = key["check_sql"]["sql"].as_str().expect("check SQL");
    assert!(
        sql.contains("p.shop.customers") && sql.contains("id"),
        "{sql}"
    );
    assert!(kumosql_sql::validate_readonly_query(sql).is_ok());
    // a declaration-only fact has no assertion to check
    assert!(fact(&doc, "p.shop.orders").get("check_sql").is_none());
    assert!(r.notes.iter().any(|n| n.contains("check_sql")));
}

#[test]
fn verify_assumes_the_assertion_only_while_the_head_still_runs_it() {
    let base = project(UNIQUE);
    let reduction = run(base.clone(), &assuming());
    assert!(merged(&reduction));
    let head = patched(&base, &reduction);

    let proved = verify_states(base.clone(), head.clone(), &keep(), &assuming()).unwrap();
    assert!(proved.verified(), "{:?}", proved.outputs);
    assert_eq!(proved.proof_outcome(), "conditional");
    assert!(proved
        .assumptions()
        .iter()
        .any(|a| a.starts_with("assumed to pass") && a.contains("p.d.customers_unique")));

    // the exact same head is not proved without the assumption
    let refused = verify_states(base.clone(), head.clone(), &keep(), &strict()).unwrap();
    assert!(!refused.verified(), "{:?}", refused.outputs);

    // nor when the head switches the assertion off
    let mut off = head;
    off.insert(
        "definitions/customers_unique.sqlx".into(),
        UNIQUE.replace("type: \"assertion\"", "type: \"assertion\", disabled: true"),
    );
    let disabled = verify_states(base, off, &keep(), &assuming()).unwrap();
    assert!(!disabled.verified(), "{:?}", disabled.outputs);
}

#[test]
fn apply_plan_proves_a_reduction_resting_on_an_assumed_assertion() {
    let plan = parse_plan(r#"{"keep": ["report"], "steps": [{"op": "reduce"}]}"#).unwrap();
    let run = apply_plan(project(UNIQUE), &plan, &[], &assuming()).unwrap();
    assert!(
        run.verification.verified(),
        "{:?}",
        run.verification.outputs
    );
    assert_eq!(run.verification.proof_outcome(), "conditional");
    assert!(run.patch().contains("report"));

    let strict_run = apply_plan(project(UNIQUE), &plan, &[], &strict()).unwrap();
    assert_eq!(strict_run.verification.proof_outcome(), "unconditional");
    // without the assumption the merge is not part of the final state
    assert_ne!(strict_run.patch(), run.patch());
}

#[test]
fn an_assertion_that_lets_null_keys_repeat_does_not_establish_a_declared_key() {
    // `COUNT(id)` skips NULL keys, so the check passes with two NULL ids: it keeps its place as a
    // guard but is not the assertion a proof may assume
    let weaker = UNIQUE.replace("COUNT(*)", "COUNT(id)");
    let r = run(project(&weaker), &assuming());
    assert!(r.verified, "{}", r.to_json());
    assert!(!merged(&r), "{:?}", r.moves);
    let doc = r.to_json();
    let key = fact(&doc, "p.shop.customers");
    assert_eq!(key["used_by_proofs"], json!([]));
    assert_ne!(key["admitted_as"], "assumed_passing_assertion");
}

/// `report` unions the customers' emails twice, once without the NULL ones: with `email` NOT NULL
/// the two views are one table.
fn not_null_project(assertion: &str) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    let mut put = |path: &str, text: &str| {
        files.insert(path.to_string(), text.to_string());
    };
    put(
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: d\n",
    );
    put(
        "definitions/customers.sqlx",
        "config { type: \"declaration\", database: \"p\", schema: \"shop\", name: \"customers\" }\n",
    );
    put("definitions/email_present.sqlx", assertion);
    put(
        "definitions/known_emails.sqlx",
        "config { type: \"view\" }\nSELECT id, email FROM ${ref(\"customers\")} WHERE email IS NOT NULL\n",
    );
    put(
        "definitions/all_emails.sqlx",
        "config { type: \"view\" }\nSELECT id, email FROM ${ref(\"customers\")}\n",
    );
    put(
        "definitions/report.sqlx",
        "config { type: \"table\" }\nSELECT id, email FROM ${ref(\"known_emails\")}\nUNION ALL\nSELECT id, email FROM ${ref(\"all_emails\")}\n",
    );
    files
}

fn not_null_options(assume: bool) -> ReduceOptions {
    ReduceOptions {
        source_columns: json!({
            "p.shop.customers": {"columns": {"id": "INT64", "email": "STRING"}, "not_null": ["email"]},
        })
        .as_object()
        .unwrap()
        .clone(),
        assume_assertions: assume,
        ..assuming()
    }
}

const NOT_NULL: &str =
    "config { type: \"assertion\" }\nSELECT * FROM ${ref(\"customers\")} WHERE email IS NULL\n";

#[test]
fn a_not_null_column_an_enabled_assertion_checks_is_assumed_and_disclosed() {
    let r = run(not_null_project(NOT_NULL), &not_null_options(true));
    let doc = r.to_json();
    assert_eq!(
        doc["fact_admission"]["assumed"],
        json!(["p.shop.customers: not null email"]),
        "{doc:#}"
    );
    let fact = fact(&doc, "p.shop.customers");
    assert_eq!(fact["admitted_as"], "assumed_passing_assertion", "{doc:#}");
    // the move that merges the two views rests on it: conditional, and the assertion is named
    assert!(r.verified && merged(&r), "{:?}\n{doc:#}", r.moves);
    assert_eq!(doc["proof_outcome"], "conditional", "{doc:#}");
    assert_eq!(fact["used_by_proofs"], json!(["p.d.report"]), "{doc:#}");
    assert!(
        doc["assumptions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a.as_str().unwrap().contains("p.d.email_present")),
        "{doc:#}"
    );

    let strict_run = run(not_null_project(NOT_NULL), &not_null_options(false));
    assert!(!merged(&strict_run), "{:?}", strict_run.moves);
    let strict = strict_run.to_json();
    assert_eq!(strict["fact_admission"]["assumed"], json!([]), "{strict:#}");
    assert_eq!(strict["fact_admission"]["authorized_facts"], false);

    let disabled = NOT_NULL.replace("type: \"assertion\"", "type: \"assertion\", disabled: true");
    let off = run(not_null_project(&disabled), &not_null_options(true)).to_json();
    assert_eq!(off["fact_admission"]["assumed"], json!([]), "{off:#}");
}
