//! `rewrite` with the inputs an `unknown_reason` asks for (a schema, table facts, a contract
//! manifest) and with per-rule verification: a rule that cannot be proven is skipped and the proven
//! ones are kept. Nothing runs SQL.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::{run, run_with_schema_text, JsonInput, Request};
use serde_json::{json, Value};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// A scratch folder under the system temp folder; removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("kumosql_rewrite_{}_{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn write(&self, name: &str, value: &Value) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, serde_json::to_string(value).unwrap()).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Default, Clone)]
struct Inputs {
    schema: Option<PathBuf>,
    facts: Option<JsonInput>,
    contracts: Option<PathBuf>,
}

fn request(sql: &str, rules: &[&str], inputs: &Inputs) -> Request {
    Request::Rewrite {
        sql: sql.into(),
        rules: rules.iter().map(|r| r.to_string()).collect(),
        schema: inputs.schema.clone(),
        facts: inputs.facts.clone(),
        contracts: inputs.contracts.clone(),
        admit: Default::default(),
        same_tie_breaking: false,
        congruence: false,
    }
}

fn rewrite(sql: &str, rules: &[&str], inputs: &Inputs) -> Value {
    let output = run(&request(sql, rules, inputs), false);
    assert_eq!(output.exit_code, 0, "{}", output.stdout);
    serde_json::from_str(&output.stdout).unwrap()
}

fn error(request: &Request) -> Value {
    let output = run(request, false);
    assert_ne!(output.exit_code, 0, "{}", output.stdout);
    serde_json::from_str(&output.stdout).unwrap()
}

fn names(list: &Value) -> Vec<&str> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap_or_else(|| v["rule"].as_str().unwrap()))
        .collect()
}

/// The LIMIT picks among ties unless `x` is unique, so inlining the CTE needs the key.
const LIMITED: &str = "WITH a AS (SELECT id, x FROM t ORDER BY x LIMIT 5) SELECT a.id FROM a";
const INLINE: &[&str] = &["inline_single_use_ctes"];

fn schema_file(scratch: &Scratch) -> PathBuf {
    scratch.write(
        "schema.json",
        &json!({"t": {"fields": [
            {"name": "id", "type": "INT64"},
            {"name": "x", "type": "INT64"}
        ]}}),
    )
}

fn facts_text() -> JsonInput {
    JsonInput::Text(json!({"t": {"unique_keys": [["x"]], "not_null": ["x"]}}).to_string())
}

fn contracts_file(scratch: &Scratch) -> PathBuf {
    scratch.write(
        "contracts.json",
        &json!({"schema": "kumosql/contracts/v1", "contracts": [{
            "id": "x_unique",
            "fact": {"kind": "unique", "relation": "t", "columns": ["x"]}
        }]}),
    )
}

#[test]
fn without_inputs_the_key_dependent_rule_is_skipped_with_a_typed_reason() {
    let doc = rewrite(LIMITED, INLINE, &Inputs::default());
    assert_eq!(doc["sql"], LIMITED);
    assert_eq!(doc["changed"], false);
    assert_eq!(doc["status"], "unproven");
    assert_eq!(doc["applied_rules"], json!([]));
    assert_eq!(names(&doc["skipped_rules"]), ["inline_single_use_ctes"]);
    let skipped = &doc["skipped_rules"][0];
    assert_eq!(skipped["status"], "unproven");
    assert_eq!(skipped["pass"], 1);
    assert_eq!(skipped["unknown_reason"]["code"], "nondeterministic");
    assert_eq!(
        skipped["unknown_reason"]["resolution"]["kind"],
        "declaration"
    );
    assert_eq!(doc["unknown_reason"]["code"], "nondeterministic");
}

#[test]
fn a_schema_alone_does_not_authorize_a_key() {
    let scratch = Scratch::new();
    let inputs = Inputs {
        schema: Some(schema_file(&scratch)),
        ..Default::default()
    };
    let doc = rewrite(LIMITED, INLINE, &inputs);
    assert_eq!(doc["sql"], LIMITED);
    assert_eq!(doc["skipped_rules"][0]["rule"], "inline_single_use_ctes");
}

#[test]
fn facts_enable_the_key_dependent_rule() {
    let scratch = Scratch::new();
    let inputs = Inputs {
        schema: Some(schema_file(&scratch)),
        facts: Some(facts_text()),
        ..Default::default()
    };
    let doc = rewrite(LIMITED, INLINE, &inputs);
    assert_eq!(doc["status"], "proven", "{doc}");
    assert_eq!(doc["changed"], true);
    assert_eq!(doc["applied_rules"], json!(["inline_single_use_ctes"]));
    assert_eq!(doc["skipped_rules"], json!([]));
    assert!(!doc["sql"].as_str().unwrap().contains("WITH"));
    // the premise the result rests on is reported
    let assumptions = doc["assumptions"].to_string();
    assert!(assumptions.contains("(x) is unique in t"), "{assumptions}");

    // a facts file reads the same as inline text
    let file = scratch.write(
        "facts.json",
        &json!({"t": {"unique_keys": [["x"]], "not_null": ["x"]}}),
    );
    let from_file = Inputs {
        facts: Some(JsonInput::File(file)),
        ..inputs
    };
    assert_eq!(rewrite(LIMITED, INLINE, &from_file), doc);
}

#[test]
fn contracts_enable_the_key_dependent_rule() {
    let scratch = Scratch::new();
    let inputs = Inputs {
        schema: Some(schema_file(&scratch)),
        contracts: Some(contracts_file(&scratch)),
        ..Default::default()
    };
    let doc = rewrite(LIMITED, INLINE, &inputs);
    assert_eq!(doc["status"], "proven", "{doc}");
    assert_eq!(doc["applied_rules"], json!(["inline_single_use_ctes"]));
    assert!(doc["assumptions"].to_string().contains("unique"), "{doc}");
}

#[test]
fn a_schema_is_read_from_a_file_or_from_text_but_not_both() {
    let scratch = Scratch::new();
    let path = schema_file(&scratch);
    let text = std::fs::read_to_string(&path).unwrap();
    let sql = "SELECT * FROM t WHERE 1 = 1";
    let rules = ["remove_trivial_predicates"];

    let plain = rewrite(sql, &rules, &Inputs::default());
    assert_eq!(plain["applied_rules"], json!(["remove_trivial_predicates"]));
    assert!(!plain["assumptions"]
        .to_string()
        .contains("declared columns"));

    // the schema reaches the prover: the star is read as exactly the declared columns
    let from_file = rewrite(
        sql,
        &rules,
        &Inputs {
            schema: Some(path.clone()),
            ..Default::default()
        },
    );
    assert_eq!(from_file["status"], "proven");
    assert!(
        from_file["assumptions"]
            .to_string()
            .contains("exactly its declared columns"),
        "{from_file}"
    );

    let output = run_with_schema_text(
        &request(sql, &rules, &Inputs::default()),
        false,
        Some(&text),
    );
    assert_eq!(output.exit_code, 0, "{}", output.stdout);
    let from_text: Value = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(from_text, from_file);

    let both = run_with_schema_text(
        &request(
            sql,
            &rules,
            &Inputs {
                schema: Some(path),
                ..Default::default()
            },
        ),
        false,
        Some(&text),
    );
    assert_ne!(both.exit_code, 0);
    let doc: Value = serde_json::from_str(&both.stdout).unwrap();
    assert_eq!(doc["schema"], "kumosql/error/v1");
}

#[test]
fn bad_inputs_are_errors_that_do_not_quote_them() {
    let scratch = Scratch::new();
    let bad_schema = scratch.0.join("bad.json");
    std::fs::write(&bad_schema, "not a schema hunter2").unwrap();
    let doc = error(&request(
        LIMITED,
        INLINE,
        &Inputs {
            schema: Some(bad_schema),
            ..Default::default()
        },
    ));
    assert_eq!(doc["schema"], "kumosql/error/v1");
    assert!(!doc.to_string().contains("hunter2"), "{doc}");

    let doc = error(&request(
        LIMITED,
        INLINE,
        &Inputs {
            facts: Some(JsonInput::Text(
                "{\"t\": 7, \"secret\": \"hunter2\"}".into(),
            )),
            ..Default::default()
        },
    ));
    assert_eq!(doc["schema"], "kumosql/error/v1");
    assert!(!doc.to_string().contains("hunter2"), "{doc}");

    let bad_contracts = scratch.write("contracts.json", &json!({"nope": true}));
    let doc = error(&request(
        LIMITED,
        INLINE,
        &Inputs {
            contracts: Some(bad_contracts),
            ..Default::default()
        },
    ));
    assert_eq!(doc["schema"], "kumosql/error/v1");

    let doc = error(&request(LIMITED, &["no_such_rule"], &Inputs::default()));
    assert_eq!(doc["schema"], "kumosql/error/v1");
}

/// The LIMIT in the CTE picks among ties, so the rules that edit the query cannot be proven without
/// the key; a layout change is proven on its own and is kept.
const MIXED: &str =
    "WITH a AS (SELECT id, x FROM t WHERE 1 = 1 ORDER BY x LIMIT 5) SELECT a.id FROM a";
const MIXED_RULES: &[&str] = &[
    "remove_trivial_predicates",
    "inline_single_use_ctes",
    "format_sql",
];

#[test]
fn an_unprovable_rule_is_listed_and_the_proven_rules_are_kept() {
    let doc = rewrite(MIXED, MIXED_RULES, &Inputs::default());
    assert_eq!(doc["status"], "proven", "{doc}");
    assert_eq!(doc["changed"], true);
    assert_eq!(doc["applied_rules"], json!(["format_sql"]));
    assert_eq!(
        names(&doc["skipped_rules"]),
        ["remove_trivial_predicates", "inline_single_use_ctes"]
    );
    for skipped in doc["skipped_rules"].as_array().unwrap() {
        assert_eq!(skipped["status"], "unproven");
        assert_eq!(skipped["unknown_reason"]["code"], "nondeterministic");
    }
    // the kept step is the layout change only: the skipped rules left no trace
    let sql = doc["sql"].as_str().unwrap();
    assert!(sql.contains("1 = 1") && sql.contains("WITH a AS"), "{sql}");
    assert!(sql.contains('\n'), "{sql}");
    // the requested rules are echoed unchanged
    assert_eq!(doc["rules"], json!(MIXED_RULES));
    // no `unknown_reason` at the top: the output is proven
    assert!(doc.get("unknown_reason").is_none(), "{doc}");
}

#[test]
fn the_output_is_deterministic_and_never_quotes_the_query() {
    let sql = "WITH a AS (SELECT id, x FROM t WHERE note <> 'hunter2-secret' AND 1 = 1 \
        ORDER BY x LIMIT 5) SELECT a.id FROM a";
    let first = rewrite(sql, MIXED_RULES, &Inputs::default());
    let second = rewrite(sql, MIXED_RULES, &Inputs::default());
    assert_eq!(first, second);
    for key in [
        "skipped_rules",
        "applied_rules",
        "unknown_reason",
        "assumptions",
    ] {
        let text = first.get(key).map(Value::to_string).unwrap_or_default();
        assert!(!text.contains("hunter2"), "{key}: {text}");
    }
    assert!(
        !first["skipped_rules"].to_string().contains("SELECT"),
        "{first}"
    );
}

#[test]
fn the_canonical_order_lists_each_skipped_rule_once() {
    let doc = rewrite(MIXED, &[], &Inputs::default());
    let skipped = names(&doc["skipped_rules"]);
    let mut unique = skipped.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(skipped.len(), unique.len(), "{skipped:?}");
    assert!(skipped.contains(&"inline_single_use_ctes"), "{skipped:?}");
    assert_eq!(doc["applied_rules"], json!(["format_sql"]));
}

#[test]
fn the_key_turns_every_skipped_rule_into_an_applied_one() {
    let scratch = Scratch::new();
    let doc = rewrite(
        MIXED,
        MIXED_RULES,
        &Inputs {
            schema: Some(schema_file(&scratch)),
            facts: Some(facts_text()),
            ..Default::default()
        },
    );
    assert_eq!(doc["status"], "proven", "{doc}");
    assert_eq!(doc["skipped_rules"], json!([]));
    assert_eq!(
        doc["applied_rules"],
        json!([
            "remove_trivial_predicates",
            "inline_single_use_ctes",
            "format_sql"
        ])
    );
    let sql = doc["sql"].as_str().unwrap();
    assert!(!sql.contains("1 = 1") && !sql.contains("WITH"), "{sql}");
}

#[test]
fn the_document_matches_its_schema() {
    // required members the output always carries
    let scratch = Scratch::new();
    let doc = rewrite(
        LIMITED,
        INLINE,
        &Inputs {
            schema: Some(schema_file(&scratch)),
            facts: Some(facts_text()),
            ..Default::default()
        },
    );
    let schema: Value =
        serde_json::from_str(kumosql_api::json_schema(kumosql_api::Command::Rewrite)).unwrap();
    for key in schema["required"].as_array().unwrap() {
        assert!(doc.get(key.as_str().unwrap()).is_some(), "{key} in {doc}");
    }
    let allowed = schema["properties"].as_object().unwrap();
    for key in doc.as_object().unwrap().keys() {
        assert!(allowed.contains_key(key), "{key} is not in the schema");
    }
    assert!(Path::new(env!("CARGO_MANIFEST_DIR")).exists());
}
