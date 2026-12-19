//! A known-differences file read by `semantic-parity` and by the reconciliation query.

use kumosql_analysis::data_profile::{table_from_records, LocalExecutor, Record};
use kumosql_analysis::known_differences::{
    check_with_known_differences, parse_text, KnownSet, MagnitudeCheck,
};
use kumosql_analysis::reconcile::{build_reconcile_sql, reconcile, ReconcileOptions};
use kumosql_analysis::semantic_parity::{ParityRequest, ParityStatus, ParityTarget};
use kumosql_prover::AssumptionPolicy;
use serde_json::{json, Value as Json};

fn entries(yaml: &str) -> KnownSet {
    KnownSet {
        entries: parse_text(yaml, "yaml").expect("entries"),
        old_model: None,
        new_model: None,
    }
}

fn rejected(text: &str, extension: &str) -> String {
    parse_text(text, extension)
        .expect_err("the file must be rejected")
        .0
}

// ---- the file

#[test]
fn a_file_is_yaml_or_json_by_extension_or_by_content() {
    let yaml = "known_differences:\n  - id: tier_remap\n    models: {old: shop.orders_v1, new: shop.orders_v2}\n    columns: [tier]\n    predicate: \"l.tier = 'basic'\"\n    expected: {max_row_share: 0.02, max_rows: 500}\n    reason: Basic accounts were merged.\n    owner: data-platform\n";
    let from_yaml = parse_text(yaml, "yaml").unwrap();
    assert_eq!(from_yaml.len(), 1);
    let entry = &from_yaml[0];
    assert_eq!(entry.id, "tier_remap");
    assert_eq!(entry.old.as_deref(), Some("shop.orders_v1"));
    assert_eq!(entry.new.as_deref(), Some("shop.orders_v2"));
    assert_eq!(entry.expected.unwrap().max_rows, Some(500));
    assert_eq!(entry.owner.as_deref(), Some("data-platform"));
    let json = r#"[{"id": "tier_remap", "models": ["shop.orders_v1", "shop.orders_v2"], "columns": ["tier"], "predicate": "l.tier = 'basic'", "expected": {"max_row_share": 0.02, "max_rows": 500}, "reason": "Basic accounts were merged.", "owner": "data-platform"}]"#;
    assert_eq!(parse_text(json, "json").unwrap(), from_yaml);
    // No usable extension: the first character decides.
    assert_eq!(parse_text(json, "").unwrap(), from_yaml);
    assert_eq!(parse_text(yaml, "txt").unwrap(), from_yaml);
}

#[test]
fn a_malformed_file_is_rejected_without_echoing_its_contents() {
    let secret = "SECRET_LITERAL_91";
    let cases = [
        // duplicate id (case ignored)
        format!("- {{id: a, columns: [x]}}\n- {{id: A, columns: [y], reason: {secret}}}"),
        // unknown key
        format!("- {{id: a, columns: [x], colour: {secret}}}"),
        // neither columns nor a predicate
        format!("- {{id: a, reason: {secret}}}"),
        // a statement, not a condition
        format!("- {{id: a, predicate: \"l.x = '{secret}'; DROP TABLE t\"}}"),
        // a subquery
        format!("- {{id: a, predicate: \"l.x IN (SELECT '{secret}')\"}}"),
        // expected out of range or empty
        format!("- {{id: a, columns: [x], expected: {{max_row_share: 1.5}}, reason: {secret}}}"),
        "- {id: a, columns: [x], expected: {}}".to_string(),
        "- {id: a, columns: [x], expected: {max_rows: -1}}".to_string(),
        // bad model pair, bad column, bad id
        format!("- {{id: a, columns: [x], models: [only_one, {secret}, third]}}"),
        "- {id: a, columns: [\"x; y\"]}".to_string(),
        format!("- {{id: \"{secret} bad id\", columns: [x]}}"),
        // not a list
        format!("known_differences: {secret}"),
        format!("{{other: [{secret}]}}"),
        // not parseable at all
        format!("- [{secret}"),
    ];
    for case in cases {
        let message = rejected(&case, "yaml");
        assert!(!message.contains(secret), "{message}");
    }
    let message = rejected("- {id: a, columns: [x], colour: red}", "yaml");
    assert!(
        message.contains("colour"),
        "the offending key is named: {message}"
    );
    let message = rejected("- {id: a, columns: [x]}\n- {id: A, columns: [y]}", "yaml");
    assert!(message.contains("'A'"), "{message}");
}

// ---- semantic-parity

fn request(legacy: &str, replacement: &str) -> ParityRequest {
    ParityRequest {
        legacy_sql: legacy.into(),
        target: ParityTarget::Single {
            name: "orders_v2".into(),
            sql: replacement.into(),
        },
        column_mask: None,
        schema: None,
        same_tie_breaking: false,
        congruence: false,
        shared_choice: false,
        admission: AssumptionPolicy::default(),
        reconcile: None,
    }
}

const LEGACY: &str = "SELECT order_id, net_sales, promo_code FROM orders";
const REPLACEMENT: &str = "SELECT order_id, net_sales FROM orders";

#[test]
fn a_difference_only_inside_an_entry_is_a_known_difference() {
    let request = request(LEGACY, REPLACEMENT);
    let plain = kumosql_analysis::semantic_parity::check_semantic_parity(&request);
    assert_eq!(plain.status, ParityStatus::Broken, "{plain:#?}");

    let known = entries(
        "- {id: promo_dropped, columns: [promo_code], reason: Promotions moved to another model, owner: growth}",
    );
    let report = check_with_known_differences(&request, &known);
    assert_eq!(report.status, ParityStatus::KnownDifference, "{report:#?}");
    let kd = report.known_differences.as_ref().unwrap();
    assert_eq!(kd.applied.len(), 1);
    assert_eq!(kd.applied[0].id, "promo_dropped");
    assert_eq!(kd.applied[0].owner.as_deref(), Some("growth"));
    assert!(kd.stale.is_empty(), "{kd:?}");
    assert!(kd
        .known_breaks
        .iter()
        .any(|b| b.column.as_deref() == Some("promo_code")));
    // A known difference is not an equivalence: nothing is admitted on its strength.
    assert_eq!(report.admission_permitted, Some(false));
    assert!(report.breaks.is_empty());
}

#[test]
fn a_difference_partly_outside_the_entries_still_fails() {
    // `net_sales` is computed differently too: only promo_code is a known difference.
    let request = request(
        "SELECT order_id, gross_sales - discount AS net_sales, promo_code FROM orders",
        "SELECT order_id, gross_sales - tax AS net_sales FROM orders",
    );
    let known = entries("- {id: promo_dropped, columns: [promo_code]}");
    let report = check_with_known_differences(&request, &known);
    assert_eq!(report.status, ParityStatus::Broken, "{report:#?}");
    let kd = report.known_differences.as_ref().unwrap();
    assert!(
        kd.notes.iter().any(|n| n.contains("outside")),
        "the remaining difference is said to be outside: {kd:?}"
    );
    assert!(kd.applied.iter().all(|a| a.id == "promo_dropped"));
    assert!(!report.breaks.is_empty(), "the normal failure is kept");
}

#[test]
fn an_entry_for_a_column_that_does_not_differ_is_stale() {
    let request = request(LEGACY, REPLACEMENT);
    let known = entries(
        "- {id: promo_dropped, columns: [promo_code]}\n- {id: region_rounding, columns: [net_sales]}",
    );
    let report = check_with_known_differences(&request, &known);
    assert_eq!(report.status, ParityStatus::KnownDifference, "{report:#?}");
    let kd = report.known_differences.unwrap();
    assert_eq!(kd.stale, vec!["region_rounding".to_string()]);
    assert_eq!(kd.applied.len(), 1);

    // An equivalent pair stays equivalent and every entry is stale.
    let same = self::request(
        "SELECT order_id, net_sales FROM orders",
        "SELECT order_id, net_sales FROM orders",
    );
    let report = check_with_known_differences(&same, &known);
    assert_eq!(report.status, ParityStatus::Equivalent);
    let kd = report.known_differences.unwrap();
    assert_eq!(kd.stale.len(), 2);
    assert!(kd.applied.is_empty());
}

#[test]
fn a_row_scoped_entry_is_not_confirmed_offline_and_other_models_are_not_applicable() {
    let request = request(LEGACY, REPLACEMENT);
    let mut known = entries(
        "- {id: promo_rows, columns: [promo_code], predicate: \"l.promo_code IS NOT NULL\"}\n- {id: other_pair, columns: [promo_code], models: {old: shop.carts_v1, new: shop.carts_v2}}",
    );
    known.old_model = Some("shop.orders_v1".into());
    known.new_model = Some("shop.orders_v2".into());
    let report = check_with_known_differences(&request, &known);
    // A predicate is about rows; only a data run can say the rows are inside it.
    assert_eq!(report.status, ParityStatus::Broken, "{report:#?}");
    let kd = report.known_differences.unwrap();
    assert_eq!(kd.unchecked, vec!["promo_rows".to_string()]);
    assert_eq!(kd.not_applicable, vec!["other_pair".to_string()]);
    assert!(kd.stale.is_empty());

    // The same entry about the compared models applies.
    let mut known = entries(
        "- {id: promo_dropped, columns: [promo_code], models: {old: orders_v1, new: orders_v2}}",
    );
    known.old_model = Some("shop.orders_v1".into());
    known.new_model = Some("shop.orders_v2".into());
    assert_eq!(
        check_with_known_differences(&request, &known).status,
        ParityStatus::KnownDifference
    );
    // Without model names an entry that names models cannot be shown to apply.
    known.old_model = None;
    assert_eq!(
        check_with_known_differences(&request, &known).status,
        ParityStatus::Broken
    );
}

#[test]
fn an_expected_size_is_not_checked_offline_and_says_so() {
    let request = request(LEGACY, REPLACEMENT);
    let known =
        entries("- {id: promo_dropped, columns: [promo_code], expected: {max_row_share: 0.02}}");
    let report = check_with_known_differences(&request, &known);
    assert_eq!(report.status, ParityStatus::KnownDifference);
    let kd = report.known_differences.unwrap();
    assert_eq!(kd.magnitude_unchecked, vec!["promo_dropped".to_string()]);
}

// ---- reconciliation

fn records(columns: &[&str], rows: &[Vec<Json>]) -> Vec<Record> {
    rows.iter()
        .map(|r| {
            columns
                .iter()
                .map(|c| c.to_string())
                .zip(r.iter().cloned())
                .collect()
        })
        .collect()
}

fn tables() -> LocalExecutor {
    let mut ex = LocalExecutor::new();
    let columns = ["order_id", "status", "tier", "amount"];
    let (nodes, table) = table_from_records(&records(
        &columns,
        &[
            vec![json!(1), json!("paid"), json!("gold"), json!(10.0)],
            vec![json!(2), json!("paid"), json!("basic"), json!(20.0)],
            vec![json!(3), json!("paid"), json!("basic"), json!(30.0)],
            vec![json!(4), json!("paid"), json!("gold"), json!(40.0)],
            vec![json!(5), json!("paid"), json!("gold"), json!(50.0)],
            vec![json!(6), json!("paid"), json!("gold"), json!(60.0)],
            vec![json!(7), json!("paid"), json!("gold"), json!(70.0)],
            vec![json!(8), json!("paid"), json!("gold"), json!(80.0)],
            vec![json!(9), json!("paid"), json!("gold"), json!(90.0)],
            vec![json!(10), json!("paid"), json!("gold"), json!(100.0)],
        ],
    ));
    ex.add_table("orders_v1", nodes, table);
    let (nodes, table) = table_from_records(&records(
        &columns,
        &[
            vec![json!(1), json!("paid"), json!("gold"), json!(10.0)],
            // tier moved: inside the known difference
            vec![json!(2), json!("paid"), json!("standard"), json!(20.0)],
            // tier moved, and the amount changed too: outside it
            vec![json!(3), json!("paid"), json!("standard"), json!(31.0)],
            // status changed only: outside it
            vec![json!(4), json!("late"), json!("gold"), json!(40.0)],
            vec![json!(5), json!("paid"), json!("gold"), json!(50.0)],
            vec![json!(6), json!("paid"), json!("gold"), json!(60.0)],
            vec![json!(7), json!("paid"), json!("gold"), json!(70.0)],
            vec![json!(8), json!("paid"), json!("gold"), json!(80.0)],
            vec![json!(9), json!("paid"), json!("gold"), json!(90.0)],
            vec![json!(10), json!("paid"), json!("gold"), json!(100.0)],
        ],
    ));
    ex.add_table("orders_v2", nodes, table);
    ex
}

fn run(text: &str) -> Json {
    let options = ReconcileOptions {
        known: Some(entries(text)),
        ..ReconcileOptions::default()
    };
    let result = reconcile(
        "orders_v1",
        "orders_v2",
        &["order_id"],
        &mut tables(),
        &options,
    )
    .unwrap();
    result.to_json()
}

fn find<'a>(result: &'a Json, id: &str) -> &'a Json {
    result["known_differences"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == id)
        .unwrap_or_else(|| panic!("no entry {id}: {result}"))
}

#[test]
fn reconciliation_explains_only_the_rows_inside_an_entry() {
    let result = run("- {id: tier_remap, columns: [tier]}");
    // Row 2 differs in tier only. Row 3 differs in tier and amount, row 4 in status: unexplained.
    assert_eq!(result["mismatched_rows"], 3, "{result}");
    assert_eq!(result["explained_rows"], 1, "{result}");
    assert_eq!(result["unexplained_rows"], 2, "{result}");
    assert_eq!(find(&result, "tier_remap")["matched_rows"], 1);
    assert_eq!(find(&result, "tier_remap")["stale"], false);
}

#[test]
fn reconciliation_with_a_predicate_and_columns_needs_both() {
    // The predicate holds for rows 2 and 3; the columns exclude row 3 (amount differs too).
    let result = run("- {id: basic_remap, columns: [tier], predicate: \"l.tier = 'basic'\"}");
    assert_eq!(result["explained_rows"], 1, "{result}");
    assert_eq!(result["unexplained_rows"], 2, "{result}");
    // A predicate alone explains whole rows, like a rule.
    let result = run("- {id: basic_rows, predicate: \"l.tier = 'basic'\"}");
    assert_eq!(result["explained_rows"], 2, "{result}");
    assert_eq!(result["unexplained_rows"], 1, "{result}");
}

#[test]
fn an_expected_size_bounds_what_an_entry_explains() {
    // One row is inside the entry out of ten keys: 10%.
    let within =
        run("- {id: tier_remap, columns: [tier], expected: {max_row_share: 0.2, max_rows: 5}}");
    assert_eq!(within["explained_rows"], 1, "{within}");
    assert_eq!(find(&within, "tier_remap")["within_expected"], true);

    let too_many = run("- {id: tier_remap, columns: [tier], expected: {max_rows: 0}}");
    assert_eq!(too_many["explained_rows"], 0, "{too_many}");
    assert_eq!(too_many["unexplained_rows"], 3);
    assert_eq!(find(&too_many, "tier_remap")["within_expected"], false);

    let too_wide = run("- {id: tier_remap, columns: [tier], expected: {max_row_share: 0.05}}");
    assert_eq!(too_wide["explained_rows"], 0, "{too_wide}");
    assert_eq!(find(&too_wide, "tier_remap")["within_expected"], false);
}

#[test]
fn entries_that_match_nothing_are_stale() {
    let result = run(
        "- {id: tier_remap, columns: [tier]}\n- {id: never_differs, columns: [amount], predicate: \"l.amount > 1000\"}\n- {id: no_such_column, columns: [region]}\n- {id: wrong_models, columns: [tier], models: {old: carts_v1, new: carts_v2}}",
    );
    assert_eq!(find(&result, "tier_remap")["stale"], false);
    assert_eq!(find(&result, "never_differs")["stale"], true);
    assert_eq!(find(&result, "no_such_column")["stale"], true);
    // An entry about other models is not part of this comparison at all.
    assert!(result["known_differences"]
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["id"] != "wrong_models"));
}

#[test]
fn the_generated_sql_carries_the_magnitude_check_and_stays_read_only() {
    let mut schema_side = tables();
    let options = ReconcileOptions {
        known: Some(entries(
            "- {id: tier_remap, columns: [tier], predicate: \"l.tier = 'basic'\", expected: {max_row_share: 0.02, max_rows: 500}}",
        )),
        ..ReconcileOptions::default()
    };
    let plan = kumosql_analysis::reconcile::plan_reconcile(
        "orders_v1",
        "orders_v2",
        &["order_id"],
        &mut schema_side,
        &options,
    )
    .unwrap();
    assert!(plan.sql.contains("k1_rows"), "{}", plan.sql);
    assert!(plan.sql.contains("k1_within"), "{}", plan.sql);
    assert!(plan.sql.contains("<= 500"), "{}", plan.sql);
    assert!(plan.sql.contains("<= 0.02 * COUNTIF"), "{}", plan.sql);
    kumosql_sql::validate_readonly_query(&plan.sql).expect("read-only");
    let report = plan.known_report.unwrap();
    assert_eq!(
        report.checks,
        vec![MagnitudeCheck {
            id: "tier_remap".into(),
            columns: vec!["k1_rows".into(), "k1_within".into()]
        }]
    );
    assert_eq!(report.applied.len(), 1);
    // Without a file the query is what it was.
    let plain = build_reconcile_sql(
        "orders_v1",
        "orders_v2",
        &["order_id"],
        &mut tables(),
        &ReconcileOptions::default(),
    )
    .unwrap();
    assert!(!plain.contains("kumo_sz"), "{plain}");
    assert!(!plain.contains("k1_within"), "{plain}");
}
