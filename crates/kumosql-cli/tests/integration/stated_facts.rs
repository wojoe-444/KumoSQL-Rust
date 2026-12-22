//! Facts a project states outside the tables it builds, and facts given in a file, through the
//! binary: standalone assertions of declared sources, `--contracts` of the tie and dependency
//! commands, `minimize --facts`, and what `optimize` says it assumed.

use kumosql_cli::Command;
use serde_json::{json, Value};

use crate::job_procedures::Folder;

const ONCE: &str = "SELECT id FROM acme.raw.customers";
const TWICE: &str = "SELECT DISTINCT id FROM acme.raw.customers";
const SCHEMA: &str = "CREATE TABLE acme.raw.customers (id INT64, name STRING);\n";

/// `unique_id` and `no_null_id` are assertion files about a declared source. `every` and `once`
/// hold the same rows only when they pass.
fn project(name: &str) -> Folder {
    let folder = Folder::new(name);
    for (file, text) in [
        (
            "customers",
            "config { type: \"declaration\", schema: \"raw\", name: \"customers\" }\n",
        ),
        (
            "unique_id",
            "config { type: \"assertion\" }\n\
             select id from ${ref(\"customers\")} group by id having count(*) > 1\n",
        ),
        (
            "no_null_id",
            "config { type: \"assertion\" }\n\
             select * from ${ref(\"customers\")} where id is null\n",
        ),
        (
            "every",
            "config { type: \"view\" }\nselect id, name from ${ref(\"customers\")}\n",
        ),
        (
            "once",
            "config { type: \"view\" }\nselect distinct id, name from ${ref(\"customers\")}\n",
        ),
        (
            "pairs",
            "config { type: \"table\" }\nselect o.id, o.name, e.name as same_name\n\
             from ${ref(\"once\")} o join ${ref(\"every\")} e on o.id = e.id\n",
        ),
    ] {
        folder.write(&format!("definitions/{file}.sqlx"), text);
    }
    folder.write("schema.sql", SCHEMA);
    folder
}

/// Whether the search merged the two tables that hold the same rows only under the key.
fn merged(report: &Value) -> bool {
    let moves = report["moves"].as_array().unwrap();
    moves
        .iter()
        .any(|m| m.as_str().unwrap().starts_with("merge "))
}

#[test]
fn an_assertion_file_about_a_source_is_a_fact_of_the_project() {
    let folder = project("stated-sources");
    let here = ["--project", "."];
    let proof = folder.report(Command::Prove, &[ONCE, TWICE], &here);
    assert_eq!(proof["status"], "proven");
    let assumed = proof["assumptions"].to_string();
    assert!(assumed.contains("acme.raw.customers"), "{assumed}");

    let tied = "SELECT id, name FROM acme.raw.customers ORDER BY id LIMIT 3";
    let fixed =
        |more: &[&str]| folder.report(Command::Ties, &[tied], more)["deterministic"].clone();
    assert_eq!((fixed(&[]), fixed(&here)), (json!(false), json!(true)));

    let pair = ["every", "once"];
    let models = |more: &[&str]| {
        folder.report(
            Command::ProveModels,
            &[&[".", "--schema", "schema.sql"], &pair[..]].concat(),
            more,
        )
    };
    let assumed = models(&[]);
    assert_eq!(assumed["status"], "equivalent", "{assumed:#}");
    assert_eq!(assumed["proof_outcome"], "conditional", "{assumed:#}");
    let strict = models(&["--strict-admission"]);
    assert_ne!(strict["status"], "equivalent", "{strict:#}");
}

#[test]
fn a_reduction_may_rest_on_an_assertion_file_about_a_source() {
    let folder = project("stated-reduce");
    let reduce = |more: &[&str]| {
        let base = [".", "--keep", "pairs", "--schema", "schema.sql"];
        folder.report(Command::Reduce, &base, more)
    };
    let assumed = reduce(&[]);
    assert!(merged(&assumed), "{assumed:#}");
    assert_eq!(assumed["proof_outcome"], "conditional", "{assumed:#}");
    let facts = assumed["fact_dependencies"].to_string();
    assert!(facts.contains("assumed_passing_assertion"), "{facts}");

    let strict = reduce(&["--strict-admission"]);
    assert_eq!(strict["proof_outcome"], "unconditional", "{strict:#}");
    assert!(!merged(&strict), "{strict:#}");

    let checks = reduce(&["--data", "require_check_sql"]);
    assert!(!merged(&checks), "{checks:#}");
    for fact in checks["fact_dependencies"].as_array().unwrap() {
        assert_eq!(fact["check_sql"]["expect"], "zero_violations", "{fact}");
    }

    let authorized = reduce(&["--admit", "data"]);
    assert!(merged(&authorized), "{authorized:#}");
    let facts = authorized["fact_dependencies"].to_string();
    assert!(facts.contains("authorized_declaration"), "{facts}");

    let both = ["reduce", ".", "--keep", "pairs", "--admit", "data"];
    for rule in ["refuse", "require_check_sql"] {
        let refused = folder.refused(&[&both[..], &["--data", rule]].concat());
        assert!(refused.contains("--admit data authorizes"), "{refused}");
    }
}

#[test]
fn a_reduction_that_needs_no_fact_stays_unconditional() {
    let folder = project("stated-unneeded");
    folder.write(
        "definitions/once.sqlx",
        "config { type: \"view\" }\nselect id, name from ${ref(\"customers\")}\n",
    );
    let base = [".", "--keep", "pairs", "--schema", "schema.sql"];
    let report = folder.report(Command::Reduce, &base, &[]);
    assert!(!report["moves"].as_array().unwrap().is_empty());
    assert_eq!(report["proof_outcome"], "unconditional", "{report:#}");
}

#[test]
fn minimize_takes_facts_about_the_tables_it_reads() {
    let folder = Folder::new("stated-minimize");
    let tables = json!({
        "once": "SELECT DISTINCT id, name FROM acme.raw.customers",
        "every": "SELECT id, name FROM acme.raw.customers",
        "out": "SELECT o.id, o.name, e.name AS same_name FROM once o JOIN every e ON o.id = e.id",
    });
    folder.write("tables.json", &tables.to_string());
    folder.write("schema.sql", SCHEMA);
    let facts = r#"{"acme.raw.customers": {"unique_keys": [["id"]], "not_null": ["id"]}}"#;
    let base = ["tables.json", "--protect", "out", "--schema", "schema.sql"];
    let run = |more: &[&str]| folder.report(Command::Minimize, &base, more);
    assert!(!merged(&run(&["--admit", "data"])));
    assert!(!merged(&run(&["--facts-json", facts])));
    let admitted = run(&["--facts-json", facts, "--admit", "data"]);
    assert!(merged(&admitted), "{admitted:#}");
    let assumed = admitted["proofs"]["out"]["assumptions"].to_string();
    assert!(assumed.contains("(id) is unique in"), "{assumed}");

    let about_a_given_table = r#"{"out": {"unique_keys": [["id"]]}}"#;
    let base = ["minimize", "tables.json", "--protect", "out"];
    let refused = folder.refused(&[&base[..], &["--facts-json", about_a_given_table]].concat());
    assert!(refused.contains("--facts"), "{refused}");
    assert!(!refused.contains("same_name"), "{refused}");
}

/// A manifest that says `id` is a key of `acme.raw.customers`, optionally until a moment.
fn manifest(expires_at: Option<i64>) -> String {
    let contract = |id: &str, fact: Value| {
        let mut contract = json!({
            "id": id, "origin": "asserted", "enforcement": "detective", "fact": fact,
        });
        if let Some(at) = expires_at {
            contract["expires_at"] = json!(at);
        }
        contract
    };
    json!({
        "schema": "kumosql/contracts/v1",
        "contracts": [
            contract("key", json!({
                "kind": "unique", "relation": "acme.raw.customers", "columns": ["id"],
            })),
            contract("filled", json!({
                "kind": "not_null", "relation": "acme.raw.customers", "column": "id",
            })),
        ],
    })
    .to_string()
}

#[test]
fn ties_check_and_simplify_fd_take_contracts() {
    let folder = Folder::new("stated-contracts");
    folder.write("facts.json", &manifest(None));
    folder.write("expired.json", &manifest(Some(1_000)));
    let given = ["--contracts", "facts.json"];
    let expired = ["--contracts", "expired.json", "--now", "2000"];
    let tied = "SELECT id, name FROM acme.raw.customers ORDER BY id LIMIT 3";

    let run = |command: Command, sql: &str, more: &[&str]| folder.report(command, &[sql], more);
    let fixed = |more: &[&str]| run(Command::Ties, tied, more)["deterministic"] == json!(true);
    assert_eq!(
        (fixed(&[]), fixed(&given), fixed(&expired)),
        (false, true, false)
    );

    let open = |more: &[&str]| {
        let report = run(Command::Check, tied, more);
        report["ties"]["findings"].as_array().unwrap().len()
    };
    assert_eq!((open(&[]), open(&given), open(&expired)), (1, 0, 1));

    let simpler = |more: &[&str]| run(Command::SimplifyFd, TWICE, more)["sql"].clone();
    assert_ne!(simpler(&given), simpler(&[]));
    assert_eq!(simpler(&expired), simpler(&[]));

    for (command, sql) in [
        (Command::Ties, tied),
        (Command::Check, tied),
        (Command::SimplifyFd, TWICE),
    ] {
        let report = run(command, sql, &expired);
        let unused = report["unused_contracts"].as_array().unwrap().len();
        assert_eq!(unused, 2, "{command:?}: {report:#}");
        assert!(run(command, sql, &given).get("unused_contracts").is_none());
    }
}

#[test]
fn optimize_says_what_its_proof_assumes() {
    let folder = Folder::new("stated-optimize");
    folder.write("facts.json", &manifest(None));
    folder.write("schema.sql", SCHEMA);
    let base = [TWICE, "--schema", "schema.sql"];
    let run = |more: &[&str]| folder.report(Command::Optimize, &base, more);
    let plain = run(&["--candidates"]);
    assert_eq!(plain["assumptions"], json!([]));
    let deletion = plain["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["source"] == "deletions")
        .unwrap_or_else(|| panic!("{plain:#}"));
    assert_eq!(deletion["proven"], false, "{deletion}");

    let given = run(&["--contracts", "facts.json"]);
    assert_eq!(given["changed"], true);
    let assumed = given["assumptions"].to_string();
    assert!(assumed.contains("acme.raw.customers"), "{assumed}");
}

#[test]
fn a_saved_fd_contracts_report_is_a_facts_file() {
    let folder = Folder::new("stated-dependencies");
    folder.write(
        "definitions/customers.sqlx",
        "config { type: \"declaration\", schema: \"raw\", name: \"customers\" }\n",
    );
    folder.write(
        "contracts/region.yaml",
        "schema: kumosql/fd-contract/v1\nid: region_name\ntable: raw.customers\nkind: entity\n\
         determinant: [region]\ndependents: [region_name]\n",
    );
    let report = folder.report(
        Command::FdContracts,
        &["."],
        &["--contracts", "contracts/region.yaml"],
    );
    let tables = report["table_facts"].as_object().unwrap();
    assert_eq!(tables.len(), 1, "{report:#}");
    folder.write("report.json", &report.to_string());

    let pair = [
        "SELECT region, region_name FROM acme.raw.customers WHERE region IS NOT NULL \
         GROUP BY region, region_name",
        "SELECT region, MIN(region_name) AS region_name FROM acme.raw.customers \
         WHERE region IS NOT NULL GROUP BY region",
    ];
    let status = |more: &[&str]| folder.report(Command::Prove, &pair, more)["status"].clone();
    assert_ne!(status(&[]), "proven");
    assert_eq!(status(&["--facts", "report.json"]), "proven");
}
