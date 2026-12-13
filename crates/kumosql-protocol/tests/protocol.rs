#[cfg(feature = "native")]
#[test]
fn fix_accepts_inline_schema_only() {
    let request = serde_json::json!({"version":1,"operation":{"op":"fix","sql":"SELECT * FROM t","rules":["AM04"],"schema_text":"CREATE TABLE t (id INT64)"}});
    let out = dispatch(request.to_string().as_bytes());
    assert_eq!(out["report"]["applied"], serde_json::json!(["AM04"]));
    let mut bad = request;
    bad["operation"]["schema"] = "private_marker".into();
    assert_eq!(
        dispatch(bad.to_string().as_bytes())["code"],
        "invalid_request"
    );
}

use kumosql_protocol::{capabilities, dispatch, MAX_REQUEST_BYTES};
use serde_json::{json, Value};

#[test]
fn corpus() {
    let cases: Vec<Value> = serde_json::from_str(include_str!("corpus.json")).unwrap();
    for case in cases {
        let input = &case["input"];
        let response = dispatch(&serde_json::to_vec(input).unwrap());
        let op = input["operation"]["op"].as_str().unwrap();
        if !capabilities().contains(&op) {
            assert_eq!(response["code"], "unsupported");
        } else if case["expect"] == "ok" {
            assert!(
                response["status"] == "ok" || response["status"] == "partial",
                "{op}: {response}"
            );
            if op == "prove" {
                assert!(response["report"]["admission"].is_object());
                if input["operation"]["left"].as_str().unwrap().contains("NOT") {
                    assert_eq!(response["report"]["status"], "unknown");
                }
            }
        } else {
            assert_eq!(response["code"], case["expect"]);
        }
        assert!(!response.to_string().contains("private_marker"));
    }
}

#[test]
fn strict_requests() {
    for (text, code) in [
        (
            r#"{"version":2,"operation":{"op":"format","sql":"private_marker"}}"#,
            "unsupported_version",
        ),
        (
            r#"{"version":1,"operation":{"op":"format","sql":"x","path":"private_marker"}}"#,
            "invalid_request",
        ),
        (
            r#"{"version":1,"operation":{"op":"capabilities"},"path":"private_marker"}"#,
            "invalid_request",
        ),
        (
            r#"{"version":1,"version":1,"operation":{"op":"capabilities"}}"#,
            "invalid_request",
        ),
        (
            r#"{"version":1,"operation":{"op":"capabilities","path":"private_marker"}}"#,
            "invalid_request",
        ),
        ("private_marker", "invalid_request"),
    ] {
        assert_eq!(
            dispatch(text.as_bytes()),
            json!({"version":1,"status":"error","code":code})
        );
    }
    assert_eq!(dispatch(&[255])["code"], "invalid_request");
    assert_eq!(
        dispatch(&vec![0; MAX_REQUEST_BYTES + 1]),
        kumosql_protocol::too_large()
    );
    assert_eq!(kumosql_protocol::too_large()["code"], "too_large");
}

#[test]
fn cancelled_requests_never_return_edits() {
    use std::cell::Cell;
    let input = br#"{"version":1,"operation":{"op":"format","sql":"select 1"}}"#;
    let calls = Cell::new(0);
    for stop in [0, 1] {
        calls.set(0);
        let response = kumosql_protocol::dispatch_until(input, || {
            let n = calls.get();
            calls.set(n + 1);
            n >= stop
        });
        assert_eq!(
            response,
            json!({"version":1,"status":"error","code":"cancelled"})
        );
    }
    assert_eq!(dispatch(input)["status"], "ok");
}

#[cfg(feature = "native")]
#[test]
fn unresolved_star_is_partial() {
    let resp = dispatch(
        br#"{"version":1,"operation":{"op":"lineage","sql":"SELECT * FROM missing_table"}}"#,
    );
    assert_eq!(resp["status"], "partial", "{resp}");
}
