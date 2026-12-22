//! `USING` joins rest on both sides holding one type. Declared equal types discharge that premise,
//! differing ones are never proved, and where a type is not declared the premise names the
//! columns, gives the type check and is admitted only by `--admit data`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const CTES: &str = "WITH o AS (SELECT * FROM `demo.raw.orders`), \
                    s AS (SELECT store_id, store_name FROM `demo.raw.stores`) \
                    SELECT order_id, store_name FROM o JOIN s USING (store_id)";
const USING: &str = "SELECT o.order_id, s.store_name FROM demo.raw.orders AS o \
                     JOIN demo.raw.stores AS s USING (store_id)";
const ON: &str = "SELECT o.order_id, s.store_name FROM demo.raw.orders AS o \
                  JOIN demo.raw.stores AS s ON o.store_id = s.store_id";

const UNIVERSAL: [&str; 2] = ["--admit", "universal"];
const EVERYTHING: [&str; 2] = ["--admit", "universal,execution,data"];

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-using-type-tests")
        .join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A schema file declaring `orders.store_id` and `stores.store_id` of the given types; an empty
/// type leaves the column listed but untyped.
fn schema(name: &str, orders: &str, stores: &str) -> PathBuf {
    let column = |ty: &str| match ty {
        "" => "{}".to_string(),
        ty => format!("\"{ty}\""),
    };
    let text = format!(
        "{{\"demo.raw.orders\": {{\"columns\": {{\"order_id\": \"INT64\", \"store_id\": {}}}}},\n\
          \"demo.raw.stores\": {{\"columns\": {{\"store_id\": {}, \"store_name\": \"STRING\"}}}}}}",
        column(orders),
        column(stores),
    );
    let path = scratch(name).join("schema.json");
    fs::write(&path, text).unwrap();
    path
}

fn run(args: &[&str]) -> Value {
    let out = Command::new(BIN)
        .args(args)
        .env_remove("RUST_BACKTRACE")
        .output()
        .expect("kumosql binary runs");
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("no JSON document: {}", String::from_utf8_lossy(&out.stderr)))
}

fn rewrite(sql: &str, extra: &[&str]) -> Value {
    run(&[&["rewrite", "--no-config", sql], extra].concat())
}

fn inlined(doc: &Value) -> bool {
    doc["applied_rules"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r == "inline_single_use_ctes")
}

fn texts(list: &Value) -> Vec<&str> {
    list.as_array()
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

#[test]
fn equal_declared_types_discharge_the_premise_through_select_star_ctes() {
    let path = schema("equal", "INT64", "INT64");
    let extra = [&["--schema", path.to_str().unwrap()], &UNIVERSAL[..]].concat();
    let doc = rewrite(CTES, &extra);
    assert!(inlined(&doc), "{doc}");
    assert!(doc.get("unadmitted").is_none(), "{doc}");
}

#[test]
fn an_undeclared_type_names_the_columns_and_gives_the_check() {
    let doc = rewrite(CTES, &UNIVERSAL);
    assert!(!inlined(&doc), "{doc}");
    let unadmitted = &doc["unadmitted"];
    assert_eq!(texts(&unadmitted["admit"]), ["data"], "{doc}");
    let missing = &unadmitted["missing_premises"][0];
    assert_eq!(missing["code"], "using_column_types");
    assert_eq!(missing["admit"], "data");
    let premise = missing["premise"].as_str().unwrap();
    assert!(
        premise.ends_with("store_id (demo.raw.orders.store_id, demo.raw.stores.store_id)"),
        "{premise}"
    );
    let check = missing["check_sql"].as_str().expect("type check");
    assert!(
        check.contains("`demo`.`raw`.INFORMATION_SCHEMA.COLUMNS"),
        "{check}"
    );
    assert!(check.contains("types > 1"), "{check}");

    let admitted = rewrite(CTES, &["--admit", "universal,data"]);
    assert!(inlined(&admitted), "{admitted}");
    assert!(
        texts(&admitted["assumptions"]).contains(&premise),
        "{admitted}"
    );
}

#[test]
fn differing_declared_types_are_never_admitted() {
    for (orders, stores) in [("FLOAT64", "INT64"), ("STRING", "INT64")] {
        let path = schema(&format!("differ-{orders}"), orders, stores);
        let extra = [&["--schema", path.to_str().unwrap()], &EVERYTHING[..]].concat();
        let doc = rewrite(CTES, &extra);
        assert!(!inlined(&doc), "{orders}/{stores}: {doc}");
        assert!(texts(&doc["unadmitted"]["admit"]).is_empty(), "{doc}");
        assert!(
            doc["unadmitted"]["reasons"]
                .to_string()
                .contains("joins columns declared"),
            "{doc}"
        );
    }
}

#[test]
fn one_declared_side_and_declared_facts_do_not_grant_the_premise() {
    let path = schema("one-side", "INT64", "");
    let extra = [&["--schema", path.to_str().unwrap()], &UNIVERSAL[..]].concat();
    let doc = rewrite(CTES, &extra);
    assert!(!inlined(&doc), "{doc}");

    let facts = scratch("facts").join("facts.json");
    fs::write(
        &facts,
        r#"{"demo.raw.stores": {"unique_keys": [["store_id"]]}}"#,
    )
    .unwrap();
    let extra = [&["--facts", facts.to_str().unwrap()], &UNIVERSAL[..]].concat();
    let doc = rewrite(CTES, &extra);
    assert!(!inlined(&doc), "{doc}");
    assert_eq!(doc["unadmitted"]["missing_premises"][0]["admit"], "data");
}

fn prove(left: &str, right: &str, extra: &[&str]) -> Value {
    run(&[&["prove", left, right, "--no-config"], extra].concat())
}

#[test]
fn prove_reads_the_premise_from_the_schema() {
    let doc = prove(USING, ON, &[]);
    assert_eq!(doc["proof_outcome"], "conditional", "{doc}");

    let equal = schema("prove-equal", "INT64", "INT64");
    let doc = prove(USING, ON, &["--schema", equal.to_str().unwrap()]);
    assert_eq!(doc["proof_outcome"], "unconditional", "{doc}");

    let differ = schema("prove-differ", "FLOAT64", "INT64");
    let extra = [&["--schema", differ.to_str().unwrap()], &EVERYTHING[..]].concat();
    let doc = prove(USING, ON, &extra);
    assert_eq!(doc["status"], "unknown", "{doc}");
}

const ORDERS: &str =
    "config { type: \"declaration\", database: \"demo\", schema: \"raw\", name: \"orders\" }\n";
const STORES: &str =
    "config { type: \"declaration\", database: \"demo\", schema: \"raw\", name: \"stores\" }\n";

fn report(body: &str) -> String {
    format!("config {{ type: \"table\" }}\n{body}\n")
}

fn project(dir: &Path, report: &str) {
    let definitions = dir.join("definitions");
    fs::create_dir_all(&definitions).unwrap();
    fs::write(
        dir.join("workflow_settings.yaml"),
        "defaultProject: demo\ndefaultDataset: rpt\n",
    )
    .unwrap();
    fs::write(definitions.join("orders.sqlx"), ORDERS).unwrap();
    fs::write(definitions.join("stores.sqlx"), STORES).unwrap();
    fs::write(definitions.join("report.sqlx"), report).unwrap();
}

/// The verdict of the one kept output, comparing `report` bodies.
fn verify(name: &str, base: &str, head: &str, extra: &[&str]) -> Value {
    let dir = scratch(name);
    let (old, new) = (dir.join("base"), dir.join("head"));
    project(&old, &report(base));
    project(&new, &report(head));
    let (old, new) = (old.to_str().unwrap(), new.to_str().unwrap());
    let args = [
        "verify",
        "--no-config",
        "--base",
        old,
        "--head",
        new,
        "--keep",
        "report",
    ];
    let doc = run(&[&args[..], extra].concat());
    doc["outputs"][0].clone()
}

const BASE_REPORT: &str = "WITH o AS (SELECT * FROM ${ref(\"orders\")}), \
    s AS (SELECT store_id, store_name FROM ${ref(\"stores\")})\n\
    SELECT o.order_id, s.store_name FROM o JOIN s USING (store_id)";
const HEAD_REPORT: &str = "WITH o AS (SELECT * FROM ${ref(\"orders\")})\n\
    SELECT o.order_id, s.store_name FROM o JOIN ${ref(\"stores\")} AS s ON o.store_id = s.store_id";

fn proved(output: &Value) -> bool {
    output["label"].as_str().unwrap().starts_with("proven")
}

#[test]
fn verify_proves_using_to_on_with_declared_types() {
    let path = schema("verify-equal", "INT64", "INT64");
    let extra = [&["--schema", path.to_str().unwrap()], &UNIVERSAL[..]].concat();
    let output = verify("verify-equal-project", BASE_REPORT, HEAD_REPORT, &extra);
    assert!(proved(&output), "{output}");

    // the wrong join column is not the same query
    let wrong = HEAD_REPORT.replace("o.store_id = s.store_id", "o.order_id = s.store_id");
    let extra = [&["--schema", path.to_str().unwrap()], &EVERYTHING[..]].concat();
    let output = verify("verify-wrong-column", BASE_REPORT, &wrong, &extra);
    assert!(!proved(&output), "{output}");
}

#[test]
fn verify_admits_an_undeclared_type_only_with_data() {
    let output = verify("verify-bare", BASE_REPORT, HEAD_REPORT, &UNIVERSAL);
    assert!(!proved(&output), "{output}");
    let reason = output["reason"].as_str().unwrap();
    assert!(reason.contains("--admit data"), "{reason}");
    assert!(reason.contains("INFORMATION_SCHEMA.COLUMNS"), "{reason}");

    let extra = ["--admit", "universal,data"];
    let output = verify("verify-bare-data", BASE_REPORT, HEAD_REPORT, &extra);
    assert!(proved(&output), "{output}");
    assert!(
        texts(&output["assumptions"])
            .iter()
            .any(|a| a.starts_with("columns joined with USING have the same type")),
        "{output}"
    );
}

#[test]
fn verify_never_proves_across_differing_types() {
    let path = schema("verify-differ", "FLOAT64", "INT64");
    let extra = [&["--schema", path.to_str().unwrap()], &EVERYTHING[..]].concat();
    let output = verify("verify-differ-project", BASE_REPORT, HEAD_REPORT, &extra);
    assert!(!proved(&output), "{output}");

    // a computed join column: the source column's declared type says nothing about it
    let cast = |report: &str| {
        report.replace(
            "o AS (SELECT * FROM ${ref(\"orders\")})",
            "o AS (SELECT order_id, CAST(store_id AS FLOAT64) AS store_id FROM ${ref(\"orders\")})",
        )
    };
    let path = schema("verify-cast", "INT64", "INT64");
    let extra = [&["--schema", path.to_str().unwrap()], &UNIVERSAL[..]].concat();
    let output = verify(
        "verify-cast-project",
        &cast(BASE_REPORT),
        &cast(HEAD_REPORT),
        &extra,
    );
    assert!(!proved(&output), "{output}");
}
