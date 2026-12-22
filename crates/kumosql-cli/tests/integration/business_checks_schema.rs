//! The shipped JSON Schemas of `kumosql business-checks` agree with the parser: the example
//! and documented optional forms are valid, malformed requests are refused by both, and the
//! document validates. Kept apart from `business_checks.rs`, which needs no schema validator.

use super::business_common as common;

use common::*;
use kumosql_cli::{business_checks_json, Command, BUSINESS_CHECKS_REQUEST_SCHEMA};
use serde_json::{json, Value};

fn output_validator() -> jsonschema::Validator {
    let schema: Value = serde_json::from_str(Command::BusinessChecks.json_schema()).unwrap();
    jsonschema::meta::validate(&schema).unwrap();
    jsonschema::validator_for(&schema).unwrap()
}

fn request_validator() -> jsonschema::Validator {
    let schema: Value = serde_json::from_str(BUSINESS_CHECKS_REQUEST_SCHEMA).unwrap();
    jsonschema::meta::validate(&schema).unwrap();
    jsonschema::validator_for(&schema).unwrap()
}

#[test]
fn the_example_document_matches_the_output_schema() {
    let text = std::fs::read_to_string(example_path()).unwrap();
    let doc = business_checks_json(&text).unwrap();
    assert!(output_validator().is_valid(&doc.to_value()));
    let mut bad = doc.to_value();
    bad["executed"] = json!(true);
    assert!(!output_validator().is_valid(&bad));
}

#[test]
fn documented_optional_forms_are_accepted_by_parser_and_schema() {
    let validator = request_validator();
    let mut join = example_check(0);
    join.as_object_mut().unwrap().remove("bounds");
    let mut open_max = example_check(0);
    open_max["bounds"] = json!({"min": 2, "max": null});
    let mut no_max = example_check(0);
    no_max["bounds"] = json!({"min": 1});
    let mut always = example_check(1);
    always["left"]["filter"] = json!({"op": "true"});
    always["matching"] = json!("null_safe");
    let mut nested = example_check(1);
    nested["right"]["filter"] = json!({"op": "and", "operands": [
        {"op": "not", "operand": {"op": "is_null", "term": {"term": "column", "name": "id"}}},
        {"op": "in", "term": {"term": "column", "name": "status"},
         "values": [{"type": "str", "value": "closed"}, {"type": "null"}, {"type": "int", "value": -3}]}
    ]});
    let mut bom = String::from('\u{feff}');
    bom.push_str(&example().to_string());
    assert!(business_checks_json(&bom).is_ok());
    for check in [join, open_max, no_max, always, nested] {
        let request = with_check(check);
        assert!(validator.is_valid(&request), "{request}");
        let doc = business_checks_json(&request.to_string());
        assert!(doc.is_ok(), "{request}: {:?}", doc.err());
    }
    assert!(validator.is_valid(&example()));
}

#[test]
fn malformed_requests_are_refused_by_parser_and_schema() {
    let validator = request_validator();
    let mut cases: Vec<(&str, Value)> = Vec::new();
    let mut v = example();
    v["request"] = json!("kumosql/business-checks-request/v2");
    cases.push(("version", v));
    let mut v = example();
    v.as_object_mut().unwrap().remove("request");
    cases.push(("no version", v));
    let mut v = example();
    v["extra"] = json!(1);
    cases.push(("root field", v));
    cases.push((
        "no checks",
        json!({"request": "kumosql/business-checks-request/v1", "checks": []}),
    ));
    let mut v = example_check(0);
    v["check"] = json!(MARKER);
    cases.push(("kind", with_check(v)));
    let mut v = example_check(0);
    v.as_object_mut().unwrap().remove("id");
    cases.push(("no id", with_check(v)));
    let mut v = example_check(0);
    v["id"] = json!("a\nb");
    cases.push(("id control", with_check(v)));
    let mut v = example_check(0);
    v.as_object_mut().unwrap().remove("matching");
    cases.push(("matching required", with_check(v)));
    let mut v = example_check(0);
    v[MARKER] = json!(true);
    cases.push(("unknown field", with_check(v)));
    let mut v = example_check(0);
    v["child"]["filter"] = json!({"op": "true", MARKER: 1});
    cases.push(("unknown predicate field", with_check(v)));
    let mut v = example_check(0);
    v["parent"]["filter"]["left"] = json!(["column", MARKER]);
    cases.push(("positional term", with_check(v)));
    let mut v = example_check(0);
    v["bounds"] = json!([1, 1]);
    cases.push(("positional bounds", with_check(v)));
    let mut v = example_check(1);
    v["left"] = json!(["shop.sales.orders", ["region", "order_id"]]);
    cases.push(("positional side", with_check(v)));
    let mut v = example_check(3);
    v["headers"] = json!([MARKER, ["invoice_id"], "total_amount"]);
    cases.push(("positional amount source", with_check(v)));
    let mut v = example_check(3);
    v["tolerance"] = json!(0.01);
    cases.push(("numeric tolerance", with_check(v)));
    let mut v = example_check(3);
    v["tolerance"] = json!(format!("-1 {MARKER}"));
    cases.push(("bad tolerance", with_check(v)));
    let mut v = example_check(2);
    v.as_object_mut().unwrap().remove("null_end");
    cases.push(("null convention required", with_check(v)));
    let mut v = example_check(2);
    v["null_start"] = json!(MARKER);
    cases.push(("null convention value", with_check(v)));
    let mut v = example_check(0);
    v["parent"]["filter"]["right"]["value"] = json!({"type": "int", "value": MARKER});
    cases.push(("literal type", with_check(v)));
    for (name, request) in cases {
        assert!(!validator.is_valid(&request), "schema accepts {name}");
        let message = refused(&request.to_string());
        let whole_request = ["version", "no version", "root field", "no checks"];
        assert_eq!(
            message.starts_with("checks[0]: "),
            !whole_request.contains(&name),
            "{name}: {message}"
        );
    }
}

#[test]
fn the_calendar_example_matches_both_schemas() {
    let path = root().join("docs/examples/calendar-checks-request.json");
    let text = std::fs::read_to_string(path).unwrap();
    let request: Value = serde_json::from_str(&text).unwrap();
    assert!(request_validator().is_valid(&request));
    let doc = business_checks_json(&text).unwrap();
    let value = doc.to_value();
    assert!(output_validator().is_valid(&value), "{value}");
    for check in value["checks"].as_array().unwrap() {
        assert!(check["assertion"]["source"]
            .as_str()
            .unwrap()
            .starts_with("config {\n  type: \"assertion\""));
        // the weeks each fiscal year has, for the reader of the start dates to compare
        let years = &check["fiscal_years"];
        if check["id"] == "weekly_sales_fiscal_weeks_are_continuous" {
            let weeks: Vec<&Value> = years
                .as_array()
                .unwrap()
                .iter()
                .map(|y| &y["weeks"])
                .collect();
            assert_eq!(weeks, [52, 53, 52]);
            assert_eq!(years[0]["start"], "2023-01-30");
        } else {
            assert!(years.is_null(), "{check}");
        }
    }
}
