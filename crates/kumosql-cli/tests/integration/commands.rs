//! Runs the real `kumosql` binary on the fixtures and checks every document against its JSON
//! Schema, the envelope, determinism, exit codes and `--pretty`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

#[path = "../lineage/mod.rs"]
mod lineage;
#[path = "../proofs/mod.rs"]
mod proofs;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

#[path = "../commands/local.rs"]
mod local;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
}

fn fixture(name: &str) -> String {
    fixtures().join(name).to_string_lossy().into_owned()
}

struct Run {
    stdout: String,
    stderr: String,
    code: i32,
}

fn kumosql<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> Run {
    with_stdin(args, b"")
}

fn with_stdin<S: AsRef<std::ffi::OsStr>>(args: &[S], input: &[u8]) -> Run {
    let mut child = Command::new(BIN)
        .args(args)
        .env_remove("RUST_BACKTRACE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the kumosql binary runs");
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    Run {
        stdout: String::from_utf8(out.stdout).expect("stdout is UTF-8"),
        stderr: String::from_utf8(out.stderr).expect("stderr is UTF-8"),
        code: out.status.code().expect("exited"),
    }
}

/// The JSON Schema of `command`, as `kumosql schema` prints it.
fn schema_of(command: &str) -> Value {
    let run = kumosql(&["schema", command]);
    assert_eq!(run.code, 0, "kumosql schema {command}: {}", run.stderr);
    serde_json::from_str(&run.stdout).expect("the schema is JSON")
}

/// Parse a document, check it against its schema and the envelope, and return it.
fn checked(run: &Run, command: &str) -> Value {
    let doc: Value = serde_json::from_str(&run.stdout)
        .unwrap_or_else(|e| panic!("not JSON ({e}): {}", run.stdout));
    let schema = schema_of(command);
    jsonschema::meta::validate(&schema).expect("a valid draft 2020-12 schema");
    let validator = jsonschema::validator_for(&schema).expect("the schema compiles");
    let errors: Vec<String> = validator
        .iter_errors(&doc)
        .map(|e| format!("{} at {}", e, e.instance_path()))
        .collect();
    assert!(
        errors.is_empty(),
        "{command} document does not match its schema:\n{}\n{}",
        errors.join("\n"),
        run.stdout
    );
    // Envelope keys come first, in this order, compact or indented.
    let version = env!("CARGO_PKG_VERSION");
    let head = if run.stdout.starts_with("{\n") {
        format!(
            "{{\n  \"schema\": \"kumosql/{command}/v1\",\n  \"kumosql_version\": \"{version}\",\n"
        )
    } else {
        format!("{{\"schema\":\"kumosql/{command}/v1\",\"kumosql_version\":\"{version}\",")
    };
    assert!(run.stdout.starts_with(&head), "{}", run.stdout);
    doc
}

fn ok(run: &Run) {
    assert_eq!(
        run.code, 0,
        "stderr: {}\nstdout: {}",
        run.stderr, run.stdout
    );
    assert!(run.stderr.is_empty(), "stderr: {}", run.stderr);
    assert!(run.stdout.ends_with('\n'));
    assert!(!run.stdout.contains('\r'));
    assert!(
        !run.stdout
            .contains(&fixtures().to_string_lossy().into_owned())
            && !run
                .stdout
                .contains(&fixtures().to_string_lossy().replace('\\', "/")),
        "a document holds an absolute path: {}",
        run.stdout
    );
}

fn compact(run: &Run) {
    ok(run);
    assert_eq!(
        run.stdout.matches('\n').count(),
        1,
        "one line expected: {}",
        run.stdout
    );
}

fn input_error(run: &Run, kind: &str) -> Value {
    assert_eq!(run.code, 2, "stdout: {}", run.stdout);
    let doc = checked(run, "error");
    assert_eq!(doc["error"]["kind"], kind, "{}", run.stdout);
    let stderr = run.stderr.trim_end();
    assert!(
        stderr.starts_with("kumosql: error: ") && !stderr.contains('\n'),
        "one stderr line expected: {:?}",
        run.stderr
    );
    doc
}

// ------------------------------------------------------------------------------ commands

const MODEL: &str =
    "config { type: 'view' }\nselect id from ${ref('items')} where 1 = 1 and id > 2";
const TIED: &str = "SELECT id, ROW_NUMBER() OVER (ORDER BY score) AS rn FROM items";

#[test]
fn standalone_sql_and_sqlx() {
    let fixed = kumosql(&[
        "fix",
        "SELECT a.x FROM a JOIN b ON b.id = a.id",
        "--rule",
        "AM05,ST09",
    ]);
    ok(&fixed);
    let doc = checked(&fixed, "fix");
    assert_eq!(doc["sql"], "SELECT a.x FROM a INNER JOIN b ON a.id = b.id");
    assert_eq!(doc["applied"], serde_json::json!(["ST09", "AM05"]));
    let formatted = with_stdin(&["format", "--pretty", "--offline"], MODEL.as_bytes());
    ok(&formatted);
    let doc = checked(&formatted, "format");
    let sql = doc["sql"].as_str().unwrap();
    assert!(sql.starts_with("config { type: 'view' }\nSELECT"));
    assert!(sql.contains("${ref('items')}"));
    assert_eq!(
        checked(&kumosql(&["format", sql]), "format")["changed"],
        false
    );

    let rewritten = kumosql(&["rewrite", MODEL, "--rule", "remove_trivial_predicates"]);
    compact(&rewritten);
    let doc = checked(&rewritten, "rewrite");
    assert_eq!(doc["status"], "proven");
    assert!(doc["sql"].as_str().unwrap().contains("${ref('items')}"));
    assert!(!doc["sql"].as_str().unwrap().contains("1 = 1"));

    let doc = checked(
        &kumosql(&["check", "SELECT id FROM items WHERE id NOT IN (1, NULL)"]),
        "check",
    );
    assert!(doc["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["check"] == "not_in_null"));
    let doc = checked(&kumosql(&["lineage", MODEL]), "lineage");
    assert_eq!(doc["tables"], serde_json::json!(["items"]));
    assert_eq!(doc["columns"][0]["sources"][0]["column"], "id");
    assert_eq!(doc["conditions"][0]["table"], "items");
    let star = checked(&kumosql(&["lineage", "SELECT * FROM items"]), "lineage");
    assert!(star["opaque"].is_string());
}

#[test]
fn inline_and_stdin_match_for_every_query_command() {
    for name in ["format", "rewrite", "check", "lineage"] {
        let inline = kumosql(&[name, MODEL]);
        compact(&inline);
        checked(&inline, name);
        assert_eq!(
            inline.stdout,
            with_stdin(&[name, "-"], MODEL.as_bytes()).stdout
        );
    }
    for name in ["prove", "query-containment"] {
        let other = "SELECT id FROM items WHERE id > 2";
        let inline = kumosql(&[name, MODEL, other]);
        compact(&inline);
        let doc = checked(&inline, name);
        assert_eq!(
            doc["status"],
            if name == "prove" {
                "proven"
            } else {
                "contained"
            }
        );
        assert_eq!(
            inline.stdout,
            with_stdin(&[name, "-", other], MODEL.as_bytes()).stdout
        );
        assert_eq!(
            inline.stdout,
            with_stdin(&[name, MODEL, "-"], other.as_bytes()).stdout
        );
        input_error(&kumosql(&[name, "-", "-"]), "bad_arguments");
    }
}

#[test]
pub(crate) fn query_comparisons_keep_direction_multiplicity_and_tie_assumptions() {
    let cmd = "query-containment";
    let all = "SELECT id FROM items";
    let distinct = "SELECT DISTINCT id FROM items";
    let bag = checked(&kumosql(&[cmd, all, distinct]), cmd);
    assert_eq!(bag["semantics"], "bag");
    assert_eq!(bag["status"], "not_contained");
    let filtered = "SELECT id FROM items WHERE id > 2";
    assert_eq!(
        checked(&kumosql(&[cmd, filtered, all]), cmd)["status"],
        "contained"
    );
    assert_eq!(
        checked(&kumosql(&[cmd, all, filtered]), cmd)["status"],
        "not_contained"
    );
    let set = checked(&kumosql(&[cmd, all, distinct, "--set"]), cmd);
    assert_eq!(set["semantics"], "set");
    assert_eq!(set["status"], "contained");
    // Identical text is proven by reflexivity, but a tie-dependent query is never admitted on it.
    let identical = checked(&kumosql(&["prove", TIED, TIED]), "prove");
    assert_eq!(identical["status"], "proven");
    assert_eq!(identical["admission"]["permitted"], false);
    // `prove` reads a layout-only copy (trailing space) as the same query, on the same terms.
    let spaced = format!("{TIED} ");
    let layout = checked(&kumosql(&["prove", TIED, &spaced]), "prove");
    assert_eq!(layout["status"], "proven");
    assert_eq!(layout["admission"]["permitted"], false);
    assert_eq!(
        checked(&kumosql(&[cmd, TIED, &spaced]), cmd)["status"],
        "unknown"
    );
    // A respelled copy (no `AS`) is another text, so the tie stays unproven.
    let respelled = TIED.replacen(" AS rn", " rn", 1);
    assert_ne!(respelled, TIED);
    for (name, expected) in [("prove", "proven"), (cmd, "contained")] {
        assert_eq!(
            checked(&kumosql(&[name, TIED, &respelled]), name)["status"],
            "unknown"
        );
        let doc = checked(&kumosql(&[name, TIED, TIED, "--same-tie-breaking"]), name);
        assert_eq!(doc["status"], expected);
        assert!(doc["assumptions"].as_array().unwrap().iter().any(|a| {
            let a = a.as_str().unwrap();
            a.contains("same way") && a.contains("window")
        }));
    }
}

#[test]
fn query_errors_never_echo_sql() {
    let bad = "SELECT 'synthetic_private_marker";
    for args in [
        vec!["check", bad],
        vec!["prove", bad, "SELECT 1"],
        vec!["lineage", bad],
        vec!["format", bad],
        vec!["query-containment", "SELECT 1", bad],
        vec!["rewrite", bad],
    ] {
        let result = kumosql(&args);
        input_error(&result, "bad_input");
        assert!(!result.stdout.contains("synthetic_private_marker"));
        assert!(!result.stderr.contains("synthetic_private_marker"));
    }
    let extra = kumosql(&["format", "SELECT 1", bad]);
    input_error(&extra, "bad_arguments");
    assert!(!extra.stdout.contains("synthetic_private_marker"));
    assert!(!extra.stderr.contains("synthetic_private_marker"));
    input_error(
        &kumosql(&["rewrite", "SELECT 1", "--rule", "no_such_rule"]),
        "bad_arguments",
    );
    input_error(
        &kumosql(&["lineage", "SELECT * FROM ${ref(variable)}"]),
        "bad_input",
    );
    input_error(&with_stdin(&["check", "-"], &[0xff]), "not_readable");
    input_error(&kumosql(&["format", "-"]), "bad_input");
}

#[test]
fn actions_lists_every_action_and_what_was_not_read() {
    let run = kumosql(&["actions", &fixture("dataform")]);
    compact(&run);
    let doc = checked(&run, "actions");
    let names: Vec<&str> = doc["actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["orphans", "summary", "orders", "regions", "stg_orders"]
    );
    let summary = &doc["actions"][1];
    assert_eq!(summary["type"], "table");
    assert_eq!(summary["file"], "definitions/marts/summary.sqlx");
    assert_eq!(summary["assertions"]["unique_key"][0][0], "region_name");
    assert_eq!(doc["actions"][0]["unresolved_refs"][0], "missing_table");
    // The broken file is listed, and the exit status is still 0.
    let unknown = doc["unknown"].as_array().unwrap();
    assert!(unknown
        .iter()
        .any(|u| u["file"] == "definitions/broken.sqlx" && u["code"] == "sqlx_parse_error"));
}

#[test]
fn malloy_lists_sources_with_imports_followed() {
    let run = kumosql(&["malloy", &fixture("malloy")]);
    compact(&run);
    let doc = checked(&run, "malloy");
    assert_eq!(
        doc["files"],
        serde_json::json!(["dangling.malloy", "orders.malloy", "shared/base.malloy"])
    );
    let orders = doc["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "orders")
        .unwrap();
    assert_eq!(orders["joins"][0]["target_file"], "shared/base.malloy");
    let recent = doc["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "recent")
        .unwrap();
    assert_eq!(recent["sql_columns"], serde_json::json!(["id", "total"]));
    assert_eq!(doc["unknown"][0]["file"], "dangling.malloy");
}

#[test]
fn malloy_resolve_follows_joins_and_records() {
    let run = kumosql(&[
        "malloy",
        "resolve",
        &fixture("malloy"),
        "orders",
        "regions.region_label",
        "customer.address.city",
        "customer.zip",
        "nope.x",
        "--schema",
        &fixture("schema.json"),
    ]);
    compact(&run);
    let doc = checked(&run, "malloy-resolve");
    let statuses: Vec<(&str, &str)> = doc["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["path"].as_str().unwrap(), r["status"].as_str().unwrap()))
        .collect();
    assert_eq!(
        statuses,
        [
            ("regions.region_label", "ok"),
            ("customer.address.city", "ok"),
            ("customer.zip", "missing"),
            ("nope.x", "missing"),
        ]
    );
    assert_eq!(doc["results"][2]["reason"], "no_such_field");
    assert_eq!(doc["unknown"][0]["file"], "dangling.malloy");

    // Without the schema the record path cannot be confirmed.
    let run = kumosql(&[
        "malloy",
        "resolve",
        &fixture("malloy"),
        "orders",
        "customer.address.city",
    ]);
    compact(&run);
    let doc = checked(&run, "malloy-resolve");
    assert_ne!(doc["results"][0]["status"], "ok");
}

#[test]
fn transforms_summarises_tables() {
    let run = kumosql(&[
        "transforms",
        &fixture("dataform"),
        "--schema",
        &fixture("schema.json"),
    ]);
    compact(&run);
    let doc = checked(&run, "transforms");
    let tables = doc["tables"].as_array().unwrap();
    let stg = tables.iter().find(|t| t["name"] == "stg_orders").unwrap();
    assert_eq!(stg["reshape_only"], true);
    assert_eq!(stg["columns"][0]["class"], "rename");
    assert_eq!(stg["columns"][1]["class"], "cast");
    let summary = tables.iter().find(|t| t["name"] == "summary").unwrap();
    assert_eq!(summary["reshape_only"], false);
    assert_eq!(doc["unread"][0]["file"], "definitions/broken.sqlx");

    let run = kumosql(&["transforms", &fixture("dataform"), "--table", "nope"]);
    compact(&run);
    let doc = checked(&run, "transforms");
    assert_eq!(doc["tables"], serde_json::json!([]));
    assert_eq!(doc["unknown"][0]["reason"], "not_found");
}

#[test]
fn deeply_nested_sql_prints_a_document_instead_of_overflowing_the_stack() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("deep_expression_project");
    let definitions = dir.join("definitions");
    std::fs::create_dir_all(&definitions).unwrap();
    std::fs::write(
        dir.join("workflow_settings.yaml"),
        "defaultProject: p\ndefaultDataset: d\n",
    )
    .unwrap();
    std::fs::write(
        definitions.join("t.sqlx"),
        "config { type: \"declaration\", name: \"t\" }\n",
    )
    .unwrap();
    let sum = vec!["a"; 1500].join(" + ");
    std::fs::write(
        definitions.join("m.sqlx"),
        format!("config {{ type: \"table\" }}\nSELECT {sum} AS x FROM ${{ref(\"t\")}}\n"),
    )
    .unwrap();
    let run = kumosql(&["transforms", &dir.to_string_lossy()]);
    compact(&run);
    checked(&run, "transforms");
}

#[test]
fn serve_checks_runs_against_a_project_target() {
    let serve = |schema: &str| {
        let run = kumosql(&[
            "serve",
            &fixture("serve/runs.malloy"),
            "--target",
            "summary",
            "--project",
            &fixture("dataform"),
            "--schema",
            schema,
            "--equivalence",
        ]);
        compact(&run);
        let doc = checked(&run, "serve");
        assert_eq!(doc["target_model"], "proj.core.summary");
        assert_eq!(doc["runs"][0]["status"], "compiled");
        assert_eq!(doc["columns"]["missing_in_runs"], serde_json::json!([]));
        assert_eq!(doc["unread"][0]["file"], "definitions/broken.sqlx");
        doc
    };

    let doc = serve(&fixture("schema.json"));
    assert_eq!(doc["equivalence"]["status"], "proved");
    assert_eq!(doc["equivalence"]["columns"], Value::Null);
    assert!(doc["equivalence"]["check_sql"]
        .as_str()
        .unwrap()
        .contains("FULL OUTER JOIN"));
    let prover = &doc["equivalence"]["stacked"]["prover"];
    assert_eq!(prover["status"], "proved");
    assert!(prover["assumptions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a.as_str().unwrap().contains("aggregation order")));

    // Keep both the input amount and the declared target revenue exact.
    let mut schema: Value = serde_json::from_str(include_str!("../fixtures/schema.json")).unwrap();
    for (table, name) in [
        ("proj.raw.orders", "amount"),
        ("proj.core.summary", "revenue"),
    ] {
        let field = schema[table]["fields"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|field| field["name"] == name)
            .unwrap();
        assert_eq!(field["type"], "FLOAT64");
        field["type"] = "NUMERIC".into();
    }
    let exact = Path::new(env!("CARGO_TARGET_TMPDIR")).join("serve_numeric.json");
    std::fs::write(&exact, schema.to_string()).unwrap();
    let doc = serve(&exact.to_string_lossy());
    assert_eq!(doc["equivalence"]["status"], "proved");

    // A target known only from the schema; no project, no equivalence.
    let run = kumosql(&[
        "serve",
        &fixture("serve/runs.malloy"),
        "--target",
        "proj.core.summary",
        "--schema",
        &fixture("schema.json"),
    ]);
    compact(&run);
    let doc = checked(&run, "serve");
    assert_eq!(doc["equivalence"], Value::Null);
    assert_eq!(doc["unread"], serde_json::json!([]));
    assert_eq!(
        doc["columns"]["target_columns"],
        serde_json::json!(["region_name", "revenue", "order_count"])
    );
}

#[test]
fn serve_compares_shared_columns_when_the_column_lists_differ() {
    let serve = |target_sql: &str| {
        let run = kumosql(&[
            "serve",
            &fixture("serve/runs.malloy"),
            "--target-sql",
            target_sql,
            "--equivalence",
        ]);
        compact(&run);
        checked(&run, "serve")["equivalence"].clone()
    };
    let eq = serve(
        "SELECT COUNT(*) AS order_count, CURRENT_TIMESTAMP() AS loaded_at FROM `proj.raw.orders`",
    );
    assert_eq!(eq["status"], "refuted", "{eq:#}");
    assert!(eq["stacked"]["counterexample"].is_object());
    assert_eq!(eq["columns"]["shared"], serde_json::json!(["order_count"]));
    assert_eq!(
        eq["columns"]["only_in_runs"],
        serde_json::json!(["region_name", "revenue"])
    );
    assert_eq!(
        eq["columns"]["only_in_target"],
        serde_json::json!(["loaded_at"])
    );
    assert!(eq["notes"].to_string().contains("region_name"));
    assert!(eq["check_sql"].is_string());

    let eq = serve("SELECT 1 AS other");
    assert_eq!(eq["status"], "unknown", "{eq:#}");
    assert_eq!(eq["stacked"], Value::Null);
    assert!(eq["check_sql"].is_string());
}

#[test]
fn serve_with_synthetic_data_matches_the_schema() {
    let run = kumosql(&[
        "serve",
        &fixture("serve/runs.malloy"),
        "--target",
        "summary",
        "--project",
        &fixture("dataform"),
        "--schema",
        &fixture("schema.json"),
        "--synthetic",
    ]);
    compact(&run);
    let doc = checked(&run, "serve");
    assert!(doc["equivalence"]["stacked"]["synthetic"].is_object());
}

/// `fixtures/schema.json` as a column map: columns keyed by name, legacy type names, modes,
/// descriptions and a nested `fields` map.
const COLUMN_MAP_SCHEMA: &str = r#"{
  "proj.raw.orders": {
    "description": "One row per order.",
    "columns": {
      "id": {"type": "INTEGER", "mode": "NULLABLE", "description": "Order id"},
      "customer_id": {"type": "INT64"},
      "amount": {"type": "FLOAT", "tags": ["money"]},
      "status": "STRING",
      "region_id": {"type": "INTEGER"},
      "customer": {"type": "RECORD", "fields": {
        "id": {"type": "INT64"},
        "address": {"type": "RECORD", "fields": {"city": {"type": "STRING"}}}
      }}
    }
  },
  "proj.raw.regions": {"columns": {"id": {"type": "INT64"}, "name": {"type": "STRING"}}},
  "proj.core.summary": {"columns": {
    "region_name": {"type": "STRING"},
    "revenue": {"type": "FLOAT64"},
    "order_count": {"type": "INTEGER"}
  }}
}"#;

#[test]
fn column_map_schema_reaches_the_analysis() {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("column_map_schema.json");
    std::fs::write(&path, COLUMN_MAP_SCHEMA).unwrap();
    let path = path.to_string_lossy().into_owned();
    let serve = |schema: &str, stdin: &[u8]| {
        let run = with_stdin(
            &[
                "serve",
                &fixture("serve/runs.malloy"),
                "--target",
                "summary",
                "--project",
                &fixture("dataform"),
                "--schema",
                schema,
                "--equivalence",
            ],
            stdin,
        );
        compact(&run);
        checked(&run, "serve")
    };
    // The column map gives the analysis what the field list gives it: types, records, order.
    let listed = serve(&fixture("schema.json"), b"");
    assert_eq!(listed["equivalence"]["status"], "proved");
    assert_eq!(serve(&path, b""), listed);
    assert_eq!(serve("-", COLUMN_MAP_SCHEMA.as_bytes()), listed);

    // The target's columns keep the order of the file, which is not alphabetical.
    let run = kumosql(&[
        "serve",
        &fixture("serve/runs.malloy"),
        "--target",
        "proj.core.summary",
        "--schema",
        &path,
    ]);
    compact(&run);
    assert_eq!(
        checked(&run, "serve")["columns"]["target_columns"],
        serde_json::json!(["region_name", "revenue", "order_count"])
    );

    // A nested `fields` map is a record the resolver follows.
    let run = kumosql(&[
        "malloy",
        "resolve",
        &fixture("malloy"),
        "orders",
        "customer.address.city",
        "customer.zip",
        "--schema",
        &path,
    ]);
    compact(&run);
    let doc = checked(&run, "malloy-resolve");
    assert_eq!(doc["results"][0]["status"], "ok");
    assert_eq!(doc["results"][1]["reason"], "no_such_field");

    // A malformed column map is a bad schema file that says why, without its names or values.
    let bad = r#"{"private_table": {"columns": {"private_column": {"mode": "private_marker"}}}}"#;
    let run = with_stdin(
        &["actions", &fixture("dataform"), "--schema", "-"],
        bad.as_bytes(),
    );
    let doc = input_error(&run, "bad_schema_file");
    let message = doc["error"]["message"].as_str().unwrap();
    assert!(message.contains("\"mode\" must be NULLABLE, REQUIRED or REPEATED"));
    assert!(!run.stdout.contains("private_") && !run.stderr.contains("private_"));
}

#[test]
fn containment_reads_profiles() {
    let run = kumosql(&[
        "containment",
        &fixture("profiles.json"),
        "sales.region_code",
        "regions.code",
    ]);
    compact(&run);
    let doc = checked(&run, "containment");
    assert_eq!(doc["status"], "contained");
    assert_eq!(doc["nulls_in_a"], 1);
    assert_eq!(doc["a"], "sales.region_code");

    let run = kumosql(&[
        "containment",
        &fixture("profiles.json"),
        "sales.country",
        "regions.code",
    ]);
    compact(&run);
    let doc = checked(&run, "containment");
    assert_eq!(doc["status"], "not_contained");
    assert_eq!(doc["missing_examples"], serde_json::json!(["DE", "FR"]));
}

#[test]
fn inline_schema_matches_files_and_preserves_unresolved_paths() {
    let project = fixture("dataform");
    let ddl = include_str!("../fixtures/orders.sql");
    let file = kumosql(&["transforms", &project, "--schema", &fixture("orders.sql")]);
    let inline = with_stdin(&["transforms", &project, "--schema", "-"], ddl.as_bytes());
    compact(&inline);
    assert_eq!(file.stdout, inline.stdout);
    let schema = kumosql_cli::load_schema_input(None, Some(ddl))
        .unwrap()
        .unwrap();
    assert_eq!(schema.tables["demo.ds.orders"][1].name, "amount");

    let models = fixture("malloy");
    let path = "customer.address.city";
    let args = [
        "malloy", "resolve", &models, "orders", path, "--schema", "-",
    ];
    let inline = with_stdin(&args, include_bytes!("../fixtures/schema.json"));
    let file = kumosql(&[
        "malloy",
        "resolve",
        &models,
        "orders",
        path,
        "--schema",
        &fixture("schema.json"),
    ]);
    compact(&inline);
    assert_eq!(file.stdout, inline.stdout);
    assert_eq!(
        checked(&inline, "malloy-resolve")["results"][0]["status"],
        "ok"
    );
    let omitted = kumosql(&["malloy", "resolve", &models, "orders", path]);
    assert_ne!(
        checked(&omitted, "malloy-resolve")["results"][0]["status"],
        "ok"
    );
}

#[test]
fn inline_schema_conflicts_and_redacted_errors() {
    for input in ["", "{}", "CREATE TABLE private_marker (", "private_marker"] {
        let run = with_stdin(
            &["actions", &fixture("dataform"), "--schema", "-"],
            input.as_bytes(),
        );
        input_error(&run, "bad_schema_file");
        assert!(!run.stdout.contains("private_marker") && !run.stderr.contains("private_marker"));
    }
    for args in [
        vec!["containment", "--values", "--schema", "-"],
        vec!["containment", "-", "a.x", "b.y", "--schema", "-"],
        vec!["actions", ".", "--schema", "-", "--schema", "file"],
    ] {
        input_error(&kumosql(&args), "bad_arguments");
    }
    let conflict = kumosql_cli::load_schema_input(Some(Path::new("file")), Some("private_marker"));
    assert_eq!(
        conflict.unwrap_err().kind,
        kumosql_cli::ErrorKind::BadArguments
    );
}

#[test]
fn inline_schema_reaches_lineage_and_proofs() {
    let graph = fixture("lineage/partial.json");
    let lineage = ["lineage", "--compiled-graph", &graph, "--schema"];
    let file = kumosql(&[&lineage[..], &[&fixture("schema.json")]].concat());
    let inline = with_stdin(
        &[&lineage[..], &["-"]].concat(),
        include_bytes!("../fixtures/schema.json"),
    );
    compact(&inline);
    assert_eq!(file.stdout, inline.stdout);
    let bad = with_stdin(&[&lineage[..], &["-"]].concat(), b"private_marker");
    input_error(&bad, "bad_schema_file");
    assert!(!bad.stdout.contains("private_marker") && !bad.stderr.contains("private_marker"));

    let query = "SELECT id FROM demo.ds.orders";
    let ddl = include_bytes!("../fixtures/orders.sql");
    let file = kumosql(&["prove", query, query, "--schema", &fixture("orders.sql")]);
    let inline = with_stdin(&["prove", query, query, "--schema", "-"], ddl);
    compact(&inline);
    assert_eq!(file.stdout, inline.stdout);
    let both = with_stdin(&["prove", "-", query, "--schema", "-"], ddl);
    input_error(&both, "bad_arguments");
}

fn containment_stdin(args: &[&str], input: &[u8]) -> Run {
    with_stdin(&[&["containment"][..], args].concat(), input)
}

#[test]
fn containment_profile_stdin_matches_files_and_rejects_bad_versions() {
    let profiles = include_str!("../fixtures/profiles.json");
    let a = "sales.region_code";
    let b = "regions.code";
    let file = kumosql(&["containment", &fixture("profiles.json"), a, b]);
    let inline = containment_stdin(&["-", a, b], profiles.as_bytes());
    compact(&inline);
    assert_eq!(inline.stdout, file.stdout);

    let mut invalid: Value = serde_json::from_str(profiles).unwrap();
    invalid["profiles"][1]["version"] = 2.into();
    invalid["profiles"][1]["table"] = "private_marker".into();
    let run = containment_stdin(&["-", a, b], invalid.to_string().as_bytes());
    input_error(&run, "bad_input");
    assert!(!run.stdout.contains("private_marker") && !run.stderr.contains("private_marker"));
    let run = containment_stdin(&["-", "private_marker", b], profiles.as_bytes());
    input_error(&run, "bad_arguments");
    assert!(!run.stdout.contains("private_marker") && !run.stderr.contains("private_marker"));
}

#[test]
fn containment_values_match_direct_analysis() {
    use kumosql_analysis::value_containment::{check_values_containment, Containment};
    use serde_json::json;

    for (a, b, nulls, ac, bc) in [
        (json!(["EU"]), json!(["EU", "US"]), 0, true, true),
        (json!(["FR", null]), json!(["EU"]), 2, false, true),
        (json!(["EU"]), json!(["EU"]), 0, false, true),
        (json!(["FR"]), json!(["EU"]), 0, true, false),
        (json!([1]), json!([1.0]), 0, true, false),
        (json!([true]), json!([false]), 0, true, true),
        (json!([1]), json!(["1"]), 0, true, true),
    ] {
        let expected =
            check_values_containment(a.as_array().unwrap(), b.as_array().unwrap(), nulls, ac, bc);
        let input = json!({
            "a_values": a, "b_values": b, "a_nulls": nulls,
            "a_complete": ac, "b_complete": bc,
        });
        let run = containment_stdin(&["--values", "--pretty"], input.to_string().as_bytes());
        ok(&run);
        let doc = checked(&run, "containment");
        assert_eq!(doc["a"], "a");
        assert_eq!(doc["b"], "b");
        assert_eq!(
            serde_json::from_value::<Containment>(doc).unwrap(),
            expected
        );
    }
    let run = containment_stdin(&["--values"], br#"{"a_values":["EU"],"b_values":["EU"]}"#);
    assert_eq!(checked(&run, "containment")["status"], "unknown");
}

#[test]
fn containment_values_reject_bad_evidence_without_echoing_it() {
    for input in [
        br#"{"a_values":["private_marker"],"b_values":[],"a_complete":"true"}"#.as_slice(),
        br#"{"a_values":[],"b_values":[],"private_marker":true}"#,
        br#"{"a_values":[],"b_values":[],"a_nulls":-1}"#,
        br#"{"a_values":["private_marker"]}"#,
        br#"[[],[],0,true,true]"#,
        b"\xff",
    ] {
        let run = containment_stdin(&["--values"], input);
        input_error(&run, "bad_input");
        assert!(!run.stdout.contains("private_marker") && !run.stderr.contains("private_marker"));
    }
    let run = kumosql(&["containment", "--values", "file", "a.x", "b.y"]);
    input_error(&run, "bad_arguments");
}

#[test]
fn containment_limits_stdin_and_in_memory_inputs() {
    use kumosql_cli::{
        containment_json, containment_values, read_containment_json, MAX_CONTAINMENT_BYTES,
    };
    let mut input = " ".repeat(MAX_CONTAINMENT_BYTES);
    assert!(read_containment_json(input.as_bytes()).is_ok());
    input.push_str("  ");
    let mut reader = input.as_bytes();
    let err = read_containment_json(&mut reader).unwrap_err();
    assert_eq!(reader.len(), 1);
    assert_eq!(containment_json(&input, "a", "b", None).unwrap_err(), err);
    assert_eq!(containment_values(&input, None).unwrap_err(), err);
}

#[test]
fn every_schema_prints_with_its_id() {
    // Exercise the shipped files independently of the command registry. This also keeps
    // the binary test harness from linking the entire CLI alongside the schema validator.
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../kumosql-api/schemas/v1");
    for file in std::fs::read_dir(dir).unwrap() {
        let name = file.unwrap().file_name();
        let Some(command) = name.to_str().unwrap().strip_suffix(".schema.json") else {
            continue;
        };
        let schema = schema_of(command);
        assert_eq!(
            schema["$id"],
            format!("https://github.com/wojoe-444/KumoSQL-Rust/schemas/v1/{command}.schema.json")
        );
        assert_eq!(
            schema["$schema"],
            "https://json-schema.org/draft/2020-12/schema"
        );
        assert_eq!(
            schema["properties"]["schema"]["const"],
            format!("kumosql/{command}/v1")
        );
        jsonschema::meta::validate(&schema).expect("a valid schema");
    }
}

#[test]
fn schemas_reject_documents_that_break_the_contract() {
    let validator = jsonschema::validator_for(&schema_of("error")).unwrap();
    let good = serde_json::json!({
        "schema": "kumosql/error/v1", "kumosql_version": "0.2.1",
        "error": {"kind": "not_found", "message": "m"}
    });
    assert!(validator.is_valid(&good));
    let mut bad_kind = good.clone();
    bad_kind["error"]["kind"] = "nope".into();
    let mut extra = good.clone();
    extra["extra"] = 1.into();
    let mut wrong_id = good.clone();
    wrong_id["schema"] = "kumosql/actions/v1".into();
    for bad in [bad_kind, extra, wrong_id] {
        assert!(!validator.is_valid(&bad), "{bad}");
    }
    let validator = jsonschema::validator_for(&schema_of("actions")).unwrap();
    let run = kumosql(&["actions", &fixture("dataform")]);
    let mut doc: Value = serde_json::from_str(&run.stdout).unwrap();
    doc["actions"][0]["type"] = "spreadsheet".into();
    assert!(!validator.is_valid(&doc));
}

/// Run `kumosql` with `stdin` piped in, from the working folder `cwd`.
fn kumosql_with_stdin(args: &[&str], stdin: &[u8], cwd: &Path) -> Run {
    use std::io::Write;
    let mut child = Command::new(BIN)
        .args(args)
        .current_dir(cwd)
        .env_remove("RUST_BACKTRACE")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("the kumosql binary runs");
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let out = child.wait_with_output().unwrap();
    Run {
        stdout: String::from_utf8(out.stdout).expect("stdout is UTF-8"),
        stderr: String::from_utf8(out.stderr).expect("stderr is UTF-8"),
        code: out.status.code().expect("exited"),
    }
}

/// An empty scratch folder of this test binary.
fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kumosql-cli-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn to_sqlx_converts_a_file_to_sqlx_documents_with_config_blocks() {
    let run = kumosql(&["to-sqlx", &fixture("to_sqlx/workbook.sql")]);
    compact(&run);
    let doc = checked(&run, "to-sqlx");
    let files = doc["files"].as_array().unwrap();
    assert!(!files.is_empty(), "{}", run.stdout);
    for file in files {
        let path = file["path"].as_str().unwrap();
        assert!(
            path.starts_with("definitions/") && path.ends_with(".sqlx"),
            "{path}"
        );
        // A table built by CREATE TABLE ... AS SELECT must carry its config block.
        assert!(
            file["contents"].as_str().unwrap().contains("config"),
            "{path} has no config block: {}",
            file["contents"]
        );
    }
    assert!(doc["warnings"].is_array());
    let pretty = kumosql(&[
        "to-sqlx",
        &fixture("to_sqlx/workbook.sql"),
        "--pretty",
        "--offline",
    ]);
    ok(&pretty);
    checked(&pretty, "to-sqlx");
    let a: Value = serde_json::from_str(&pretty.stdout).unwrap();
    assert_eq!(a, doc);
}

#[test]
fn to_sqlx_reads_stdin_and_writes_no_files() {
    let sql = std::fs::read(fixtures().join("to_sqlx/workbook.sql")).unwrap();
    let from_file = kumosql(&["to-sqlx", &fixture("to_sqlx/workbook.sql")]);
    for args in [vec!["to-sqlx"], vec!["to-sqlx", "-"]] {
        let cwd = scratch("to-sqlx-stdin");
        let run = kumosql_with_stdin(&args, &sql, &cwd);
        compact(&run);
        checked(&run, "to-sqlx");
        assert_eq!(run.stdout, from_file.stdout, "{args:?}");
        assert!(
            std::fs::read_dir(&cwd).unwrap().next().is_none(),
            "to-sqlx wrote into its working folder"
        );
        std::fs::remove_dir_all(&cwd).unwrap();
    }
    let cwd = scratch("to-sqlx-stdin-bad");
    let run = kumosql_with_stdin(&["to-sqlx"], b"\xff\xfe", &cwd);
    input_error(&run, "bad_input");
    std::fs::remove_dir_all(&cwd).unwrap();
}

#[test]
fn to_sqlx_input_errors_name_the_file_only() {
    let run = kumosql(&["to-sqlx", &fixture("to_sqlx/no_such.sql")]);
    let doc = input_error(&run, "not_found");
    assert!(doc["error"]["message"]
        .as_str()
        .unwrap()
        .contains("no_such.sql"));
    let run = kumosql(&["to-sqlx", &fixture("to_sqlx")]);
    input_error(&run, "not_readable");
    let run = kumosql(&["to-sqlx", &fixture("to_sqlx/not_utf8.bin")]);
    input_error(&run, "bad_input");
}

// ------------------------------------------------------------------------------ flags

#[test]
fn pretty_indents_the_same_document() {
    let plain = kumosql(&["actions", &fixture("dataform")]);
    let pretty = kumosql(&["actions", &fixture("dataform"), "--pretty", "--offline"]);
    ok(&pretty);
    assert!(pretty
        .stdout
        .starts_with("{\n  \"schema\": \"kumosql/actions/v1\",\n  \"kumosql_version\": "));
    assert!(pretty.stdout.lines().count() > 10);
    let a: Value = serde_json::from_str(&plain.stdout).unwrap();
    let b: Value = serde_json::from_str(&pretty.stdout).unwrap();
    assert_eq!(a, b);
    checked(&pretty, "actions");
}

#[test]
fn schema_flag_is_checked_where_it_changes_nothing() {
    let run = kumosql(&[
        "containment",
        &fixture("profiles.json"),
        "sales.region_code",
        "regions.code",
        "--schema",
        &fixture("bad_schema.json"),
    ]);
    input_error(&run, "bad_schema_file");
    let with = kumosql(&[
        "actions",
        &fixture("dataform"),
        "--schema",
        &fixture("schema.json"),
    ]);
    let without = kumosql(&["actions", &fixture("dataform")]);
    compact(&with);
    assert_eq!(with.stdout, without.stdout);
}

// ------------------------------------------------------------------------------ exit codes

#[test]
fn input_errors_exit_2_with_an_error_document() {
    let missing = fixtures().join("no_such_folder");
    let missing = missing.to_string_lossy();
    for args in [
        vec!["actions", &missing],
        vec!["malloy", &missing],
        vec!["transforms", &missing],
    ] {
        let run = kumosql(&args);
        let doc = input_error(&run, "not_found");
        // The message names the folder, never the full path.
        let message = doc["error"]["message"].as_str().unwrap();
        assert!(message.contains("no_such_folder"));
        assert!(!message.contains(&fixtures().to_string_lossy().into_owned()));
    }
    let run = kumosql(&[
        "actions",
        &fixture("dataform"),
        "--schema",
        &fixture("bad_schema.json"),
    ]);
    input_error(&run, "bad_schema_file");
    let run = kumosql(&[
        "actions",
        &fixture("dataform"),
        "--schema",
        &fixture("missing.json"),
    ]);
    input_error(&run, "not_found");
    let run = kumosql(&["actions", &fixture("profiles.json")]);
    input_error(&run, "not_readable");
    let run = kumosql(&["serve", &fixture("profiles.json"), "--target", "t"]);
    input_error(&run, "not_readable");
    let run = kumosql(&[
        "containment",
        &fixture("profiles.json"),
        "sales.nope",
        "regions.code",
    ]);
    input_error(&run, "bad_arguments");
    let run = kumosql(&["containment", &fixture("schema.json"), "a.b", "c.d"]);
    input_error(&run, "bad_input");
}

#[test]
fn bad_arguments_exit_2_with_an_error_document() {
    for args in [
        vec!["bogus"],
        vec![],
        vec!["actions"],
        vec!["serve", "x.malloy"],
        vec!["schema", "bogus"],
        vec!["actions", ".", "--bogus"],
    ] {
        let run = kumosql(&args);
        input_error(&run, "bad_arguments");
    }
    let run = kumosql(&["actions", "--bogus", "--pretty"]);
    assert_eq!(run.code, 2);
    assert!(run.stdout.starts_with("{\n"));
}

#[test]
fn clap_errors_never_echo_sensitive_tokens() {
    let secret = "SELECT secret_ssn_42 FROM private_tbl";
    let secret_flag = format!("--{secret}");
    let secret_eq = format!("--bogus={secret}");
    let cases: Vec<Vec<&str>> = vec![
        vec!["to-sqlx", "a.sql", secret],
        vec!["to-sqlx", &secret_flag],
        vec!["to-sqlx", &secret_eq],
        vec!["to-sqlx", "--prettys", secret],
        vec!["serve", secret],
        vec!["serve", "--target-sql", secret],
        vec!["serve", "--target", secret, "--bogus"],
        vec!["serve", "--target", "t", &secret_flag],
        vec!["containment", "--values", secret],
        vec!["containment", "p.json", "a.x", "b.y", secret],
        vec!["containment", "p.json", "a.x", "b.y", &secret_flag],
        vec!["containment", "--values", "p.json", secret],
        vec![secret],
        vec![&secret_flag],
        vec!["malloy", secret, "--bogus"],
        vec!["malloy", "resolve", secret],
        vec!["malloy", "resolve", "--bogus", secret],
        vec!["mcp", secret],
        vec!["mcp", "call", secret],
        vec!["mcp", "call", ".", "tool", &secret_flag],
        vec!["mcp", "tools", &secret_eq],
        vec!["assets", secret, "file.twb"],
        vec!["duplicates", ".", "--min-nodes", secret],
        vec!["schema", secret],
        vec!["actions", ".", "--schem", secret],
        vec!["actions", ".", "--schem=foo", secret],
        vec!["actions", ".", "--offline", secret],
        vec!["transforms", ".", "--tabls", secret],
        vec!["actions", ".", "--offline=true", secret],
    ];
    for args in cases {
        let run = kumosql(&args);
        input_error(&run, "bad_arguments");
        assert!(
            !run.stdout.contains("secret_ssn_42"),
            "stdout leaked secret for {args:?}: {}",
            run.stdout
        );
        assert!(
            !run.stderr.contains("secret_ssn_42"),
            "stderr leaked secret for {args:?}: {}",
            run.stderr
        );
    }
}

#[test]
fn every_top_level_subcommand_maps_to_command_enum() {
    let help = kumosql(&["--help"]);
    assert_eq!(help.code, 0, "stderr: {}", help.stderr);
    let mut in_commands = false;
    let mut seen = Vec::new();
    for line in help.stdout.lines() {
        if line == "Commands:" {
            in_commands = true;
            continue;
        }
        if !in_commands {
            continue;
        }
        if line.is_empty() {
            break;
        }
        if let Some(rest) = line.strip_prefix("  ") {
            if !rest.starts_with(' ') {
                if let Some(name) = rest.split_whitespace().next() {
                    seen.push(name.to_string());
                }
            }
        }
    }
    assert!(
        seen.len() >= 40,
        "expected full subcommand list from --help, got: {seen:?}"
    );
    for name in seen {
        // command groups: their subcommands are the commands (baseline-write, cache-clear,
        // catalog-import)
        if matches!(
            name.as_str(),
            "schema"
                | "lsp"
                | "mcp"
                | "malloy"
                | "metrics"
                | "baseline"
                | "cache"
                | "catalog"
                | "equivalence"
                | "workbook"
                | "notebook"
                | "asset-index"
                | "sqlx-config"
        ) {
            continue;
        }
        assert!(
            kumosql_cli::Command::from_name(&name).is_some(),
            "top-level subcommand `{name}` is missing from Command::from_name"
        );
    }
    for cmd in kumosql_cli::Command::ALL {
        assert_eq!(kumosql_cli::Command::from_name(cmd.name()), Some(cmd));
    }
}

#[test]
fn help_and_version_exit_0() {
    let run = kumosql(&["--version"]);
    assert_eq!(run.code, 0);
    assert_eq!(
        run.stdout.trim(),
        format!("kumosql {}", env!("CARGO_PKG_VERSION"))
    );
    let run = kumosql(&["--help"]);
    assert_eq!(run.code, 0);
    assert!(run.stdout.contains("no online mode"));
    let run = kumosql(&["actions", "--help"]);
    assert_eq!(run.code, 0);
    assert!(run.stdout.contains("--offline"));
}

// ------------------------------------------------------------------------------ determinism

#[test]
fn runs_are_byte_identical() {
    let cases: Vec<Vec<String>> = vec![
        vec!["actions".into(), fixture("dataform")],
        vec!["malloy".into(), fixture("malloy")],
        vec!["transforms".into(), fixture("dataform")],
        vec![
            "serve".into(),
            fixture("serve/runs.malloy"),
            "--target".into(),
            "summary".into(),
            "--project".into(),
            fixture("dataform"),
            "--schema".into(),
            fixture("schema.json"),
        ],
        vec![
            "containment".into(),
            fixture("profiles.json"),
            "sales.region_code".into(),
            "regions.code".into(),
        ],
        vec!["to-sqlx".into(), fixture("to_sqlx/workbook.sql")],
    ];
    for args in cases {
        let first = kumosql(&args);
        let second = kumosql(&args);
        ok(&first);
        assert_eq!(first.stdout, second.stdout, "{args:?}");
    }
}

/// Every file under `from`, relative, sorted.
fn files_under(from: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![from.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push(path.strip_prefix(from).unwrap().to_path_buf());
            }
        }
    }
    out.sort();
    out
}

/// A copy of `from` under the test scratch folder, with its files created in `order`.
fn copy_in_order(from: &Path, order: &[PathBuf], label: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-cli-order")
        .join(label);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    for rel in order {
        let target = dir.join(rel);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::copy(from.join(rel), &target).unwrap();
    }
    dir
}

#[test]
fn output_does_not_depend_on_file_creation_order_or_location() {
    for (command, name) in [
        ("actions", "dataform"),
        ("transforms", "dataform"),
        ("malloy", "malloy"),
    ] {
        let source = fixtures().join(name);
        let forward = files_under(&source);
        let mut backward = forward.clone();
        backward.reverse();
        let a = copy_in_order(&source, &forward, &format!("{command}-forward"));
        let b = copy_in_order(&source, &backward, &format!("{command}-backward"));
        let run_a = kumosql(&[command, &a.to_string_lossy()]);
        let run_b = kumosql(&[command, &b.to_string_lossy()]);
        let original = kumosql(&[command, &source.to_string_lossy()]);
        ok(&run_a);
        assert_eq!(run_a.stdout, run_b.stdout, "{command}");
        assert_eq!(run_a.stdout, original.stdout, "{command}");
        assert!(!run_a.stdout.contains(&a.to_string_lossy().into_owned()));
        std::fs::remove_dir_all(&a).unwrap();
        std::fs::remove_dir_all(&b).unwrap();
    }
}

#[test]
fn to_sqlx_accepts_dash_banners_and_keeps_header_comments() {
    let run = kumosql(&["to-sqlx", &fixture("to_sqlx/banners.sql")]);
    compact(&run);
    let doc = checked(&run, "to-sqlx");
    let files = doc["files"].as_array().unwrap();
    assert_eq!(files.len(), 2, "{}", run.stdout);
    let first = files[0]["contents"].as_str().unwrap();
    assert!(first.starts_with("config {"), "{first}");
    assert!(
        first.contains("}\n\n-- ------------"),
        "header comments follow the config block: {first}"
    );
    assert!(first.contains("-- Daily orders rollup"), "{first}");
    let second = files[1]["contents"].as_str().unwrap();
    assert!(second.contains("-- Totals"), "{second}");
    assert!(second.contains("SELECT '---' AS marker"), "{second}");
}

#[test]
fn to_sqlx_still_rejects_a_bare_separator_line() {
    let run = kumosql(&["to-sqlx", &fixture("to_sqlx/separator.sql")]);
    input_error(&run, "bad_input");
}

#[test]
fn to_sqlx_says_why_sql_cannot_be_converted() {
    let run = with_stdin(
        &["to-sqlx"],
        b"SELECT '${private_value}' AS s FROM private_table",
    );
    assert_ne!(run.code, 0);
    let text = format!("{}{}", run.stdout, run.stderr);
    assert!(text.contains("reserved SQLX syntax"), "{text}");
    assert!(!text.contains("private_"), "{text}");
}
