//! `--project` of the proof commands, and what `check-malloy` reads about the tables of a project,
//! through the binary.

use kumosql_cli::Command;
use serde_json::{json, Value};

use crate::job_procedures::Folder;

const ONCE: &str = "SELECT id FROM acme.shop.clean";
const TWICE: &str = "SELECT DISTINCT id FROM acme.shop.clean";
const STAR: &str = "SELECT * FROM acme.shop.hidden";
const LISTED: &str = "SELECT id, amount FROM acme.shop.hidden";
const PROJECT: [&str; 2] = ["--project", "."];
const TYPED: [&str; 4] = ["--project", ".", "--schema", "schema.sql"];
const COMPILED: [&str; 4] = ["--project", ".", "--compiled", "graph.json"];

/// `clean` asserts its key, and the columns of `hidden` are known from the compiled graph only.
fn project(name: &str) -> Folder {
    let folder = Folder::new(name);
    folder.write(
        "definitions/clean.sqlx",
        "config { type: \"table\", assertions: { uniqueKey: [\"id\"], nonNull: [\"id\"] } }\n\
         select id, amount from ${ref(\"raw\", \"orders\")}\n",
    );
    folder.write(
        "definitions/hidden.sqlx",
        "config { type: \"table\" }\nselect ${cols()} from ${ref(\"raw\", \"orders\")}\n",
    );
    // the schema leaves out the project of the table
    folder.write(
        "schema.sql",
        "CREATE TABLE raw.orders (id INT64, amount INT64);\n",
    );
    let target =
        |schema: &str, name: &str| json!({"database": "acme", "schema": schema, "name": name});
    let graph = json!({
        "tables": [{
            "target": target("shop", "hidden"),
            "type": "table",
            "query": "select id, amount from `acme.raw.orders`",
            "dependencyTargets": [target("raw", "orders")],
            "fileName": "definitions/hidden.sqlx",
        }],
        "declarations": [{
            "target": target("raw", "orders"),
            "fileName": "definitions/orders.sqlx",
        }],
    });
    folder.write("graph.json", &graph.to_string());
    folder
}

fn status(folder: &Folder, command: Command, pair: [&str; 2], more: &[&str]) -> String {
    let document = folder.report(command, &pair, more);
    document["status"].as_str().unwrap().to_string()
}

#[test]
fn a_proof_uses_the_keys_that_the_project_asserts() {
    let folder = project("proof-keys");
    for (command, without, with) in [
        (Command::Prove, "not_equivalent", "proven"),
        (Command::QueryContainment, "not_contained", "contained"),
        (Command::Difference, "not_found", "equivalent"),
        (Command::SampleCheck, "different", "equivalent"),
        (Command::ProveBackend, "not_equivalent", "proven"),
    ] {
        let pair = [ONCE, TWICE];
        assert_eq!(status(&folder, command, pair, &[]), without, "{command:?}");
        assert_eq!(
            status(&folder, command, pair, &PROJECT),
            with,
            "{command:?}"
        );
    }

    // the proof says that it rests on the assertion, and is not admitted on its own
    let proof = folder.report(Command::Prove, &[ONCE, TWICE], &PROJECT);
    assert_eq!(proof["project"]["folder"], ".");
    let assumed = proof["assumptions"].to_string();
    assert!(
        assumed.contains("(id) is unique in acme.shop.clean"),
        "{assumed}"
    );
    assert_eq!(proof["admission"]["permitted"], false);

    // a table named by ref() is the project's too
    let refs = [
        "SELECT id FROM ${ref(\"clean\")}",
        "SELECT DISTINCT id FROM ${ref(\"clean\")}",
    ];
    assert_eq!(status(&folder, Command::Prove, refs, &PROJECT), "proven");

    // facts and project meet under the name that the project gives the table
    let facts = ["--facts-json", "{\"rpt\": {\"unique_keys\": [[\"id\"]]}}"];
    let rpt = [
        "SELECT id FROM acme.shop.rpt",
        "SELECT DISTINCT id FROM acme.shop.rpt",
    ];
    assert_ne!(status(&folder, Command::Prove, rpt, &facts), "proven");
    let both = [&facts[..], &PROJECT].concat();
    assert_eq!(status(&folder, Command::Prove, rpt, &both), "proven");
}

#[test]
fn a_query_is_simplified_with_what_the_project_declares() {
    let folder = project("proof-simpler");
    let optimized =
        |more: &[&str]| folder.report(Command::Optimize, &[TWICE], more)["changed"].clone();
    assert_eq!(optimized(&[]), false);
    // the type of the key comes from the source, through the model
    assert_eq!(optimized(&TYPED), true);

    let simplified =
        |more: &[&str]| folder.report(Command::SimplifyFd, &[TWICE], more)["changed"].clone();
    assert_eq!(simplified(&[]), false);
    assert_eq!(simplified(&PROJECT), true);

    let sampled = folder.report(Command::SampleData, &[], &TYPED);
    let tables = sampled["data"]["tables"].as_object().unwrap();
    assert!(tables.contains_key("acme.shop.clean"), "{sampled:#}");
    assert!(tables.contains_key("acme.raw.orders"), "{sampled:#}");
    let refused = folder.refused(&["sample-data", "--project", "."]);
    assert!(
        refused.contains("give the types of its sources"),
        "{refused}"
    );
}

/// Shown for the `--compiled` cells of `wiring_parity`: the graph states the columns of a model
/// whose SQL calls a helper. Without it they are not known, so nothing is said about `*`.
pub fn a_compiled_graph_states_the_columns_of_a_star() {
    let folder = project("proof-columns");
    for (command, without, with) in [
        (Command::Prove, "unknown", "proven"),
        (Command::QueryContainment, "unknown", "contained"),
        (Command::Difference, "not_found", "equivalent"),
        (Command::SampleCheck, "inconclusive", "equivalent"),
        (Command::ProveBackend, "unknown", "proven"),
    ] {
        let pair = [STAR, LISTED];
        assert_eq!(
            status(&folder, command, pair, &PROJECT),
            without,
            "{command:?}"
        );
        assert_eq!(
            status(&folder, command, pair, &COMPILED),
            with,
            "{command:?}"
        );
    }
    let canonical =
        |more: &[&str]| folder.report(Command::Canonicalize, &[STAR], more)["sql"].to_string();
    assert!(!canonical(&PROJECT).contains("amount"));
    assert!(canonical(&COMPILED).contains("amount"));
    // the others load the graph too
    for command in ["optimize", "rewrite", "simplify-fd", "sample-data"] {
        let args = [command, STAR, "--project", ".", "--compiled", "schema.sql"];
        let refused = folder.refused(&args);
        assert!(refused.contains("--compiled"), "{command}: {refused}");
    }
}

#[test]
fn a_model_with_columns_that_are_not_known_is_no_counterexample() {
    a_compiled_graph_states_the_columns_of_a_star();
    let folder = project("proof-unknown");
    folder.write(
        "definitions/star.sqlx",
        "config { type: \"table\" }\nselect *, 1 as one from ${ref(\"raw\", \"orders\")}\n",
    );
    let pair = [
        "SELECT * FROM acme.shop.star",
        "SELECT id, amount, one FROM acme.shop.star",
    ];
    assert_eq!(status(&folder, Command::Prove, pair, &PROJECT), "unknown");
    assert_eq!(status(&folder, Command::Prove, pair, &TYPED), "proven");
}

#[test]
fn a_wrong_project_or_a_record_of_one_is_refused() {
    let folder = project("proof-refused");
    let missing = folder.refused(&["prove", ONCE, TWICE, "--project", "nowhere"]);
    assert!(missing.contains("does not exist"), "{missing}");
    let record = folder.refused(&["prove", ONCE, TWICE, "--project", ".", "--record", "r.json"]);
    assert!(record.contains("--record or --project"), "{record}");
    assert!(!folder.0.join("r.json").exists());
    let alone = folder.refused(&["prove", ONCE, TWICE, "--compiled", "graph.json"]);
    assert!(
        alone.contains("--project") || alone.contains("argument"),
        "{alone}"
    );

    // the project folder and graph of kumosql.yaml are not taken by themselves
    folder.write("kumosql.yaml", "project_dir: .\ncompiled: graph.json\n");
    let config = ["--config", "kumosql.yaml"];
    let plain = folder.report(Command::Prove, &[STAR, LISTED], &config);
    assert_eq!(plain["status"], "unknown");
    assert!(plain.get("project").is_none());
    let with = [&config[..], &PROJECT].concat();
    let given = folder.report(Command::Prove, &[STAR, LISTED], &with);
    assert_eq!(given["status"], "proven");
}

#[test]
fn a_withdrawn_contract_is_judged_beside_the_project() {
    let folder = project("proof-withdraw");
    let mined = folder.report(
        Command::MineFacts,
        &["select id, count(*) as n from acme.shop.rpt group by id having count(*) > 1"],
        &[],
    );
    folder.write("facts.json", &mined.to_string());
    let args = [
        "facts.json",
        "--contract",
        "check#0",
        "--left",
        ONCE,
        "--right",
        TWICE,
    ];
    let verdict = |more: &[&str]| {
        let document = folder.report(Command::ContractsWithdraw, &args, more);
        document["withdrawn"][0]["pairs"][0]["without"]["status"].clone()
    };
    assert_eq!(verdict(&[]), "not_equivalent");
    assert_eq!(verdict(&PROJECT), "proven");
}

fn finding<'a>(document: &'a Value, check: &str, source: &str) -> &'a Value {
    let findings = document["findings"].as_array().unwrap();
    findings
        .iter()
        .find(|f| f["check"] == check && f["source"] == source)
        .unwrap_or_else(|| panic!("{check} {source}: {document:#}"))
}

#[test]
fn check_malloy_reads_the_grain_of_models_and_saved_profiles() {
    let folder = project("malloy-evidence");
    folder.write(
        "definitions/per_day.sqlx",
        "config { type: \"table\" }\nselect day, count(*) as n from ${ref(\"raw\", \"orders\")} group by day\n",
    );
    folder.write(
        "models/shop.malloy",
        "source: days is conn.table('acme.shop.per_day') extend {\n  primary_key: day\n}\n\
         source: orders is conn.table('acme.raw.orders') extend {\n  primary_key: id\n}\n",
    );
    let check = |more: &[&str]| folder.report(Command::CheckMalloy, &["models"], more);
    let key = |document: &Value, source: &str| {
        finding(document, "primary_key", source)["status"]
            .as_str()
            .unwrap()
            .to_string()
    };

    // no evidence: the finding names commands that this program has
    let plain = check(&[]);
    assert_eq!(key(&plain, "days"), "unconfirmed");
    let next = finding(&plain, "primary_key", "orders")["next"].to_string();
    assert!(
        next.contains("kumosql key-check-sql acme.raw.orders --key id"),
        "{next}"
    );
    assert_eq!(plain["evidence"]["project"], Value::Null);

    // the GROUP BY of the model states its key
    let project = check(&PROJECT);
    assert_eq!(key(&project, "days"), "confirmed");
    assert_eq!(key(&project, "orders"), "unconfirmed");
    let stated = check(&["--project", ".", "--assume-grain", "raw.orders=id"]);
    assert_eq!(key(&stated, "orders"), "confirmed");
    folder.refused(&["check-malloy", "models", "--assume-grain", "raw.orders=id"]);

    // a saved profile says that the key repeats, with and without a project
    folder.write("orders.csv", "id,amount\n1,5\n1,7\n");
    folder.report(
        Command::DataProfile,
        &["acme.raw.orders=orders.csv"],
        &["--save", "--profiles", "profiles"],
    );
    for more in [
        &["--profiles", "profiles"][..],
        &["--profiles", "profiles", "--project", "."],
    ] {
        let measured = check(more);
        assert_eq!(key(&measured, "orders"), "contradicted", "{measured:#}");
        assert_ne!(measured["evidence"]["saved_measurements"], 0);
    }
}

#[test]
fn a_short_schema_name_types_the_tables_of_a_project() {
    let folder = project("short-names");
    let typed = |sql: &str| {
        let document = folder.report(Command::Types, &[sql], &TYPED);
        document["columns"][0]["type"].clone()
    };
    assert_eq!(typed("select id from acme.raw.orders"), "INT64");
    assert_eq!(typed("select amount from acme.shop.clean"), "INT64");
}

#[test]
fn warehouse_lineage_also_writes_its_rows_to_files() {
    let folder = Folder::new("lineage-files");
    let args = ["--project", ".", "--jobs", "jobs.json"];
    let files = [
        "--columns-out",
        "columns.csv",
        "--tables-out",
        "tables.jsonl",
    ];
    let plain = folder.report(Command::WarehouseLineage, &args, &[]);
    assert!(plain.get("written").is_none());
    let document = folder.report(Command::WarehouseLineage, &args, &files);
    let written = document["written"].as_array().unwrap();
    assert_eq!(written[0]["file"], "columns.csv");
    assert_eq!(written[1]["file"], "tables.jsonl");
    let read = |name: &str| std::fs::read_to_string(folder.0.join(name)).unwrap();
    let columns = read("columns.csv");
    assert!(columns.starts_with("table,column,"), "{columns}");
    assert_eq!(
        columns.lines().count(),
        1 + document["columns"].as_array().unwrap().len()
    );
    let tables = read("tables.jsonl");
    assert_eq!(tables.lines().count() as u64, written[1]["count"]);
    let first: Value = serde_json::from_str(tables.lines().next().unwrap()).unwrap();
    assert_eq!(first, document["tables"][0]);

    let jobs = read("jobs.json");
    for (target, why) in [
        ("jobs.json", "one of the inputs"),
        ("nowhere/columns.csv", "does not exist"),
        ("definitions", "not a regular file"),
    ] {
        let refused = folder.refused(
            &[
                &["warehouse-lineage"],
                &args[..],
                &["--columns-out", target],
            ]
            .concat(),
        );
        assert!(refused.contains(why), "{target}: {refused}");
    }
    assert_eq!(read("jobs.json"), jobs);
    let same = ["--columns-out", "one.json", "--tables-out", "one.json"];
    let refused = folder.refused(&[&["warehouse-lineage"], &args[..], &same].concat());
    assert!(refused.contains("the same file"), "{refused}");
    assert!(!folder.0.join("one.json").exists());
}
