//! What a proof can be told and asked through the binary: `prove --statements`, `--facts` and
//! `--now`, and the contracts a caller vouches for with `--trust-checks`, `--trust-enforcement` and
//! `--snapshot`. Also the statistics `join-order` collects from data files.

use kumosql_cli::Command;
use serde_json::{json, Value};

use crate::job_procedures::Folder;

const KEY: &str = "fact1:fc14e98dcfd32716c20cd741e4098e84";

fn prove(folder: &Folder, left: &str, right: &str, more: &[&str]) -> Value {
    folder.report(Command::Prove, &[left, right], more)
}

#[test]
fn prove_compares_scripts_statement_by_statement() {
    let folder = Folder::new("statements");
    let left = "CREATE TEMP TABLE x AS SELECT id FROM t WHERE a > 1 AND b < 2; SELECT * FROM x";
    let right = "CREATE TEMP TABLE x AS SELECT id FROM t WHERE b < 2 AND a > 1; SELECT * FROM x";
    let same = prove(&folder, left, right, &["--statements"]);
    assert_eq!(same["status"], "proven", "{same:#}");
    assert_eq!(same["method"], "statement by statement");

    let other = right.replace("a > 1", "a > 3");
    let changed = prove(&folder, left, &other, &["--statements"]);
    assert_eq!(changed["status"], "unknown", "{changed:#}");

    // without the flag the message names it
    let refused = folder.refused(&["prove", left, right]);
    assert!(refused.contains("--statements"), "{refused}");
    let refused = folder.refused(&["prove", left, right, "--statements", "--record", "r.json"]);
    assert!(refused.contains("--record"), "{refused}");
}

#[test]
fn prove_compares_whole_sqlx_files() {
    let folder = Folder::new("statements-sqlx");
    let file = |filter: &str, cleaned: &str| {
        format!(
            "config {{ type: \"table\" }}\nSELECT id FROM ${{ref(\"a\")}} WHERE {filter}\n\
             pre_operations {{ DELETE FROM {cleaned} WHERE TRUE }}\n"
        )
    };
    let left = file("x > 1 AND y > 2", "z");
    let same = prove(
        &folder,
        &left,
        &file("y > 2 AND x > 1", "z"),
        &["--statements"],
    );
    assert_eq!(same["status"], "proven", "{same:#}");
    let listed = same["assumptions"].to_string();
    assert!(!listed.contains("query bodies"), "{listed}");
    let moved = prove(
        &folder,
        &left,
        &file("y > 2 AND x > 1", "q"),
        &["--statements"],
    );
    assert_eq!(moved["status"], "unknown", "{moved:#}");
}

#[test]
fn prove_uses_declared_facts() {
    let folder = Folder::new("facts");
    let (left, right) = ("SELECT DISTINCT id FROM t", "SELECT id FROM t");
    assert_eq!(prove(&folder, left, right, &[])["status"], "not_equivalent");
    folder.write("facts.json", r#"{"t": {"unique_keys": [["id"]]}}"#);
    let keyed = prove(&folder, left, right, &["--facts", "facts.json"]);
    assert_eq!(keyed["status"], "proven", "{keyed:#}");
    assert_eq!(keyed["admission"]["permitted"], false);
    let admitted = ["--facts", "facts.json", "--admit", "data,universal"];
    let admitted = prove(&folder, left, right, &admitted);
    assert_eq!(admitted["admission"]["permitted"], true, "{admitted:#}");

    // the condition that a FLOAT64 comparison asks for can be declared
    let (left, right) = (
        "SELECT x FROM t WHERE NOT (x < 0)",
        "SELECT x FROM t WHERE x >= 0",
    );
    let open = prove(&folder, left, right, &[]);
    assert_eq!(open["conditions"][0]["kind"], "not_nan", "{open:#}");
    let facts = ["--facts-json", r#"{"t": {"not_nan": ["x"]}}"#];
    let closed = prove(&folder, left, right, &facts);
    assert_eq!(closed["status"], "proven", "{closed:#}");
    assert_eq!(closed["assumption_details"][0]["code"], "not_nan");
}

fn contracts(folder: &Folder) {
    let document = json!({"schema": "kumosql/contracts/v1", "contracts": [
        {"id": "customers_key",
         "fact": {"kind": "unique", "relation": "shop.customers", "columns": ["id"]},
         "observations": [{"result": "passed", "observed_at": 1_700_000_000,
            "snapshot": "2023-11-14", "population": "non_empty", "checked": KEY}]},
        {"id": "orders_key", "origin": "warehouse", "enforcement": "enforced",
         "fact": {"kind": "unique", "relation": "shop.orders", "columns": ["id"]}},
    ]});
    folder.write("contracts.json", &document.to_string());
}

/// The labels and the support of the contracts that a proof may use.
fn admitted(folder: &Folder, more: &[&str]) -> Vec<(String, String)> {
    let report = folder.report(Command::ContractsAdmit, &["contracts.json"], more);
    let rows = report["converted"].as_array().unwrap().iter();
    let mut rows: Vec<_> = rows
        .map(|c| {
            let text = |v: &Value| v.as_str().unwrap().to_string();
            (text(&c["labels"][0]), text(&c["support"]))
        })
        .collect();
    rows.sort();
    rows
}

#[test]
fn a_contract_counts_as_checked_only_when_the_caller_trusts_the_check() {
    let folder = Folder::new("trust");
    contracts(&folder);
    let checked = [("customers_key".to_string(), "verified".to_string())];
    let enforced = [("orders_key".to_string(), "enforced".to_string())];
    let strict = ["--policy", "strict"];
    assert_eq!(admitted(&folder, &strict), []);
    let more = ["--trust-enforcement", "orders_key"];
    assert_eq!(admitted(&folder, &[strict, more].concat()), enforced);
    // by label, by fact id and for the whole file
    let now = ["--now", "1700000100"];
    for name in ["customers_key", KEY] {
        let more = [&strict[..], &now, &["--trust-checks", name]].concat();
        assert_eq!(admitted(&folder, &more), checked, "{name}");
    }
    // a check dated after --now is not trusted
    let early = ["--now", "1600000000", "--trust-checks", "all"];
    assert_eq!(admitted(&folder, &[&strict[..], &early].concat()), []);

    let snapshot = |id: &str| {
        let more = [
            "--policy",
            "snapshot",
            "--trust-checks",
            "all",
            "--snapshot",
            id,
        ];
        admitted(&folder, &[&more[..], &now].concat())
    };
    assert_eq!(snapshot("2023-11-14"), checked);
    assert_eq!(snapshot("2023-11-15"), []);

    let refused =
        |more: &[&str]| folder.refused(&[&["contracts-admit", "contracts.json"], more].concat());
    assert!(refused(&["--policy", "snapshot"]).contains("--snapshot"));
    let message = refused(&["--trust-enforcement", "secret_name"]);
    assert!(message.contains("--trust-enforcement"), "{message}");
    assert!(!message.contains("secret_name"), "{message}");
}

#[test]
fn other_contract_commands_take_the_same_trust() {
    let folder = Folder::new("trust-elsewhere");
    contracts(&folder);
    let trust = [
        "--policy",
        "strict",
        "--trust-checks",
        "all",
        "--now",
        "1700000100",
    ];
    let pair = [
        "--contract",
        "customers_key",
        "--left",
        "SELECT DISTINCT id FROM shop.customers",
        "--right",
        "SELECT id FROM shop.customers",
    ];
    let withdraw = |more: &[&str]| {
        let args = [&["contracts.json"], &pair[..]].concat();
        let mut report = folder.report(Command::ContractsWithdraw, &args, more);
        let row = report["withdrawn"][0].take();
        (
            row["pairs"][0]["effect"].clone(),
            row["trusted_claims"].clone(),
        )
    };
    assert_eq!(withdraw(&trust), (json!("changed"), json!(["relied"])));
    let (effect, claims) = withdraw(&trust[..2]);
    assert_ne!(effect, "changed");
    assert_eq!(claims, json!([]));

    let assumed = |more: &[&str]| {
        let args = [".", "--contracts", "contracts.json"];
        let report = folder.report(Command::FactsPropagate, &args, more);
        report["assumed_facts"].as_array().unwrap().len()
    };
    assert_eq!((assumed(&trust[..2]), assumed(&trust)), (0, 1));
}

#[test]
fn an_expiring_contract_needs_a_moment() {
    let folder = Folder::new("expiry");
    let document = json!({"schema": "kumosql/contracts/v1", "contracts": [
        {"id": "customers_key", "expires_at": 1_700_000_000,
         "fact": {"kind": "unique", "relation": "shop.customers", "columns": ["id"]}}]});
    folder.write("contracts.json", &document.to_string());
    let status = |more: &[&str]| {
        let more = [&["--contracts", "contracts.json"], more].concat();
        let (left, right) = (
            "SELECT DISTINCT id FROM shop.customers",
            "SELECT id FROM shop.customers",
        );
        prove(&folder, left, right, &more)["status"].clone()
    };
    assert_eq!(status(&[]), "not_equivalent");
    assert_eq!(status(&["--now", "1600000000"]), "proven");
    assert_eq!(status(&["--now", "1700000100"]), "not_equivalent");
}

/// The commands whose report had no word about a contract that they left out.
#[test]
fn every_command_says_which_contract_it_did_not_use() {
    let folder = Folder::new("unused-contracts");
    let document = json!({"schema": "kumosql/contracts/v1", "contracts": [
        {"id": "customers_key", "expires_at": 1_700_000_000,
         "fact": {"kind": "unique", "relation": "shop.customers", "columns": ["id"]}},
        {"id": "west", "expires_at": 5, "fact": {"kind": "row_predicate",
            "relation": "shop.customers", "predicate": {"op": "compare", "cmp": "eq",
                "left": {"term": "column", "name": "area"},
                "right": {"term": "value", "value": {"type": "str", "value": "SECRET"}}}}},
        {"id": "off", "disabled": true,
         "fact": {"kind": "not_null", "relation": "shop.customers", "column": "id"}}]});
    folder.write("contracts.json", &document.to_string());
    folder.write("schema.sql", "CREATE TABLE shop.customers (id INT64);");
    let (left, right) = (
        "SELECT DISTINCT id FROM shop.customers",
        "SELECT id FROM shop.customers",
    );
    let given = ["--contracts", "contracts.json"];
    for (command, args) in [
        (Command::ProveBackend, &[left, right][..]),
        (Command::QueryContainment, &[right, left]),
        (Command::Difference, &[left, right]),
        (
            Command::SampleCheck,
            &[left, right, "--schema", "schema.sql"],
        ),
        (Command::Optimize, &[left]),
        (Command::Rewrite, &[left]),
        (Command::Canonicalize, &[left]),
        (Command::SampleData, &["--schema", "schema.sql"]),
    ] {
        let report = folder.report(command, args, &given);
        let unused = &report["unused_contracts"];
        assert_eq!(unused.as_array().map(Vec::len), Some(2), "{report:#}");
        let key = unused.as_array().unwrap().iter();
        let key = key
            .clone()
            .find(|c| c["labels"][0] == "customers_key")
            .unwrap();
        assert_eq!(key["contract"], "unique shop.customers (id)");
        assert!(key["reasons"][0].as_str().unwrap().contains("--now"));
        assert!(!report.to_string().contains("SECRET"), "{report:#}");
        let now = [&given[..], &["--now", "1600000000"]].concat();
        let report = folder.report(command, args, &now);
        assert_eq!(report["unused_contracts"].as_array().unwrap().len(), 1);
    }
    let verdict = |more: &[&str]| {
        let more = [&given[..], more].concat();
        folder.report(Command::ProveBackend, &[left, right], &more)["status"].take()
    };
    assert_eq!(verdict(&[]), "not_equivalent");
    assert_eq!(verdict(&["--now", "1600000000"]), "proven");
    folder.refused(&["optimize", left, "--now", "1600000000"]);

    // a proof recorded at a moment is replayed at it
    let more = [
        &given[..],
        &["--now", "1600000000", "--record", "record.json"],
    ]
    .concat();
    prove(&folder, left, right, &more);
    let replay = |more: &[&str]| folder.report(Command::Replay, &["record.json"], more);
    assert_eq!(replay(&["--now", "1600000000"])["verdict"], "still_holds");
    let without = replay(&[]);
    assert_eq!(without["verdict"], "invalidated", "{without:#}");
    let labels = &without["unused_contracts"];
    assert!(labels.to_string().contains("customers_key"), "{without:#}");
}

#[test]
fn a_contract_report_names_what_each_contract_states() {
    let folder = Folder::new("contract-names");
    let fact = json!({"kind": "unique", "relation": "acme.raw.orders", "columns": ["id"]});
    let document = json!({"schema": "kumosql/contracts/v1", "contracts": [
        {"id": "orders_key", "fact": fact}]});
    folder.write("contracts.json", &document.to_string());
    let report = folder.report(Command::ContractsAdmit, &["contracts.json"], &[]);
    let excluded = &report["excluded"][0];
    assert_eq!(excluded["contract"], "unique acme.raw.orders (id)");
    assert_eq!(excluded["labels"], json!(["orders_key"]));
    let why = excluded["reasons"][0].as_str().unwrap();
    assert!(why.starts_with("not_verified: "), "{why}");

    folder.write(
        "definitions/kept.sqlx",
        "config { type: \"table\" }\nselect id, amount from ${ref(\"raw\", \"orders\")}\n",
    );
    let args = ["--contracts", "contracts.json"];
    let report = folder.report(Command::FactsPropagate, &["."], &args);
    let facts = report["facts"].as_object().unwrap();
    let states = |text: &str| facts.values().any(|fact| fact == text);
    assert!(states("unique acme.raw.orders (id)"), "{report:#}");
    assert!(states("unique acme.shop.kept (id)"), "{report:#}");
    assert_eq!(report.get("lost"), None);
    let args = [&args[..], &["--without", "orders_key"]].concat();
    let report = folder.report(Command::FactsPropagate, &["."], &args);
    let lost = report["lost"].as_array().unwrap();
    let kept = |id: &Value| facts[id.as_str().unwrap()] == "unique acme.shop.kept (id)";
    assert!(lost.iter().any(kept), "{report:#}");
    let args = [&args[..3], &["no_such_contract"]].concat();
    folder.refused(&[&["facts-propagate", "."], &args[..]].concat());

    // a mistake in the file is placed
    let typo = json!({"schema": "kumosql/contracts/v1", "contracts": [
        {"id": "a", "fact": {"kind": "unique", "relatio": "SECRET", "columns": ["id"]}}]});
    folder.write("typo.json", &typo.to_string());
    let message = folder.refused(&["contracts-admit", "typo.json"]);
    assert!(message.contains("contracts[0].fact.relatio"), "{message}");
    assert!(!message.contains("SECRET"), "{message}");
}

#[test]
fn a_proof_says_why_it_kept_a_join() {
    let folder = Folder::new("skipped-join");
    let agreement = json!({"kind": "column_agreement",
        "source": {"relation": "orders", "keys": ["customer_id"], "columns": ["region"]},
        "reference": {"relation": "customers", "keys": ["id"], "columns": ["area"]}});
    let key = json!({"kind": "unique", "relation": "customers", "columns": ["id"]});
    let found = json!({"kind": "inclusion",
        "child": {"relation": "orders", "columns": ["customer_id"]},
        "parent": {"relation": "customers", "columns": ["id"]}});
    let filled = json!({"kind": "not_null", "relation": "orders", "column": "customer_id"});
    let status = |facts: &[&Value]| {
        let contracts: Vec<Value> = facts.iter().map(|fact| json!({"fact": fact})).collect();
        let document = json!({"schema": "kumosql/contracts/v1", "contracts": contracts});
        folder.write("contracts.json", &document.to_string());
        let left =
            "SELECT o.id, c.area FROM orders o LEFT JOIN customers c ON o.customer_id = c.id";
        let right = "SELECT o.id, o.region AS area FROM orders o";
        prove(&folder, left, right, &["--contracts", "contracts.json"])
    };
    let kept = status(&[&agreement, &key, &found]);
    let skipped = &kept["skipped_joins"][0];
    assert_eq!(skipped["side"], "left", "{kept:#}");
    assert_eq!(skipped["reference"], "customers");
    let reason = skipped["reason"].as_str().unwrap();
    assert!(reason.contains("customer_id") && reason.contains("NOT NULL"));
    let removed = status(&[&agreement, &key, &found, &filled]);
    assert_eq!(removed["status"], "proven", "{removed:#}");
    assert_eq!(removed.get("skipped_joins"), None);
}

#[test]
fn join_order_collects_statistics_from_data_files() {
    let folder = Folder::new("join-order");
    let mut orders = String::from("id,customer_id\n");
    for id in 0..500 {
        orders += &format!("{id},{}\n", id % 20 + 1);
    }
    folder.write("orders.csv", &orders);
    let customers: Vec<Value> = (1..=20)
        .map(|id| json!({"id": id, "area": if id == 1 { "EU" } else { "US" }}))
        .collect();
    folder.write("customers.json", &json!(customers).to_string());
    let query = "SELECT o.id FROM shop.orders AS o JOIN shop.customers AS c \
                 ON o.customer_id = c.id WHERE c.area = 'EU'";
    let files = [
        "--table",
        "shop.orders=orders.csv",
        "--table",
        "customers=customers.json",
    ];
    let more = [&files[..], &["--save-stats", "stats.gz"]].concat();
    let first = folder.report(Command::JoinOrder, &[query], &more);
    assert_eq!(
        first["collected"],
        json!({"saved": "stats.gz", "tables": [
            {"table": "customers", "rows": 20, "rows_kept": 20},
            {"table": "orders", "rows": 500, "rows_kept": 500}]}),
        "{first:#}"
    );
    assert_eq!(first["estimated_card"], 25.0);
    let again = folder.report(Command::JoinOrder, &[query], &["--stats", "stats.gz"]);
    assert_eq!(again["plan"], first["plan"]);
    assert_eq!(again.get("collected"), None);
    let more = [&files[..], &["--sample-rows", "50"]].concat();
    let sampled = folder.report(Command::JoinOrder, &[query], &more);
    assert_eq!(sampled["collected"]["tables"][1]["rows_kept"], 50);

    let refused = |more: &[&str]| folder.refused(&[&["join-order", query], more].concat());
    assert!(refused(&files[..2]).contains("--table"));
    let over = [&files[..], &["--save-stats", "orders.csv"]].concat();
    assert!(refused(&over).contains("--save-stats"));
}
