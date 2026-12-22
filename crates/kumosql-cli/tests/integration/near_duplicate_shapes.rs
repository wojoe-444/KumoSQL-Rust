//! `shared-models --near-duplicates` and `duplicates` on near duplicates whose difference is not
//! just extra columns, filters or constants: the kind and reason name what differs, and what can
//! be shared is, with a proof or a candidate and a check query. Names are invented.

use std::path::{Path, PathBuf};
use std::process::Command as Process;

use kumosql_cli::Command;
use kumosql_eval::{
    evaluate, results_bag_equal, Database, EvalOptions, EvalResult, EvalType, Table, Value as Cell,
};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const ORDERS: &str = "FROM ${ref(\"shop\", \"orders\")} AS o";

fn write(root: &Path, path: &str, text: &str) {
    let full = root.join(path);
    std::fs::create_dir_all(full.parent().unwrap()).unwrap();
    std::fs::write(full, text).unwrap();
}

/// A project over `shop.orders` with one table per `(name, sql)`.
fn project(name: &str, models: &[(&str, String)]) -> PathBuf {
    let root = std::env::temp_dir().join(format!("kumosql-shapes-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    write(
        &root,
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: d\n",
    );
    write(
        &root,
        "definitions/orders.sqlx",
        "config { type: \"declaration\", database: \"p\", schema: \"shop\", name: \"orders\" }\n",
    );
    for (model, sql) in models {
        write(
            &root,
            &format!("definitions/{model}.sqlx"),
            &format!("config {{ type: \"table\" }}\n{sql}\n"),
        );
    }
    root
}

fn run(dir: &Path, command: Command, args: &[&str]) -> Value {
    let name = match command {
        Command::SharedModels => "shared-models",
        _ => "duplicates",
    };
    let out = Process::new(BIN)
        .current_dir(dir)
        .arg(name)
        .args(args)
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(0), "{stderr}\n{stdout}");
    let doc: Value = serde_json::from_str(&stdout).unwrap();
    let schema: Value = serde_json::from_str(command.json_schema()).unwrap();
    if let Err(err) = jsonschema::validator_for(&schema).unwrap().validate(&doc) {
        panic!("{name} output failed validation: {err}\n{doc:#}");
    }
    doc
}

/// The only near-duplicate group of the project.
fn group(name: &str, models: &[(&str, String)]) -> Value {
    let root = project(name, models);
    let doc = run(
        &root,
        Command::SharedModels,
        &[".", "--near-duplicates", "--min-nodes", "6"],
    );
    let groups = doc["near_duplicate_groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1, "{doc:#}");
    let _ = std::fs::remove_dir_all(&root);
    groups[0].clone()
}

fn strings(v: &Value) -> Vec<&str> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap())
        .collect()
}

/// A few orders, NULLs and repeated rows included.
fn orders() -> Database {
    let columns = [
        ("id", EvalType::Int64),
        ("customer_id", EvalType::Int64),
        ("amount", EvalType::Int64),
        ("status", EvalType::String),
        ("region", EvalType::String),
        ("channel", EvalType::String),
        ("label_1", EvalType::Int64),
    ];
    let text = |s: &str| {
        if s.is_empty() {
            Cell::Null
        } else {
            Cell::String(s.into())
        }
    };
    let rows = [
        (1, 7, 10, "paid", "north", "web", 1),
        (2, 7, 10, "paid", "north", "web", 5),
        (3, 8, 0, "refunded", "south", "app", 2),
        (4, 8, 25, "", "south", "", 3),
        (5, 9, 5, "paid", "", "web", 0),
    ];
    let rows = rows
        .iter()
        .map(|&(id, customer, amount, status, region, channel, label)| {
            vec![
                Cell::Int64(id),
                Cell::Int64(customer),
                Cell::Int64(amount),
                text(status),
                text(region),
                text(channel),
                Cell::Int64(label),
            ]
        })
        .collect();
    let columns = columns.iter().map(|(n, t)| (n.to_string(), t.clone()));
    Database::with_tables([("p.shop.orders", Table::new(columns.collect(), rows))])
}

/// The number a check query returns on [`orders`].
fn violations(check: &str) -> i64 {
    let result = evaluate(check, &orders(), &EvalOptions::default())
        .unwrap_or_else(|e| panic!("{e:?}\n{check}"));
    match result.rows.as_slice() {
        [row] => match row.as_slice() {
            [Cell::Int64(n)] => *n,
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

/// Nothing is offered as proven; the SQL is a candidate with a check query per caller, and on the
/// sample rows each check finds no difference.
fn assert_candidate(group: &Value) {
    assert!(group["shared_sql"].is_null(), "{group:#}");
    assert!(group["candidate_shared_sql"].is_string(), "{group:#}");
    for caller in group["callers"].as_array().unwrap() {
        assert!(caller["sql"].is_null(), "{group:#}");
        assert!(caller["candidate_sql"].is_string(), "{group:#}");
        let check = caller["check_sql"].as_str().unwrap();
        assert_eq!(violations(check), 0, "{check}");
    }
}

fn labelled(first: &str, second: &str) -> Vec<(&'static str, String)> {
    let model = |definition: &str| {
        format!(
            "SELECT o.id, o.customer_id, o.channel, o.region, {definition} AS label, o.label_1 {ORDERS} WHERE o.amount > 0"
        )
    };
    vec![("by_first", model(first)), ("by_second", model(second))]
}

#[test]
fn one_name_with_two_definitions_is_shared_under_distinct_names() {
    let group = group("conflict", &labelled("o.status", "o.amount"));
    assert_eq!(group["kind"], "conflicting_columns", "{group:#}");
    assert_eq!(group["status"], "proven", "{group:#}");
    let columns = strings(&group["columns"]);
    // `label_1` is a column of the source, so neither definition takes that name
    assert_eq!(
        columns,
        [
            "id",
            "customer_id",
            "channel",
            "region",
            "label_2",
            "label_1",
            "label_3"
        ],
        "{group:#}"
    );
    let callers = group["callers"].as_array().unwrap();
    for (caller, generated) in callers.iter().zip(["label_2", "label_3"]) {
        assert_eq!(caller["status"], "proven");
        let sql = caller["sql"].as_str().unwrap();
        assert!(sql.contains(&format!("{generated} AS label")), "{sql}");
        assert!(caller.get("candidate_sql").is_none());
    }
}

#[test]
fn definitions_that_can_raise_errors_are_not_reported_proven() {
    // computing both definitions in one model can fail on rows where one query alone did not
    let group = group("errors", &labelled("o.amount * 2", "o.amount * 3 + 1"));
    assert_eq!(group["kind"], "conflicting_columns", "{group:#}");
    assert_eq!(group["status"], "proven_with_assumptions", "{group:#}");
    for caller in group["callers"].as_array().unwrap() {
        assert!(
            strings(&caller["assumptions"])
                .iter()
                .any(|a| a.starts_with("only inputs on which both queries succeed")),
            "{group:#}"
        );
    }
    assert_candidate(&group);
    // the check does tell a wrong candidate apart: the two callers' definitions swapped
    let check = group["callers"][0]["check_sql"].as_str().unwrap();
    let wrong = check.replace("label_2 AS label", "label_3 AS label");
    assert_ne!(wrong, check);
    assert!(violations(&wrong) > 0, "{wrong}");
}

#[test]
fn an_unproved_caller_still_gets_candidate_sql_and_a_check() {
    let model = |aggregate: &str| {
        format!("SELECT o.region, {aggregate}(o.amount) AS total {ORDERS} WHERE o.amount > 0 GROUP BY 1")
    };
    let group = group(
        "unproved",
        &[("sums", model("SUM")), ("counts", model("COUNT"))],
    );
    assert_eq!(group["kind"], "conflicting_columns", "{group:#}");
    // the amounts' type is not declared, so the sum is not proved
    assert_eq!(group["status"], "unproven", "{group:#}");
    assert_eq!(group["reason_code"], "not_proved", "{group:#}");
    assert_candidate(&group);
}

#[test]
fn a_nondeterministic_definition_gets_no_sql() {
    let group = group("volatile", &labelled("o.status", "GENERATE_UUID()"));
    assert_eq!(group["status"], "unsupported", "{group:#}");
    assert_eq!(group["reason_code"], "volatile", "{group:#}");
    assert!(group["shared_sql"].is_null());
    assert!(group.get("candidate_shared_sql").is_none());
}

fn rows(sql: &str) -> EvalResult {
    let sql = sql.replace("${ref(\"shop\", \"orders\")}", "`p.shop.orders`");
    evaluate(&sql, &orders(), &EvalOptions::default()).unwrap_or_else(|e| panic!("{e:?}\n{sql}"))
}

/// Every caller of a proven group, with the shared model inlined, returns its model's rows.
fn assert_same_rows(group: &Value, models: &[(&str, String)]) {
    let shared = group["shared_sql"].as_str().unwrap();
    let name = group["name"].as_str().unwrap();
    for caller in group["callers"].as_array().unwrap() {
        let occurrence = strings(&caller["occurrences"])[0].to_string();
        let (_, original) = models
            .iter()
            .find(|(model, _)| occurrence.starts_with(&format!("p.d.{model} ")))
            .unwrap_or_else(|| panic!("{occurrence}"));
        let sql = caller["sql"].as_str().unwrap().replace(
            &format!("FROM {name}"),
            &format!("FROM (\n{shared}\n) AS {name}"),
        );
        let (expected, got) = (rows(original), rows(&sql));
        assert!(
            results_bag_equal(&expected, &got),
            "{sql}\n{expected:?}\n{got:?}"
        );
    }
}

/// `SELECT [DISTINCT] <columns>` over the orders that `filter` keeps.
fn selected(distinct: bool, columns: &str, filter: &str) -> String {
    let distinct = if distinct { "DISTINCT " } else { "" };
    format!("SELECT {distinct}{columns} {ORDERS} WHERE {filter}")
}

const KEYS: &str = "o.customer_id, o.status, o.region, o.channel";

#[test]
fn variants_that_differ_in_distinct_share_the_rows_before_it() {
    let models = [
        ("unique_keys", selected(true, KEYS, "o.amount > 0")),
        ("all_keys", selected(false, KEYS, "o.amount > 0")),
    ];
    let group = group("distinct", &models);
    assert_eq!(group["kind"], "distinct_rows", "{group:#}");
    assert_eq!(group["status"], "proven", "{group:#}");
    assert!(!group["shared_sql"].as_str().unwrap().contains("DISTINCT"));
    let distinct: Vec<bool> = group["callers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["sql"].as_str().unwrap().contains("SELECT DISTINCT"))
        .collect();
    assert_eq!(distinct.iter().filter(|d| **d).count(), 1, "{group:#}");
    assert_same_rows(&group, &models);
}

#[test]
fn distinct_variants_with_other_columns_and_filters_stay_distinct_in_the_callers() {
    let models = [
        (
            "north_keys",
            selected(true, KEYS, "o.amount > 0 AND o.label_1 < 4"),
        ),
        (
            "wide_keys",
            selected(true, &format!("{KEYS}, o.amount"), "o.amount > 0"),
        ),
    ];
    let group = group("distinct-both", &models);
    assert_eq!(group["kind"], "distinct_rows", "{group:#}");
    assert_eq!(group["status"], "proven", "{group:#}");
    assert!(!group["shared_sql"].as_str().unwrap().contains("DISTINCT"));
    for caller in group["callers"].as_array().unwrap() {
        assert!(caller["sql"].as_str().unwrap().contains("SELECT DISTINCT"));
    }
    assert_same_rows(&group, &models);
}

#[test]
fn distinct_over_a_window_or_another_join_is_not_shared() {
    let ranked = |distinct| {
        selected(
            distinct,
            &format!("{KEYS}, RANK() OVER (ORDER BY o.amount) AS place"),
            "o.amount > 0",
        )
    };
    let windowed = group(
        "distinct-window",
        &[("unique_ranks", ranked(true)), ("all_ranks", ranked(false))],
    );
    assert_eq!(windowed["status"], "unsupported", "{windowed:#}");
    assert_eq!(windowed["reason_code"], "not_filterable");
    assert!(windowed["shared_sql"].is_null());
    assert!(windowed.get("candidate_shared_sql").is_none());

    let joined = |distinct: &str, join: &str| {
        format!(
            "SELECT {distinct}{KEYS}, c.amount {ORDERS} {join} ${{ref(\"shop\", \"orders\")}} AS c ON o.customer_id = c.id WHERE o.amount > 0"
        )
    };
    let mixed = group(
        "distinct-join",
        &[
            ("unique_joined", joined("DISTINCT ", "JOIN")),
            ("all_joined", joined("", "LEFT JOIN")),
        ],
    );
    assert_eq!(mixed["kind"], "mixed", "{mixed:#}");
    assert_eq!(
        mixed["reason"],
        "the variants differ in DISTINCT and joins, which one shared model cannot absorb"
    );
}

#[test]
fn a_mixed_cluster_names_the_clauses_that_differ() {
    let model = |join: &str, column: &str| {
        format!(
            "SELECT o.id, o.customer_id, o.channel, o.region, o.status, c.{column} {ORDERS} {join} ${{ref(\"shop\", \"orders\")}} AS c ON o.customer_id = c.id WHERE o.amount > 0"
        )
    };
    let models = [
        ("inner_orders", model("JOIN", "amount")),
        ("left_orders", model("LEFT JOIN", "amount")),
    ];
    let group = group("mixed", &models);
    assert_eq!(group["kind"], "mixed", "{group:#}");
    assert_eq!(group["reason_code"], "mixed");
    assert_eq!(
        group["reason"],
        "the variants differ in joins, which one shared model cannot absorb"
    );
    assert!(group["shared_sql"].is_null());
    assert!(group.get("candidate_shared_sql").is_none());
}

#[test]
fn duplicates_names_what_stops_a_shared_select() {
    let root = project("duplicates", &labelled("o.status", "o.amount"));
    let doc = run(&root, Command::Duplicates, &[".", "--min-nodes", "6"]);
    let cluster = &doc["near"][0];
    assert_eq!(cluster["kind"], "conflicting_columns", "{doc:#}");
    assert_eq!(
        cluster["reason"],
        "two variants return a column of one name with different definitions"
    );
    assert!(cluster["shared_sql"].is_null());
    let _ = std::fs::remove_dir_all(&root);
}
