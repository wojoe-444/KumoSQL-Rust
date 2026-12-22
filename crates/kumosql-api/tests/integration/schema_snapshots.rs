//! Schema snapshots and inferred schemas: where a column list came from, what an inferred list
//! may be used for, and a `SELECT *` over a table nobody declared.

use std::path::{Path, PathBuf};

use kumosql_api::{run, run_with_schema_text, Request};
use kumosql_prover::AssumptionPolicy;
use serde_json::{json, Value};

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("kumosql_snapshots_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn parse(output: kumosql_api::Output) -> Value {
    serde_json::from_str(&output.stdout).unwrap_or_else(|_| panic!("{}", output.stdout))
}

fn prove(left: &str, right: &str, schema: Option<&str>, admit: &str) -> Value {
    let request = Request::ProveWithContracts {
        left: left.into(),
        right: right.into(),
        same_tie_breaking: false,
        contracts: None,
        schema: None,
        admission: AssumptionPolicy::parse(admit, None).unwrap(),
        as_of: None,
        record: None,
        assume_assertions: false,
        search: Default::default(),
        terms: Default::default(),
    };
    parse(run_with_schema_text(&request, false, schema))
}

fn codes(doc: &Value) -> Vec<String> {
    doc["assumption_details"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| {
            format!(
                "{}:{}:{}",
                a["category"].as_str().unwrap(),
                a["code"].as_str().unwrap(),
                a["subject"].as_str().unwrap_or("")
            )
        })
        .collect()
}

const COLUMNS_CSV: &str = "table_schema,table_name,column_name,data_type,ordinal_position\n\
raw,orders,order_id,INT64,1\nraw,orders,amount,FLOAT64,2\nraw,orders,status,STRING,3\n";
const COLUMNS_JSON_ARRAY: &str = r#"[
 {"table_schema":"raw","table_name":"orders","column_name":"order_id","data_type":"INT64","ordinal_position":1},
 {"table_schema":"raw","table_name":"orders","column_name":"amount","data_type":"FLOAT64","ordinal_position":2},
 {"table_schema":"raw","table_name":"orders","column_name":"status","data_type":"STRING","ordinal_position":3}]"#;
const COLUMNS_JSON_LINES: &str = r#"{"table_schema":"raw","table_name":"orders","column_name":"order_id","data_type":"INT64","ordinal_position":1}
{"table_schema":"raw","table_name":"orders","column_name":"amount","data_type":"FLOAT64","ordinal_position":2}
{"table_schema":"raw","table_name":"orders","column_name":"status","data_type":"STRING","ordinal_position":3}
"#;
const TABLE_MAP: &str = r#"{"raw.orders": {"fields": [
  {"name":"order_id","type":"INT64"},{"name":"amount","type":"FLOAT64"},{"name":"status","type":"STRING"}]}}"#;

const GRAPH: &str = r#"{
  "tables": [{
    "target": {"database": "proj", "schema": "core", "name": "order_copy"},
    "query": "SELECT * FROM `proj.raw.orders`",
    "dependencyTargets": [{"database": "proj", "schema": "raw", "name": "orders"}]
  }],
  "declarations": [{"target": {"database": "proj", "schema": "raw", "name": "orders"}}]
}"#;

// ---------------------------------------------------------------- one --schema, every format

#[test]
fn every_snapshot_format_and_the_table_map_give_the_prover_the_same_columns() {
    let left = "SELECT * FROM raw.orders WHERE status = 'ok' AND amount > 0";
    let right = "SELECT * FROM raw.orders WHERE amount > 0 AND status = 'ok'";
    for text in [
        COLUMNS_CSV,
        COLUMNS_JSON_ARRAY,
        COLUMNS_JSON_LINES,
        TABLE_MAP,
    ] {
        let doc = prove(left, right, Some(text), "");
        assert_eq!(doc["status"], "proven", "{text}");
        let all = codes(&doc);
        assert!(
            all.contains(&"data:declared_columns:raw.orders".to_string()),
            "{all:?}"
        );
        // the table has declared columns, so there is no shared-list assumption to make
        assert!(!all.iter().any(|c| c.contains("star_columns")), "{all:?}");
    }
}

#[test]
fn every_command_that_takes_a_schema_reads_a_snapshot() {
    let scratch = Scratch::new("formats");
    let project = scratch.write(
        "project/definitions/copy.sqlx",
        "config { type: \"view\" }\nSELECT * FROM raw.orders\n",
    );
    let project = project.parent().unwrap().parent().unwrap().to_path_buf();
    for text in [
        COLUMNS_CSV,
        COLUMNS_JSON_ARRAY,
        COLUMNS_JSON_LINES,
        TABLE_MAP,
    ] {
        for request in [
            Request::Transforms {
                project_dir: project.clone(),
                table: None,
                compiled: None,
                schema: None,
            },
            Request::InferSchema {
                compiled: None,
                project_dir: project.clone(),
                schema: None,
            },
            Request::Facts {
                compiled: None,
                project_dir: project.clone(),
                schema: None,
            },
        ] {
            let output = run_with_schema_text(&request, false, Some(text));
            assert_eq!(output.exit_code, 0, "{text}: {}", output.stdout);
        }
    }
}

// ---------------------------------------------------------------- which source a list came from

#[test]
fn lineage_reports_which_source_each_column_list_came_from() {
    let scratch = Scratch::new("lineage");
    let graph = scratch.write("graph.json", GRAPH);
    let run_lineage = |schema: &str| {
        parse(run_with_schema_text(
            &Request::CompiledLineage {
                compiled_graph: graph.clone(),
                jobs: Vec::new(),
                schema: None,
                view: Default::default(),
            },
            false,
            Some(schema),
        ))
    };
    let snapshot = run_lineage(COLUMNS_CSV);
    let rows = snapshot["column_lineage"].as_array().unwrap();
    // the star expanded to the snapshot's columns
    let names: Vec<&str> = rows.iter().filter_map(|r| r["column"].as_str()).collect();
    assert!(
        names.contains(&"order_id") && names.contains(&"amount") && names.contains(&"status"),
        "{rows:?}"
    );
    assert_eq!(
        snapshot["column_lists"],
        json!([{"table": "raw.orders", "column_source": "snapshot", "complete": true, "columns": 3}]),
        "{snapshot}"
    );
    let declared = run_lineage(TABLE_MAP);
    assert_eq!(declared["column_lists"][0]["column_source"], "declared");
}

#[test]
fn transforms_report_the_source_of_each_column_list() {
    let scratch = Scratch::new("transforms");
    scratch.write(
        "project/definitions/copy.sqlx",
        "config { type: \"view\" }\nSELECT * FROM raw.orders\n",
    );
    let project = scratch.0.join("project");
    let transforms = |schema: &str| {
        parse(run_with_schema_text(
            &Request::Transforms {
                project_dir: project.clone(),
                table: None,
                compiled: None,
                schema: None,
            },
            false,
            Some(schema),
        ))
    };
    let doc = transforms(COLUMNS_JSON_LINES);
    assert_eq!(doc["column_lists"][0]["column_source"], "snapshot", "{doc}");
    assert_eq!(doc["column_lists"][0]["columns"], 3);
    let columns = doc["tables"][0]["columns"].as_array().unwrap();
    assert_eq!(columns.len(), 3, "the snapshot expanded the star: {doc}");
}

// ---------------------------------------------------------------- inferred lists are partial

const INFERRED: &str = r#"{"raw.orders": {"column_source": "inferred_from_usage", "complete": false,
  "confidence": "high", "fields": [{"name": "order_id"}, {"name": "amount"}]}}"#;

#[test]
fn an_inferred_schema_never_expands_a_star() {
    let scratch = Scratch::new("inferred_star");
    let graph = scratch.write("graph.json", GRAPH);
    let doc = parse(run_with_schema_text(
        &Request::CompiledLineage {
            compiled_graph: graph,
            jobs: Vec::new(),
            schema: None,
            view: Default::default(),
        },
        false,
        Some(INFERRED),
    ));
    let rows = doc["column_lineage"].as_array().unwrap();
    let names: Vec<&str> = rows.iter().filter_map(|r| r["column"].as_str()).collect();
    assert!(
        !names.contains(&"order_id"),
        "an inferred list must not expand the star: {rows:?}"
    );
    assert_eq!(
        doc["column_lists"],
        json!([{"table": "raw.orders", "column_source": "inferred_from_usage", "complete": false, "columns": 2}])
    );
}

#[test]
fn an_inferred_schema_is_not_the_declared_columns_of_a_proof() {
    let left = "SELECT * FROM raw.orders WHERE status = 'ok' AND amount > 0";
    let right = "SELECT * FROM raw.orders WHERE amount > 0 AND status = 'ok'";
    let doc = prove(left, right, Some(INFERRED), "");
    assert_eq!(doc["status"], "proven");
    let all = codes(&doc);
    assert!(
        !all.iter().any(|c| c.contains("declared_columns")),
        "an inferred list is not the table's columns: {all:?}"
    );
    assert!(
        all.contains(&"data:star_columns:raw.orders".to_string()),
        "{all:?}"
    );
}

#[test]
fn a_malformed_column_source_is_a_typed_error() {
    let output = run_with_schema_text(
        &Request::ProveWithContracts {
            left: "SELECT 1 AS a".into(),
            right: "SELECT 1 AS a".into(),
            same_tie_breaking: false,
            contracts: None,
            schema: None,
            admission: Default::default(),
            as_of: None,
            record: None,
            assume_assertions: false,
            search: Default::default(),
            terms: Default::default(),
        },
        false,
        Some(r#"{"t": {"column_source": "guessed", "fields": [{"name": "a"}]}}"#),
    );
    assert_eq!(output.exit_code, 2, "{}", output.stdout);
    assert_eq!(parse(output)["error"]["kind"], "bad_schema_file");
}

// ---------------------------------------------------------------- a star over an undeclared table

#[test]
fn a_refactor_that_keeps_a_star_proves_with_a_named_assumption() {
    let left = "SELECT * FROM raw.events WHERE a = 1 AND b = 2";
    let right = "SELECT * FROM raw.events WHERE b = 2 AND a = 1";
    let doc = prove(left, right, None, "");
    assert_eq!(doc["status"], "proven", "{doc}");
    let details = doc["assumption_details"].as_array().unwrap();
    let star = details
        .iter()
        .find(|a| a["code"] == "star_columns")
        .unwrap_or_else(|| panic!("{doc}"));
    assert_eq!(star["category"], "data");
    assert_eq!(star["subject"], "raw.events");
    let text = star["text"].as_str().unwrap();
    assert!(text.contains("raw.events"), "{text}");
    assert!(text.contains("same column list on both sides"), "{text}");
    assert!(text.contains("at run time"), "{text}");
    assert!(doc["assumptions"]
        .as_array()
        .unwrap()
        .contains(&star["text"]));
    assert!(doc["record"]["assumptions"]
        .as_array()
        .unwrap()
        .contains(&star["text"]));
    // a data assumption is not admitted by default, and is by `--admit data`
    assert_eq!(doc["admission"]["permitted"], false);
    assert_eq!(doc["proof_outcome"], "conditional");
    let admitted = prove(left, right, None, "data");
    assert_eq!(admitted["admission"]["permitted"], true, "{admitted}");
}

#[test]
fn a_star_through_a_cte_is_the_same_list_and_unchanged_text_assumes_nothing() {
    let doc = prove(
        "WITH c AS (SELECT * FROM t) SELECT * FROM c WHERE a = 1",
        "SELECT * FROM (SELECT * FROM t) WHERE a = 1",
        None,
        "",
    );
    assert_eq!(doc["status"], "proven", "{doc}");
    assert!(codes(&doc).contains(&"data:star_columns:t".to_string()));
    // the same query twice is one query
    let same = prove("SELECT * FROM t", "SELECT * FROM t", None, "");
    assert_eq!(same["status"], "proven");
    assert!(!codes(&same).iter().any(|c| c.contains("star_columns")));
    assert_eq!(same["admission"]["permitted"], true);
}

#[test]
fn a_different_column_count_would_change_the_answer_so_nothing_proves() {
    // `SELECT t.*` over a USING join drops no column of t, but the join key's place and the
    // output depend on which columns t has: the pair must stay unknown.
    for (left, right) in [
        ("SELECT * FROM t", "SELECT t.* FROM t JOIN u USING (k)"),
        ("SELECT * FROM t", "SELECT * EXCEPT (x) FROM t"),
        ("SELECT * FROM t", "SELECT t.* FROM t"),
        (
            "SELECT * FROM t WHERE a = 1",
            "SELECT * REPLACE (1 AS a) FROM t",
        ),
        ("SELECT * FROM t", "SELECT a FROM t"),
    ] {
        let doc = prove(left, right, None, "data,universal,execution,user");
        assert_ne!(doc["status"], "proven", "{left} / {right}: {doc}");
        assert!(!codes(&doc).iter().any(|c| c.contains("star_columns")));
    }
}

#[test]
fn a_star_that_depends_on_the_column_list_is_refused_even_when_both_sides_match() {
    for (left, right) in [
        (
            "SELECT AS STRUCT * FROM t WHERE a = 1 AND b = 2",
            "SELECT AS STRUCT * FROM t WHERE b = 2 AND a = 1",
        ),
        (
            "SELECT * FROM t UNION ALL BY NAME SELECT * FROM u WHERE a = 1 AND b = 2",
            "SELECT * FROM t UNION ALL BY NAME SELECT * FROM u WHERE b = 2 AND a = 1",
        ),
        (
            "SELECT * FROM t WHERE a = 1 AND b = 2 GROUP BY ALL",
            "SELECT * FROM t WHERE b = 2 AND a = 1 GROUP BY ALL",
        ),
    ] {
        let doc = prove(left, right, None, "data,universal,execution,user");
        assert_eq!(doc["status"], "unknown", "{left}: {doc}");
        assert_eq!(doc["admission"]["permitted"], false);
    }
}

// ---------------------------------------------------------------- inference

fn project(scratch: &Scratch) -> PathBuf {
    scratch.write(
        "project/stg_orders.sql",
        "SELECT order_id, amount FROM raw.orders WHERE status = 'ok'\n",
    );
    scratch.write("project/stg_users.sql", "SELECT * FROM raw.users\n");
    scratch.0.join("project")
}

fn infer(project: &Path, schema: Option<&str>) -> Value {
    let output = run_with_schema_text(
        &Request::InferSchema {
            compiled: None,
            project_dir: project.to_path_buf(),
            schema: None,
        },
        false,
        schema,
    );
    assert_eq!(output.exit_code, 0, "{}", output.stdout);
    parse(output)
}

#[test]
fn inference_labels_columns_confidence_and_incompleteness() {
    let scratch = Scratch::new("infer");
    let doc = infer(&project(&scratch), None);
    assert_eq!(doc["schema"], "kumosql/infer-schema/v1");
    assert_eq!(doc["complete"], false);
    let sources = doc["sources"].as_array().unwrap();
    let orders = sources.iter().find(|s| s["table"] == "raw.orders").unwrap();
    assert_eq!(orders["column_source"], "inferred_from_usage");
    assert_eq!(orders["confidence"], "high");
    assert_eq!(orders["complete"], false);
    assert_eq!(orders["columns"], json!(["amount", "order_id", "status"]));
    let users = sources.iter().find(|s| s["table"] == "raw.users").unwrap();
    assert_eq!(users["confidence"], "low");
    assert_eq!(users["star_read_by"], json!(["stg_users"]));
    assert_eq!(users["existence_check_sql"], Value::Null);
}

#[test]
fn the_existence_check_passes_the_read_only_validation() {
    let scratch = Scratch::new("infer_sql");
    let doc = infer(&project(&scratch), None);
    let orders = doc["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["table"] == "raw.orders")
        .unwrap();
    let sql = orders["existence_check_sql"].as_str().unwrap();
    kumosql_sql::validate_readonly_query(sql).unwrap();
    assert!(sql.contains("INFORMATION_SCHEMA.COLUMNS"));
    assert!(sql.contains("'order_id'") && sql.contains("'amount'") && sql.contains("'status'"));
}

#[test]
fn a_table_the_schema_lists_is_not_inferred_and_the_output_reads_back_as_partial() {
    let scratch = Scratch::new("infer_known");
    let project = project(&scratch);
    let known = infer(&project, Some(COLUMNS_CSV));
    assert!(known["sources"]
        .as_array()
        .unwrap()
        .iter()
        .all(|s| s["table"] != "raw.orders"));
    // the inferred lists, written out as a schema, stay partial when read back
    let doc = infer(&project, None);
    let inferred = serde_json::to_string(&doc["inferred_schema"]).unwrap();
    assert!(inferred.contains("inferred_from_usage"));
    let proof = prove(
        "SELECT * FROM raw.orders WHERE status = 'ok' AND amount > 0",
        "SELECT * FROM raw.orders WHERE amount > 0 AND status = 'ok'",
        Some(&inferred),
        "",
    );
    assert!(!codes(&proof).iter().any(|c| c.contains("declared_columns")));
    assert!(codes(&proof).contains(&"data:star_columns:raw.orders".to_string()));
}

#[test]
fn inference_is_offline_and_reads_a_project_without_changing_it() {
    let scratch = Scratch::new("infer_readonly");
    let project = project(&scratch);
    let before = std::fs::read_to_string(project.join("stg_orders.sql")).unwrap();
    let first = run(
        &Request::InferSchema {
            compiled: None,
            project_dir: project.clone(),
            schema: None,
        },
        false,
    );
    let second = run(
        &Request::InferSchema {
            compiled: None,
            project_dir: project.clone(),
            schema: None,
        },
        false,
    );
    assert_eq!(first.stdout, second.stdout, "the output is deterministic");
    assert_eq!(
        std::fs::read_to_string(project.join("stg_orders.sql")).unwrap(),
        before
    );
}
