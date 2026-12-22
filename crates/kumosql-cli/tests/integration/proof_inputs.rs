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
        let report = folder.report(Command::ContractsWithdraw, &args, more);
        report["withdrawn"][0]["pairs"][0]["effect"].clone()
    };
    assert_eq!(withdraw(&trust), "changed");
    assert_ne!(withdraw(&trust[..2]), "changed");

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
