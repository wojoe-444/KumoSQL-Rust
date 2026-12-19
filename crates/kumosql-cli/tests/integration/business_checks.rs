//! `kumosql business-checks`: the binary, `kumosql_api` and the checks library give the same
//! answer for one v1 request; the request is strict and errors do not repeat it.

use super::business_common as common;

use common::*;
use kumosql_cli::{
    business_checks_json, parse_business_checks_request, run, BusinessCheck, Request,
};
use serde_json::{json, Value};

#[test]
fn file_stdin_and_library_hosts_print_the_same_document() {
    let path = example_path();
    let text = std::fs::read(&path).unwrap();
    let from_file = cli(
        &["business-checks", path.to_str().unwrap(), "--offline"],
        b"",
    );
    let from_stdin = cli(&["business-checks", "-"], &text);
    let implicit_stdin = cli(&["business-checks"], &text);
    let api = run(&Request::BusinessChecks { request: path }, false);
    assert_eq!(from_file.code, Some(0), "{}", from_file.stderr);
    assert_eq!(api.exit_code, 0);
    assert!(api.stderr.is_none());
    for run in [&from_file, &from_stdin, &implicit_stdin] {
        assert_eq!(run.stdout, api.stdout);
        assert!(run.stderr.is_empty());
    }
    let pretty = cli(&["business-checks", "-", "--pretty"], &text);
    let a: Value = serde_json::from_str(&pretty.stdout).unwrap();
    let b: Value = serde_json::from_str(&api.stdout).unwrap();
    assert_eq!(a, b);

    assert!(api.stdout.starts_with(&format!(
        "{{\"schema\":\"kumosql/business-checks/v1\",\"kumosql_version\":\"{}\",\"executed\":false,",
        kumosql_cli::VERSION
    )));
    let ids: Vec<&str> = b["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            "orders_have_one_current_customer",
            "live_orders_are_not_archived",
            "one_price_at_a_time",
            "invoices_match_their_lines"
        ]
    );
}

#[test]
fn each_check_is_exactly_what_its_library_generates() {
    let text = std::fs::read_to_string(example_path()).unwrap();
    let doc = business_checks_json(&text).unwrap();
    let request = parse_business_checks_request(&text).unwrap();
    let golden = root().join("crates/kumosql-checks/tests/fixtures/relational");
    for (generated, named) in doc.report.checks.iter().zip(&request.checks) {
        assert_eq!(generated.id, named.id);
        assert_eq!(generated.kind, named.check.kind());
        assert!(generated.script.ends_with(&format!("{};\n", generated.sql)));
        match &named.check {
            // The relational examples are the checks crate's golden fixtures.
            BusinessCheck::JoinMatch(_) => assert_eq!(
                generated.script,
                normalized(
                    &std::fs::read_to_string(golden.join("orders_customer_exactly_one.sql"))
                        .unwrap()
                )
            ),
            BusinessCheck::DisjointKeys(_) => assert_eq!(
                generated.script,
                normalized(
                    &std::fs::read_to_string(golden.join("orders_archive_disjoint.sql")).unwrap()
                )
            ),
            BusinessCheck::PeriodOverlap(check) => {
                let direct = check.violation_sql().unwrap();
                assert_eq!(generated.sql, direct.sql);
                assert_eq!(generated.columns, direct.columns);
                assert_eq!(generated.description, direct.description);
                assert_eq!(generated.script, direct.standalone());
            }
            BusinessCheck::InvoiceReconciliation(check) => {
                let direct = check.violation_sql().unwrap();
                assert_eq!(generated.sql, direct.sql);
                assert_eq!(generated.columns, direct.columns);
                assert_eq!(generated.script, direct.standalone());
            }
            BusinessCheck::PeriodCalendar(check) => {
                let direct = check.violation_sql().unwrap();
                assert_eq!(generated.sql, direct.sql);
                assert_eq!(generated.columns, direct.columns);
                assert_eq!(generated.script, direct.standalone());
            }
            BusinessCheck::CalendarIntegrity(check) => {
                let direct = check.violation_sql().unwrap();
                assert_eq!(generated.sql, direct.sql);
                assert_eq!(generated.script, direct.standalone());
            }
        }
    }
    // A request built in Rust reads back as the same checks.
    let again = parse_business_checks_request(&request.to_json()).unwrap();
    assert_eq!(again, request);
}

#[test]
fn messages_locate_the_problem_without_repeating_the_request() {
    let mut v = example_check(0);
    v["parent"]["filter"]["left"] = json!(["column", MARKER]);
    assert_eq!(
        refused(&with_check(v).to_string()),
        "checks[0]: unexpected field, or an array in place of an object, in the join_match check at parent.filter.left"
    );
    let mut v = example_check(0);
    v.as_object_mut().unwrap().remove("matching");
    assert_eq!(
        refused(&with_check(v).to_string()),
        "checks[0]: the join_match check is missing field `matching`"
    );
    // Structural refusals of the libraries, with the names in the request.
    let mut v = example_check(0);
    v["child"]["columns"] = json!([MARKER, "b"]);
    assert_eq!(
        refused(&with_check(v).to_string()),
        "checks[0]: the child side has 2 key columns but the parent side has 1"
    );
    let mut v = example_check(1);
    v["left"]["relation"] = json!("");
    v["left"]["columns"] = json!([MARKER, "b"]);
    v["right"]["columns"] = json!(["a", MARKER]);
    let message = refused(&with_check(v).to_string());
    assert_eq!(
        message,
        "checks[0]: check is ill-formed: relation name is empty or contains control characters"
    );
    let mut v = example_check(0);
    v["bounds"] = json!({"min": 0});
    assert_eq!(
        refused(&with_check(v).to_string()),
        "checks[0]: match bounds with min 0 and no max accept every row; set a min or a max"
    );
    let mut v = example_check(2);
    v["entity"] = json!([MARKER, MARKER]);
    assert_eq!(
        refused(&with_check(v).to_string()),
        "checks[0]: invalid `entity`: columns must be distinct"
    );
    let mut v = example_check(0);
    v["parent"]["filter"] =
        json!({"op": "in", "term": {"term": "column", "name": MARKER}, "values": []});
    assert_eq!(
        refused(&with_check(v).to_string()),
        "checks[0]: check is ill-formed: `IN` list is empty"
    );
    // Duplicate ids and keys, and JSON errors, point at a position only.
    let mut twice = example();
    twice["checks"][1]["id"] = json!("orders_have_one_current_customer");
    assert_eq!(
        refused(&twice.to_string()),
        "checks[1]: \"id\" repeats an earlier check's id"
    );
    let duplicate = format!(
        r#"{{"request": "kumosql/business-checks-request/v1", "checks": [{{"id": "{MARKER}", "id": "{MARKER}"}}]}}"#
    );
    assert!(refused(&duplicate).contains("unique keys (line 1"));
    assert!(refused(&format!("{{\"{MARKER}\": ")).contains("line 1"));
    assert!(refused("[]").starts_with("expected a JSON object"));
    let big = format!(
        "{{\"request\": \"kumosql/business-checks-request/v1\", \"checks\": [], \"x\": \"{}\"}}",
        MARKER.repeat(kumosql_cli::MAX_BUSINESS_CHECKS_BYTES / MARKER.len())
    );
    assert!(refused(&big).contains("byte limit"));
}

#[test]
fn the_binary_reports_input_errors_with_exit_status_2() {
    let missing = cli(&["business-checks", "no-such-request.json"], b"");
    assert_eq!(missing.code, Some(2));
    let doc: Value = serde_json::from_str(&missing.stdout).unwrap();
    assert_eq!(doc["error"]["kind"], "not_found");
    assert_eq!(
        doc["error"]["message"],
        "the request file no-such-request.json does not exist"
    );
    let bad = with_check(json!({"id": MARKER, "check": MARKER}));
    let run = cli(&["business-checks"], bad.to_string().as_bytes());
    assert_eq!(run.code, Some(2));
    assert!(!run.stdout.contains(MARKER) && !run.stderr.contains(MARKER));
    assert!(run
        .stderr
        .starts_with("kumosql: error: checks[0]: \"check\" must be one of"));
    // The command takes no table schema.
    let run = cli(&["business-checks", "-", "--schema", "x.json"], b"{}");
    assert_eq!(run.code, Some(2));
    // And no schema text from a library host.
    let output = kumosql_cli::run_with_schema_text(
        &Request::BusinessChecks {
            request: example_path(),
        },
        false,
        Some("CREATE TABLE t (a INT64)"),
    );
    assert_eq!(output.exit_code, 2);
}

/// The example request on a small shop, run on the in-repo evaluator (a subset of BigQuery):
/// clean data gives zero rows for every check, and one bad row per rule is reported.
#[test]
fn the_example_rules_hold_on_clean_data_and_report_each_broken_rule() {
    use kumosql_prover::eval::{evaluate_sql, Database, Table};
    use kumosql_prover::Value as Sv;

    fn date(text: &str) -> Sv {
        Sv::Date(kumosql_prover::value::parse_date(text).unwrap())
    }
    fn table(columns: &[&str], rows: Vec<Vec<Sv>>) -> Table {
        Table {
            columns: columns.iter().map(|c| (*c).to_owned()).collect(),
            rows,
        }
    }
    fn shop(extra: Option<(&str, Vec<Sv>)>) -> Database {
        let eu = || Sv::Str("EU".into());
        let mut tables = vec![
            (
                "shop.sales.customers",
                table(
                    &["customer_id", "is_current"],
                    vec![
                        vec![Sv::Int(1), Sv::Bool(true)],
                        vec![Sv::Int(1), Sv::Bool(false)],
                        vec![Sv::Int(2), Sv::Bool(true)],
                    ],
                ),
            ),
            (
                "shop.sales.orders",
                table(
                    &["order_id", "customer_id", "region"],
                    vec![
                        vec![Sv::Int(10), Sv::Int(1), eu()],
                        vec![Sv::Int(11), Sv::Int(2), Sv::Str("US".into())],
                    ],
                ),
            ),
            (
                "shop.archive.orders",
                table(&["id", "region_code"], vec![vec![Sv::Int(9), eu()]]),
            ),
            (
                "shop.pricing.product_prices",
                table(
                    &["product_id", "region", "valid_from", "valid_to"],
                    vec![
                        vec![Sv::Int(1), eu(), date("2024-01-01"), date("2024-04-01")],
                        vec![Sv::Int(1), eu(), date("2024-04-01"), Sv::Null],
                    ],
                ),
            ),
            (
                "shop.billing.invoices",
                table(
                    &["invoice_id", "total_amount"],
                    vec![vec![Sv::Int(100), Sv::Int(10)]],
                ),
            ),
            (
                "shop.billing.invoice_lines",
                table(
                    &["invoice_id", "line_amount"],
                    vec![
                        vec![Sv::Int(100), Sv::Int(6)],
                        vec![Sv::Int(100), Sv::Int(4)],
                    ],
                ),
            ),
        ];
        if let Some((name, row)) = extra {
            let (_, t) = tables.iter_mut().find(|(n, _)| *n == name).unwrap();
            t.rows.push(row);
        }
        let mut db = Database::new();
        for (name, t) in tables {
            db.insert(name, t);
        }
        db
    }

    let text = std::fs::read_to_string(example_path()).unwrap();
    let doc = business_checks_json(&text).unwrap();
    let clean = shop(None);
    for check in &doc.report.checks {
        let rows = evaluate_sql(&check.sql, &clean)
            .unwrap_or_else(|e| panic!("{}: {e:?}", check.id))
            .rows;
        assert!(rows.is_empty(), "{}: {rows:?}", check.id);
    }
    let breaks: [(&str, Vec<Sv>, &str); 4] = [
        (
            "shop.sales.customers",
            vec![Sv::Int(2), Sv::Bool(true)],
            "fanout",
        ),
        (
            "shop.archive.orders",
            vec![Sv::Int(11), Sv::Str("US".into())],
            "",
        ),
        (
            "shop.pricing.product_prices",
            vec![
                Sv::Int(1),
                Sv::Str("EU".into()),
                date("2024-03-01"),
                date("2024-03-15"),
            ],
            "overlap",
        ),
        (
            "shop.billing.invoice_lines",
            vec![Sv::Int(100), Sv::Int(1)],
            "total_mismatch",
        ),
    ];
    for (check, (name, row, label)) in doc.report.checks.iter().zip(breaks) {
        let broken = shop(Some((name, row)));
        for other in &doc.report.checks {
            let rows = evaluate_sql(&other.sql, &broken).unwrap().rows;
            assert_eq!(
                rows.is_empty(),
                other.id != check.id,
                "{} with a bad row for {}",
                other.id,
                check.id
            );
            if other.id == check.id && !label.is_empty() {
                let at = other.columns.iter().position(|c| c == "violation").unwrap();
                assert_eq!(rows[0][at], Sv::Str(label.into()), "{}", check.id);
            }
        }
    }
}
