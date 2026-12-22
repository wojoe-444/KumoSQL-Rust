//! `kumosql prove-models`: two models of one project proved equal through the models upstream of
//! them, or source rows on which they differ, and what each flag lets the proof rest on.
//! Synthetic `shop` project. Offline.

use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::Command;
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Shop(PathBuf);

impl Drop for Shop {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(cwd: &Path, args: &[&str]) -> (Option<i32>, Value) {
    let out = Process::new(BIN)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .expect("spawn kumosql");
    let doc = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    (out.status.code(), doc)
}

impl Shop {
    /// `stg_b` is `stg_a` written another way, `stg_c` reads a copy of the table, and each has a
    /// report over it. The project names tables with a database; the schema, the contracts and
    /// the saved equivalence leave it out.
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "kumosql-cli-prove-models-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let shop = Shop(dir);
        shop.write(
            "p/workflow_settings.yaml",
            "defaultProject: proj\ndefaultDataset: shop\n",
        );
        for table in ["orders", "orders_copy", "customers"] {
            shop.write(
                &format!("p/definitions/{table}.sqlx"),
                &format!(
                    "config {{ type: \"declaration\", schema: \"raw\", name: \"{table}\" }}\n"
                ),
            );
        }
        for (name, sql) in [
            (
                "stg_a",
                "SELECT order_id, customer_id, amount FROM ${ref(\"orders\")} WHERE amount > 0",
            ),
            (
                "stg_b",
                "SELECT o.order_id, o.customer_id, o.amount FROM (SELECT * FROM \
                 ${ref(\"orders\")}) AS o WHERE 0 < o.amount",
            ),
            (
                "stg_c",
                "SELECT order_id, customer_id, amount FROM ${ref(\"orders_copy\")} WHERE amount > 0",
            ),
            (
                "joined",
                "SELECT o.order_id FROM ${ref(\"orders\")} AS o LEFT JOIN ${ref(\"customers\")} \
                 AS c ON o.customer_id = c.id",
            ),
            ("plain", "SELECT order_id FROM ${ref(\"orders\")}"),
        ] {
            shop.model(name, "view", sql);
        }
        for (report, from) in [
            ("rep_a", "stg_a"),
            ("rep_b", "stg_b"),
            ("rep_all", "orders"),
        ] {
            shop.model(
                report,
                "table",
                &format!(
                    "SELECT customer_id, MAX(amount) AS top FROM ${{ref(\"{from}\")}} GROUP BY \
                     customer_id"
                ),
            );
        }
        shop.write(
            "schema.sql",
            "CREATE TABLE raw.orders (order_id INT64, customer_id INT64, amount INT64);\n\
             CREATE TABLE raw.orders_copy (order_id INT64, customer_id INT64, amount INT64);\n\
             CREATE TABLE raw.customers (id INT64, name STRING);\n",
        );
        shop
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.0.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn model(&self, name: &str, kind: &str, sql: &str) {
        self.write(
            &format!("p/definitions/{name}.sqlx"),
            &format!("config {{ type: \"{kind}\" }}\n{sql}\n"),
        );
    }

    /// The document of `prove-models p LEFT RIGHT ...`, checked against its JSON Schema.
    fn prove(&self, args: &[&str]) -> Value {
        let mut all = vec!["--no-config", "prove-models", "p"];
        all.extend_from_slice(args);
        let (code, doc) = run(&self.0, &all);
        assert_eq!(code, Some(0), "{args:?}: {doc:#}");
        let schema: Value = serde_json::from_str(Command::ProveModels.json_schema()).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        let errors: Vec<_> = validator.iter_errors(&doc).map(|e| e.to_string()).collect();
        assert!(errors.is_empty(), "{args:?}: {errors:#?}\n{doc:#}");
        doc
    }
}

fn permitted(doc: &Value) -> bool {
    doc["admission"]["permitted"].as_bool().unwrap()
}

#[test]
fn equal_staging_models_carry_the_proof_of_their_reports() {
    let shop = Shop::new();
    let doc = shop.prove(&["rep_a", "rep_b"]);
    assert_eq!(doc["status"], "equivalent", "{doc:#}");
    assert_eq!(doc["method"], "layers");
    assert_eq!(doc["left"], "proj.shop.rep_a");
    assert_eq!(
        doc["lemmas"],
        json!(["proj.shop.stg_b ≡ proj.shop.stg_a"]),
        "{doc:#}"
    );
    assert!(permitted(&doc), "{doc:#}");
    // one model given twice needs no proof
    let doc = shop.prove(&["rep_a", "shop.rep_a"]);
    assert_eq!(doc["method"], "same");
    assert_eq!(doc["proof_outcome"], "unconditional");
}

#[test]
fn two_models_that_differ_come_with_source_rows() {
    let shop = Shop::new();
    let doc = shop.prove(&["rep_a", "rep_all"]);
    assert_eq!(doc["status"], "not_equivalent", "{doc:#}");
    assert!(!permitted(&doc));
    let example = &doc["counterexample"];
    assert_ne!(example["left_rows"], example["right_rows"]);
    assert!(
        example["tables"]["proj.raw.orders"].is_array(),
        "the rows are those of the source, not of a staging model: {doc:#}"
    );
    // the search is bounded by the flags
    let (code, doc) = run(
        &shop.0,
        &[
            "prove-models",
            "p",
            "rep_a",
            "rep_all",
            "--search-trials",
            "0",
        ],
    );
    assert_eq!(code, Some(2), "{doc:#}");
}

#[test]
pub(crate) fn a_schema_that_leaves_out_the_project_still_lists_the_source_columns() {
    let shop = Shop::new();
    let described = |args: &[&str]| {
        let doc = shop.prove(args);
        doc["counterexample"]["description"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert!(described(&["rep_a", "rep_all"]).contains("no schema listed"));
    let with = described(&["rep_a", "rep_all", "--schema", "schema.sql"]);
    assert!(!with.contains("no schema listed"), "{with}");
}

#[test]
fn a_saved_equivalence_is_assumed_only_when_asked_and_admitted_only_with_data() {
    let shop = Shop::new();
    // an enabled assertion authorizes the fact it states; it must not authorize the equivalence
    shop.write(
        "p/definitions/customers_unique.sqlx",
        "config { type: \"assertion\" }\nSELECT id FROM ${ref(\"customers\")} GROUP BY id \
         HAVING COUNT(*) > 1\n",
    );
    shop.write(
        "p/definitions/customers.sqlx",
        "config { type: \"declaration\", schema: \"raw\", name: \"customers\", uniqueKey: [\"id\"] }\n",
    );
    for entry in [
        &["raw.orders", "raw.orders_copy", "--whole"][..],
        &["raw.orders", "raw.old_orders", "order_id=id"][..],
    ] {
        let mut args = vec!["equivalence", "add", "--data-dir", "home"];
        args.extend_from_slice(entry);
        let (code, doc) = run(&shop.0, &args);
        assert_eq!(code, Some(0), "{doc:#}");
    }
    let pair = ["stg_a", "stg_c", "--schema", "schema.sql"];
    let with = |extra: &[&str]| {
        let mut args = pair.to_vec();
        args.extend_from_slice(extra);
        shop.prove(&args)
    };
    let doc = with(&[]);
    assert_eq!(doc["status"], "not_equivalent", "{doc:#}");
    assert_eq!(doc["equivalences"], json!([]));

    let doc = with(&["--equivalences", "--data-dir", "home"]);
    assert_eq!(doc["status"], "equivalent", "{doc:#}");
    assert_eq!(
        doc["equivalences"],
        json!(["proj.raw.orders_copy ≡ proj.raw.orders"])
    );
    assert_eq!(doc["proof_outcome"], "conditional");
    assert_eq!(doc["fact_admission"]["authorized_facts"], true, "{doc:#}");
    assert!(!permitted(&doc), "{doc:#}");
    // the entry of one renamed column is no premise, and says so
    assert_eq!(doc["skipped_equivalences"].as_array().unwrap().len(), 1);

    let doc = with(&["--equivalences", "--data-dir", "home", "--admit", "data"]);
    assert!(permitted(&doc), "{doc:#}");

    // a proof that needs none rests on none
    let doc = shop.prove(&["rep_a", "rep_b", "--equivalences", "--data-dir", "home"]);
    assert_eq!(doc["equivalences"], json!([]), "{doc:#}");
    assert!(permitted(&doc));

    let (code, _) = run(
        &shop.0,
        &["prove-models", "p", "rep_a", "rep_b", "--data-dir", "home"],
    );
    assert_eq!(code, Some(2), "--data-dir needs --equivalences");
}

#[test]
pub(crate) fn a_contract_counts_when_an_assertion_states_it_or_data_is_admitted() {
    let shop = Shop::new();
    for origin in ["asserted", "declared"] {
        shop.write(
            &format!("{origin}.json"),
            &json!({"schema": "kumosql/contracts/v1", "contracts": [{
                "id": "customers_key",
                "origin": origin,
                "fact": {"kind": "unique", "relation": "raw.customers", "columns": ["id"]},
            }]})
            .to_string(),
        );
    }
    let with = |extra: &[&str]| {
        let mut args = vec!["joined", "plain", "--schema", "schema.sql"];
        args.extend_from_slice(extra);
        shop.prove(&args)
    };
    let doc = with(&[]);
    assert_eq!(doc["status"], "not_equivalent", "{doc:#}");

    let doc = with(&["--conditions"]);
    assert_eq!(doc["status"], "conditional", "{doc:#}");
    assert_eq!(doc["conditions"][0]["table"], "proj.raw.customers");
    assert!(!permitted(&doc));

    let doc = with(&["--contracts", "asserted.json"]);
    assert_eq!(doc["status"], "equivalent", "{doc:#}");
    assert_eq!(doc["proof_outcome"], "conditional");
    assert_eq!(
        doc["fact_dependencies"][0]["assertions"],
        json!(["customers_key"])
    );
    assert!(permitted(&doc), "{doc:#}");
    let doc = with(&["--contracts", "asserted.json", "--strict-admission"]);
    assert_eq!(doc["status"], "equivalent", "{doc:#}");
    assert!(!permitted(&doc), "{doc:#}");

    let doc = with(&["--contracts", "declared.json"]);
    assert_eq!(doc["status"], "not_equivalent", "{doc:#}");
    assert!(doc["excluded_contracts"][0]
        .as_str()
        .unwrap()
        .contains("customers_key"));
    let doc = with(&["--contracts", "declared.json", "--admit", "data"]);
    assert!(permitted(&doc), "{doc:#}");
}

/// `items` keeps an array whose order leaves ties open; beside it `spend` is written two ways.
fn beside_a_tie(shop: &Shop) {
    for (name, spend) in [
        (
            "wrapped",
            "SELECT account_id, total FROM (SELECT account_id, total FROM ${ref(\"totals\")}) AS \
             w WHERE TRUE",
        ),
        ("direct", "SELECT account_id, total FROM ${ref(\"totals\")}"),
    ] {
        shop.model(
            name,
            "table",
            &format!(
                "WITH x AS (SELECT account_id, ARRAY(SELECT AS STRUCT tag FROM UNNEST(tags) tag \
                 ORDER BY tag) AS t FROM ${{ref(\"accounts\")}}), spend AS ({spend}) SELECT \
                 x.account_id, x.t, spend.total FROM x LEFT JOIN spend USING (account_id)"
            ),
        );
    }
    for table in ["accounts", "totals"] {
        shop.write(
            &format!("p/definitions/{table}.sqlx"),
            &format!("config {{ type: \"declaration\", schema: \"raw\", name: \"{table}\" }}\n"),
        );
    }
}

#[test]
pub(crate) fn congruence_proves_an_edit_beside_a_tie_only_with_the_shared_choice() {
    let shop = Shop::new();
    beside_a_tie(&shop);
    let doc = shop.prove(&["wrapped", "direct"]);
    assert_eq!(doc["status"], "unknown", "{doc:#}");
    let doc = shop.prove(&["wrapped", "direct", "--congruence"]);
    assert_eq!(doc["status"], "unknown", "{doc:#}");
    let doc = shop.prove(&["wrapped", "direct", "--congruence", "--shared-choice"]);
    assert_eq!(doc["status"], "equivalent", "{doc:#}");
    assert_eq!(doc["method"], "congruence");
    assert_eq!(doc["proof_outcome"], "conditional");
    assert!(!permitted(&doc), "no category admits a shared choice");
}

#[test]
pub(crate) fn ties_and_limits_are_assumed_alike_only_when_the_caller_says_so() {
    let shop = Shop::new();
    for (name, from) in [("ranked_a", "stg_a"), ("ranked_b", "stg_b")] {
        shop.model(
            name,
            "table",
            &format!(
                "SELECT order_id, ROW_NUMBER() OVER (PARTITION BY customer_id ORDER BY amount) \
                 AS n FROM ${{ref(\"{from}\")}}"
            ),
        );
    }
    for (name, from) in [("some_a", "stg_a"), ("some_b", "stg_b")] {
        shop.model(
            name,
            "table",
            &format!("SELECT order_id FROM ${{ref(\"{from}\")}} ORDER BY amount LIMIT 10"),
        );
    }
    let doc = shop.prove(&["ranked_a", "ranked_b", "--admit", "universal"]);
    assert!(!permitted(&doc), "{doc:#}");
    let doc = shop.prove(&[
        "ranked_a",
        "ranked_b",
        "--admit",
        "universal",
        "--same-tie-breaking",
    ]);
    assert_eq!(doc["status"], "equivalent", "{doc:#}");
    assert!(permitted(&doc), "{doc:#}");
    assert_eq!(doc["proof_outcome"], "conditional");

    let doc = shop.prove(&["some_a", "some_b", "--admit", "universal"]);
    assert!(!permitted(&doc), "{doc:#}");
    let doc = shop.prove(&[
        "some_a",
        "some_b",
        "--admit",
        "universal",
        "--stable-selection",
    ]);
    assert!(permitted(&doc), "{doc:#}");
    assert_eq!(doc["proof_outcome"], "conditional");
}

#[test]
pub(crate) fn admit_execution_accepts_one_date_for_both_models() {
    let shop = Shop::new();
    for (name, from) in [("dated_a", "stg_a"), ("dated_b", "stg_b")] {
        shop.model(
            name,
            "table",
            &format!("SELECT order_id, CURRENT_DATE() AS as_of FROM ${{ref(\"{from}\")}}"),
        );
    }
    let doc = shop.prove(&["dated_a", "dated_b", "--admit", "universal"]);
    assert!(!permitted(&doc), "{doc:#}");
    let doc = shop.prove(&["dated_a", "dated_b", "--admit", "universal,execution"]);
    assert_eq!(doc["status"], "equivalent", "{doc:#}");
    assert!(permitted(&doc), "{doc:#}");
    assert_eq!(doc["proof_outcome"], "conditional");
    let (code, _) = run(
        &shop.0,
        &["prove-models", "p", "dated_a", "dated_b", "--admit", "user"],
    );
    assert_eq!(code, Some(2));
}

#[test]
pub(crate) fn a_compiled_graph_supplies_the_sql_a_helper_hides() {
    let shop = Shop::new();
    shop.write(
        "p/includes/cols.js",
        "function pick() { return new Date() > 0 ? 'order_id' : 'amount'; }\n\
         module.exports = { pick };\n",
    );
    shop.model(
        "hidden",
        "table",
        "SELECT ${cols.pick()} FROM ${ref(\"orders\")}",
    );
    let action = |name: &str, kind: &str| {
        json!({
            "type": kind,
            "target": {"database": "proj", "schema": "shop", "name": name},
            "fileName": format!("definitions/{name}.sqlx"),
            "query": "SELECT order_id FROM `proj.raw.orders`",
            "dependencyTargets": [{"database": "proj", "schema": "raw", "name": "orders"}],
        })
    };
    shop.write(
        "graph.json",
        &json!({
            "tables": [action("hidden", "table"), action("plain", "view")],
            "declarations": [{
                "target": {"database": "proj", "schema": "raw", "name": "orders"},
                "fileName": "definitions/orders.sqlx",
            }],
        })
        .to_string(),
    );
    let doc = shop.prove(&["hidden", "plain"]);
    assert_eq!(doc["status"], "unknown", "{doc:#}");
    let doc = shop.prove(&["hidden", "plain", "--compiled", "graph.json"]);
    assert_eq!(doc["status"], "equivalent", "{doc:#}");
    assert!(doc["resolution"]["from_compiled_graph"].as_u64().unwrap() >= 2);
}

#[test]
fn a_model_whose_rows_depend_on_its_runs_and_a_wrong_name_are_not_compared() {
    let shop = Shop::new();
    shop.model(
        "grows",
        "incremental",
        "SELECT order_id FROM ${ref(\"orders\")}",
    );
    let doc = shop.prove(&["grows", "plain"]);
    assert_eq!(doc["status"], "unknown", "{doc:#}");
    assert!(doc["reason"].as_str().unwrap().contains("is incremental"));
    let (code, doc) = run(&shop.0, &["prove-models", "p", "nope", "plain"]);
    assert_eq!(code, Some(2));
    assert_eq!(
        doc["error"]["message"],
        "nope is not a model of the loaded project"
    );
}
