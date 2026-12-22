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
        "schema.sql",
        "CREATE TABLE p.shop.orders (id INT64, customer_id INT64, amount INT64, status STRING, region STRING, channel STRING, label_1 INT64, price FLOAT64);",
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
    group_with(name, models, &[])
}

/// [`group`] with the column types of `shop.orders` given.
fn typed_group(name: &str, models: &[(&str, String)]) -> Value {
    group_with(name, models, &["--schema", "schema.sql"])
}

fn group_with(name: &str, models: &[(&str, String)], extra: &[&str]) -> Value {
    let root = project(name, models);
    let mut args = vec![".", "--near-duplicates", "--min-nodes", "6"];
    args.extend(extra);
    let doc = run(&root, Command::SharedModels, &args);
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
        ("price", EvalType::Float64),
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
                Cell::Float64(amount as f64 / 4.0),
            ]
        })
        .collect();
    let columns = columns.iter().map(|(n, t)| (n.to_string(), t.clone()));
    Database::with_tables([("p.shop.orders", Table::new(columns.collect(), rows))])
}

/// [`assert_offered`], and on the sample rows each check finds no difference.
fn assert_candidate(group: &Value) {
    assert_offered(group);
    for caller in group["callers"].as_array().unwrap() {
        let check = caller["check_sql"].as_str().unwrap();
        assert_eq!(violations(check), 0, "{check}");
    }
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

/// Nothing is offered as proven; the SQL is a candidate with a check query per caller.
fn assert_offered(group: &Value) {
    assert!(group["shared_sql"].is_null(), "{group:#}");
    assert!(group["candidate_shared_sql"].is_string(), "{group:#}");
    for caller in group["callers"].as_array().unwrap() {
        assert!(caller["sql"].is_null(), "{group:#}");
        assert!(caller["candidate_sql"].is_string(), "{group:#}");
        let check = caller["check_sql"].as_str().unwrap();
        assert!(
            check.starts_with("SELECT COUNT(*) AS violations"),
            "{check}"
        );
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

/// Every caller, with the shared model inlined, returns its model's rows.
fn assert_same_rows(group: &Value, models: &[(&str, String)]) {
    let shared = group["shared_sql"]
        .as_str()
        .or_else(|| group["candidate_shared_sql"].as_str())
        .unwrap();
    let name = group["name"].as_str().unwrap();
    for caller in group["callers"].as_array().unwrap() {
        let occurrence = strings(&caller["occurrences"])[0].to_string();
        let (_, original) = models
            .iter()
            .find(|(model, _)| occurrence.starts_with(&format!("p.d.{model} ")))
            .unwrap_or_else(|| panic!("{occurrence}"));
        let sql = sql_of(caller).replace(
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

const COUNTS: &str =
    "o.region, COUNT(*) AS n, COUNT(o.channel) AS k, MIN(o.amount) AS lo, MAX(o.amount) AS hi";
const SUMS: &str = "o.region, SUM(o.amount) AS total, COUNT(*) AS n";

/// `SELECT <columns>` over the orders that `filter` keeps, grouped by region.
fn by_region(columns: &str, filter: &str) -> String {
    format!("SELECT {columns} {ORDERS} WHERE {filter} GROUP BY o.region")
}

fn sql_of<'a>(caller: &'a Value) -> &'a str {
    caller["sql"]
        .as_str()
        .or_else(|| caller["candidate_sql"].as_str())
        .unwrap()
}

#[test]
fn grouped_counts_with_different_filters_group_by_the_filter_column() {
    let models = [
        ("first", by_region(COUNTS, "o.label_1 = 1")),
        ("second", by_region(COUNTS, "o.label_1 = 5")),
    ];
    let group = typed_group("grouped-eq", &models);
    assert_eq!(group["status"], "proven", "{group:#}");
    let shared = group["shared_sql"].as_str().unwrap();
    assert!(shared.contains("GROUP BY o.region, o.label_1"), "{shared}");
    for caller in group["callers"].as_array().unwrap() {
        // one shared row per region and status, so nothing is added up again
        assert!(!sql_of(caller).contains("GROUP BY"), "{group:#}");
    }
    assert_same_rows(&group, &models);
}

#[test]
fn a_string_filter_column_states_its_collation_premise() {
    let models = [
        ("paid", by_region(COUNTS, "o.status = 'paid'")),
        ("refunded", by_region(COUNTS, "o.status = 'refunded'")),
    ];
    let group = group("grouped-string", &models);
    // grouping by the column and then comparing it needs exact comparison of its values
    assert_eq!(group["status"], "proven_with_assumptions", "{group:#}");
    for caller in group["callers"].as_array().unwrap() {
        assert!(
            strings(&caller["assumptions"])
                .iter()
                .any(|a| a.contains("binary collation")),
            "{group:#}"
        );
    }
    assert_candidate(&group);
}

#[test]
fn grouped_callers_that_keep_several_shared_groups_add_them_up() {
    // each caller keeps two of the shared groups
    let models = [
        ("low", by_region(COUNTS, "o.label_1 IN (1, 5)")),
        ("high", by_region(COUNTS, "o.label_1 IN (2, 3)")),
    ];
    let group = typed_group("grouped-in", &models);
    // adding the finer counts up is a sum, which could overflow where no count would
    assert_eq!(group["status"], "proven_with_assumptions", "{group:#}");
    assert_candidate(&group);
    for caller in group["callers"].as_array().unwrap() {
        let sql = sql_of(caller);
        assert!(
            sql.contains("SUM(n) AS n") && sql.contains("SUM(k) AS k"),
            "{sql}"
        );
        assert!(sql.contains("MIN(lo) AS lo") && sql.contains("GROUP BY region"));
    }
    assert_same_rows(&group, &models);
}

#[test]
fn grouped_sums_are_proved_under_the_stated_error_premise() {
    let models = [
        ("all_orders", by_region(SUMS, "o.amount >= 0")),
        (
            "paid_orders",
            by_region(SUMS, "o.amount >= 0 AND o.status = 'paid'"),
        ),
    ];
    let group = typed_group("grouped-sum", &models);
    assert_eq!(group["kind"], "grouped_filters", "{group:#}");
    // the finer sums are over rows one query alone never added, so they could overflow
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
}

#[test]
fn minima_and_maxima_of_finer_groups_are_proved() {
    // every grouping column is a declared INT64, so nothing rests on how values compare
    let extremes = |labels: &str| {
        format!(
            "SELECT o.customer_id, MIN(o.amount) AS lo, MAX(o.amount) AS hi {ORDERS} WHERE o.label_1 IN ({labels}) GROUP BY o.customer_id"
        )
    };
    let models = [("low", extremes("1, 5")), ("high", extremes("2, 3"))];
    let group = typed_group("grouped-extremes", &models);
    assert_eq!(group["status"], "proven", "{group:#}");
    for caller in group["callers"].as_array().unwrap() {
        assert!(sql_of(caller).contains("MIN(lo) AS lo"), "{group:#}");
    }
    assert_same_rows(&group, &models);
}

#[test]
fn a_null_filter_reads_the_null_group() {
    let models = [
        ("unknown", by_region(SUMS, "o.status IS NULL")),
        ("paid", by_region(SUMS, "o.status = 'paid'")),
    ];
    let group = typed_group("grouped-null", &models);
    assert_ne!(group["status"], "proven", "{group:#}");
    assert!(group["candidate_shared_sql"]
        .as_str()
        .unwrap()
        .contains("o.status IS NULL"));
    assert_candidate(&group);
}

#[test]
fn a_count_over_no_rows_stays_zero() {
    let total = |label: i64| {
        format!(
            "SELECT COUNT(*) AS n, COUNT(o.channel) AS k, MAX(o.amount) AS hi {ORDERS} WHERE o.label_1 = {label}"
        )
    };
    // no order has label 9
    let models = [("unused", total(9)), ("used", total(1))];
    let group = typed_group("grouped-global", &models);
    assert_eq!(group["status"], "proven_with_assumptions", "{group:#}");
    assert_candidate(&group);
    assert_same_rows(&group, &models);
    let callers = group["callers"].as_array().unwrap();
    assert!(callers
        .iter()
        .all(|c| sql_of(c).contains("COALESCE(SUM(n), 0) AS n")));
    // a sum of counts alone is NULL over no rows, which the model never returns
    let unused = callers
        .iter()
        .find(|c| sql_of(c).contains("label_1 = 9"))
        .unwrap();
    let inline = |sql: &str| {
        sql.replace(
            "FROM shared_superset",
            &format!(
                "FROM (\n{}\n) AS shared_superset",
                group["candidate_shared_sql"].as_str().unwrap()
            ),
        )
    };
    let bare = inline(&sql_of(unused).replace("COALESCE(SUM(n), 0) AS n", "SUM(n) AS n"));
    assert!(!results_bag_equal(&rows(&models[0].1), &rows(&bare)));
}

#[test]
fn a_float_sum_is_never_reported_proven_when_it_is_added_again() {
    let price = "o.region, SUM(o.price) AS total, COUNT(*) AS n";
    let models = [
        ("all_orders", by_region(price, "o.amount >= 0")),
        (
            "paid_orders",
            by_region(price, "o.amount >= 0 AND o.status = 'paid'"),
        ),
    ];
    let group = typed_group("grouped-float", &models);
    assert_eq!(group["status"], "unproven", "{group:#}");
    let added = group["callers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| sql_of(c).contains("SUM(total) AS total"))
        .unwrap();
    assert_eq!(added["status"], "unknown", "{group:#}");
    assert!(
        strings(&added["assumptions"])
            .iter()
            .any(|a| a.contains("FLOAT64")),
        "{group:#}"
    );
    assert_offered(&group);
    assert_same_rows(&group, &models);
}

#[test]
fn an_average_is_rebuilt_from_a_sum_and_a_count() {
    let mean = "o.region, AVG(o.amount) AS mean, COUNT(*) AS n";
    let models = [
        ("all_orders", by_region(mean, "o.amount >= 0")),
        (
            "paid_orders",
            by_region(mean, "o.amount >= 0 AND o.status = 'paid'"),
        ),
    ];
    let group = typed_group("grouped-avg", &models);
    assert_eq!(group["status"], "unproven", "{group:#}");
    let rebuilt = group["callers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| sql_of(c).contains("SAFE_DIVIDE(SUM(mean_sum), SUM(mean_count)) AS mean"))
        .unwrap_or_else(|| panic!("{group:#}"));
    assert!(!sql_of(rebuilt).contains("AVG("));
    assert_offered(&group);
    assert_same_rows(&group, &models);
}

#[test]
fn having_stays_with_each_caller() {
    let models = [
        (
            "busy_paid",
            format!(
                "{} HAVING SUM(o.amount) > 15",
                by_region(SUMS, "o.status = 'paid'")
            ),
        ),
        (
            "busy_refunded",
            format!(
                "{} HAVING COUNT(*) > 1",
                by_region(SUMS, "o.status = 'refunded'")
            ),
        ),
    ];
    let group = typed_group("grouped-having", &models);
    assert_ne!(group["status"], "proven", "{group:#}");
    let shared = group["candidate_shared_sql"].as_str().unwrap();
    assert!(!shared.contains("HAVING"), "{shared}");
    assert_candidate(&group);
    // without its HAVING the caller returns other rows, and the check says so
    let caller = &group["callers"][0];
    let check = caller["check_sql"].as_str().unwrap();
    let dropped = check
        .replace(" AND total > 15", "")
        .replace(" AND n > 1", "");
    assert_ne!(dropped, check);
    assert!(violations(&dropped) > 0, "{dropped}");
}

#[test]
fn distinct_counts_and_rollups_are_not_added_up() {
    let distinct = "o.region, COUNT(DISTINCT o.customer_id) AS u, COUNT(*) AS n";
    let counted = group(
        "grouped-distinct",
        &[
            ("all_orders", by_region(distinct, "o.amount >= 0")),
            (
                "paid_orders",
                by_region(distinct, "o.amount >= 0 AND o.status = 'paid'"),
            ),
        ],
    );
    assert_eq!(counted["status"], "unsupported", "{counted:#}");
    assert_eq!(counted["reason_code"], "not_reaggregable");
    assert!(counted["shared_sql"].is_null());
    assert!(counted.get("candidate_shared_sql").is_none());

    let rollup = |status: &str| {
        format!("SELECT {COUNTS} {ORDERS} WHERE o.status = '{status}' GROUP BY ROLLUP(o.region)")
    };
    let rolled = group(
        "grouped-rollup",
        &[("paid", rollup("paid")), ("refunded", rollup("refunded"))],
    );
    assert_eq!(rolled["reason_code"], "not_reaggregable", "{rolled:#}");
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
fn different_grouping_keys_are_named_as_the_difference() {
    let model = |key: &str| {
        format!(
            "SELECT o.{key} AS slice, SUM(o.amount) AS total, COUNT(*) AS n, MIN(o.amount) AS lo, MAX(o.amount) AS hi {ORDERS} WHERE o.amount > 0 GROUP BY o.{key}"
        )
    };
    let group = group(
        "grouped-keys",
        &[
            ("by_region", model("region")),
            ("by_channel", model("channel")),
        ],
    );
    assert_eq!(group["kind"], "mixed", "{group:#}");
    assert_eq!(
        group["reason"],
        "the variants differ in GROUP BY keys, which one shared model cannot absorb"
    );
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
