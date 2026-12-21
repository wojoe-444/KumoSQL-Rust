//! A reduction never removes a table that an action which stays as written still reads, however
//! that read is written: in a helper only the compiled graph expands, in pre or post operations,
//! or as a declared dependency. Synthetic projects, offline.

use std::collections::BTreeMap;

use kumosql_refactor::project_reduction::{reduce_files, ProjectReduction, ReduceOptions};
use serde_json::{json, Value};

const HELPERS: &str = "function staged(ctx) { return ctx.ref(\"staged\"); }\n\
     module.exports = { staged };\n";

fn project(report: &str) -> BTreeMap<String, String> {
    [
        (
            "workflow_settings.yaml",
            "defaultProject: p\ndefaultDataset: d\n",
        ),
        (
            "definitions/orders.sqlx",
            "config { type: \"declaration\", schema: \"raw\", name: \"orders\" }\n",
        ),
        (
            "definitions/staged.sqlx",
            "config { type: \"view\" }\nSELECT id, amount FROM ${ref(\"raw\", \"orders\")}\n",
        ),
        ("definitions/report.sqlx", report),
        ("includes/helpers.js", HELPERS),
    ]
    .into_iter()
    .map(|(path, text)| (path.to_string(), text.to_string()))
    .collect()
}

fn target(schema: &str, name: &str) -> Value {
    json!({"database": "p", "schema": schema, "name": name})
}

/// The compiled graph of [`project`], with `report` as `list` holds it.
fn graph(list: &str, mut report: Value) -> Value {
    report["target"] = target("d", "report");
    report["fileName"] = json!("definitions/report.sqlx");
    let mut graph = json!({
        "tables": [{
            "target": target("d", "staged"), "type": "view",
            "fileName": "definitions/staged.sqlx",
            "query": "SELECT id, amount FROM `p.raw.orders`",
            "dependencyTargets": [target("raw", "orders")],
        }],
        "operations": [],
        "declarations": [{
            "target": target("raw", "orders"), "fileName": "definitions/orders.sqlx",
        }],
    });
    graph[list].as_array_mut().unwrap().push(report);
    graph
}

/// Reduce to `report`, with the columns of the declared table known so that folds can be proved.
fn reduce(files: BTreeMap<String, String>, options: &ReduceOptions) -> ProjectReduction {
    let options = ReduceOptions {
        source_columns: json!({"p.raw.orders": {"columns": {"id": "INT64", "amount": "INT64"}}})
            .as_object()
            .unwrap()
            .clone(),
        ..options.clone()
    };
    reduce_files(files, &["report".to_string()], &options).unwrap()
}

/// `staged` and the declaration it reads are both still there, with no patch touching them.
fn assert_staged_stays(result: &ProjectReduction) {
    let shown = serde_json::to_string_pretty(&result.to_json()).unwrap();
    for gone in ["p.d.staged", "p.raw.orders"] {
        assert!(
            !result.removed.iter().any(|e| e["model"] == gone),
            "{shown}"
        );
    }
    assert!(
        !result.files.iter().any(|f| f.action == "delete"
            && (f.path.ends_with("staged.sqlx") || f.path.ends_with("orders.sqlx"))),
        "{shown}"
    );
    assert!(result.verified, "{shown}");
}

fn check(report: &str, list: &str, entry: Value) {
    assert_staged_stays(&reduce(
        project(report),
        &ReduceOptions {
            compiled_graph: Some(graph(list, entry)),
            ..ReduceOptions::default()
        },
    ));
}

/// The compiled entry of a report that reads `staged`.
fn reading_staged(kind: &str) -> Value {
    json!({
        "type": kind,
        "query": "SELECT id FROM `p.d.staged`",
        "dependencyTargets": [target("d", "staged")],
    })
}

#[test]
fn an_incremental_table_keeps_what_its_helper_reads() {
    check(
        "config { type: \"incremental\" }\nSELECT id FROM ${helpers.staged(ctx)}\n",
        "tables",
        reading_staged("incremental"),
    );
}

#[test]
fn an_operations_script_keeps_what_its_helper_reads() {
    check(
        "config { type: \"operations\", hasOutput: true }\n\
         CREATE OR REPLACE TABLE ${self()} AS SELECT id FROM ${helpers.staged(ctx)}\n",
        "operations",
        json!({
            "queries": ["CREATE OR REPLACE TABLE `p.d.report` AS SELECT id FROM `p.d.staged`"],
            "hasOutput": true,
            "dependencyTargets": [target("d", "staged")],
        }),
    );
}

#[test]
fn a_table_that_is_not_a_single_query_keeps_what_its_helper_reads() {
    check(
        "config { type: \"table\" }\nSELECT id FROM ${helpers.staged(ctx)};\nSELECT 1 AS one\n",
        "tables",
        reading_staged("table"),
    );
}

#[test]
fn a_table_with_a_local_js_expression_keeps_what_its_helper_reads() {
    check(
        "config { type: \"table\" }\njs { const column = \"id\"; }\n\
         SELECT ${column} AS id FROM ${helpers.staged(ctx)}\n",
        "tables",
        reading_staged("table"),
    );
}

#[test]
fn a_table_with_a_constant_as_a_value_keeps_what_its_helper_reads() {
    check(
        "config { type: \"table\" }\n\
         SELECT id FROM ${helpers.staged(ctx)} WHERE id = '${constants.first}'\n",
        "tables",
        reading_staged("table"),
    );
}

#[test]
fn a_kept_query_keeps_what_only_the_graph_shows_it_reads() {
    check(
        "config { type: \"table\" }\nSELECT id FROM ${helpers.staged(ctx)}\n",
        "tables",
        reading_staged("table"),
    );
}

#[test]
fn a_kept_query_keeps_a_table_only_the_compiled_sql_names() {
    check(
        "config { type: \"incremental\" }\nSELECT id FROM ${helpers.staged(ctx)}\n",
        "tables",
        json!({"type": "incremental", "query": "SELECT id FROM `p.d.staged`"}),
    );
}

/// The control for the tests around it: with nothing hidden, `staged` is folded away.
#[test]
fn a_table_named_only_by_ref_is_still_folded() {
    let result = reduce(
        project("config { type: \"table\" }\nSELECT id FROM ${ref(\"staged\")}\n"),
        &ReduceOptions::default(),
    );
    assert!(result.verified, "{}", result.to_json());
    assert!(
        result.removed.iter().any(|e| e["model"] == "p.d.staged"),
        "{}",
        result.to_json()
    );
}

#[test]
fn a_table_named_both_by_ref_and_by_a_helper_is_not_folded() {
    check(
        "config { type: \"table\" }\n\
         SELECT a.id FROM ${ref(\"staged\")} AS a JOIN ${helpers.staged(ctx)} AS b ON a.id = b.id\n",
        "tables",
        json!({
            "type": "table",
            "query": "SELECT a.id FROM `p.d.staged` AS a JOIN `p.d.staged` AS b ON a.id = b.id",
            "dependencyTargets": [target("d", "staged")],
        }),
    );
}

#[test]
fn a_table_also_read_through_an_unevaluated_constant_is_not_folded() {
    let mut files = project(
        "config { type: \"table\" }\n\
         SELECT s.id FROM ${ref(\"staged\")} AS s, ${constants.staged} AS c\n",
    );
    // a name the files alone cannot work out
    files.insert(
        "includes/constants.js".into(),
        "const staged = require(\"crypto\").name([\"staged\"]);\nmodule.exports = { staged };\n"
            .into(),
    );
    assert_staged_stays(&reduce(
        files,
        &ReduceOptions {
            compiled_graph: Some(graph(
                "tables",
                json!({
                    "type": "table",
                    "query": "SELECT s.id FROM `p.d.staged` AS s, `p.d.staged` AS c",
                    "dependencyTargets": [target("d", "staged")],
                }),
            )),
            ..ReduceOptions::default()
        },
    ));
}

#[test]
fn a_dependency_declared_only_in_the_graph_is_kept() {
    check(
        "config { type: \"table\" }\nSELECT 1 AS id\n",
        "tables",
        json!({
            "type": "table", "query": "SELECT 1 AS id",
            "dependencyTargets": [target("d", "staged")],
        }),
    );
}

#[test]
fn a_graph_compiled_under_another_project_still_names_the_reads() {
    let other =
        |schema: &str, name: &str| json!({"database": "dev", "schema": schema, "name": name});
    let mut compiled = graph(
        "tables",
        json!({
            "type": "incremental", "query": "SELECT id FROM `dev.d.staged`",
            "dependencyTargets": [other("d", "staged")],
        }),
    );
    for list in ["tables", "declarations"] {
        for item in compiled[list].as_array_mut().unwrap() {
            item["target"]["database"] = json!("dev");
        }
    }
    assert_staged_stays(&reduce(
        project("config { type: \"incremental\" }\nSELECT id FROM ${helpers.staged(ctx)}\n"),
        &ReduceOptions {
            compiled_graph: Some(compiled),
            ..ReduceOptions::default()
        },
    ));
}

#[test]
fn a_pre_operation_keeps_the_table_it_reads() {
    assert_staged_stays(&reduce(
        project(
            "config { type: \"table\" }\nSELECT 1 AS id\n\
             pre_operations {\n  DECLARE latest DEFAULT (SELECT MAX(id) FROM ${ref(\"staged\")})\n}\n",
        ),
        &ReduceOptions::default(),
    ));
}

#[test]
fn a_post_operation_keeps_the_table_it_reads() {
    assert_staged_stays(&reduce(
        project(
            "config { type: \"table\" }\nSELECT 1 AS id\n\
             post_operations {\n  ASSERT (SELECT COUNT(*) FROM ${ref(\"staged\")}) > 0\n}\n",
        ),
        &ReduceOptions::default(),
    ));
}

#[test]
fn a_pinned_model_keeps_its_declared_dependency() {
    assert_staged_stays(&reduce(
        project("config { type: \"table\", dependencies: [\"staged\"] }\nSELECT 1 AS id\n"),
        &ReduceOptions {
            pin: vec!["report".to_string()],
            ..ReduceOptions::default()
        },
    ));
}

#[test]
fn an_incremental_model_keeps_its_declared_dependency() {
    assert_staged_stays(&reduce(
        project("config { type: \"incremental\", dependencies: [\"staged\"] }\nSELECT 1 AS id\n"),
        &ReduceOptions::default(),
    ));
}

#[test]
fn a_generated_file_keeps_what_only_the_graph_shows_it_reads() {
    let report =
        "-- @generated\nconfig { type: \"table\" }\nSELECT id FROM ${helpers.staged(ctx)}\n";
    check(report, "tables", reading_staged("table"));
}

#[test]
fn an_action_only_the_compiled_graph_lists_keeps_what_it_reads() {
    let mut compiled = graph(
        "tables",
        json!({"type": "table", "query": "SELECT 1 AS id"}),
    );
    compiled["tables"].as_array_mut().unwrap().push(json!({
        "target": target("d", "extra"), "type": "view", "fileName": "definitions/built.js",
        "query": "SELECT id FROM `p.d.staged`",
        "dependencyTargets": [target("d", "staged")],
    }));
    assert_staged_stays(&reduce(
        project("config { type: \"table\" }\nSELECT 1 AS id\n"),
        &ReduceOptions {
            compiled_graph: Some(compiled),
            ..ReduceOptions::default()
        },
    ));
}

#[test]
fn a_kept_javascript_action_keeps_what_it_reads() {
    let mut files = project("config { type: \"table\" }\nSELECT 1 AS id\n");
    files.insert(
        "definitions/extra.js".into(),
        "publish(\"extra\").query(ctx => `SELECT id FROM ${ctx.ref(\"staged\")}`);\n".into(),
    );
    let keep = ["report".to_string(), "extra".to_string()];
    let result = reduce_files(files, &keep, &ReduceOptions::default()).unwrap();
    assert_staged_stays(&result);
    assert!(
        !result.files.iter().any(|f| f.path.ends_with("extra.js")),
        "{}",
        result.patch()
    );
}

#[test]
fn a_hardcoded_short_name_keeps_the_table_it_reads() {
    assert_staged_stays(&reduce(
        project("config { type: \"table\" }\nSELECT id FROM d.staged\n"),
        &ReduceOptions::default(),
    ));
}

#[test]
fn a_reason_never_calls_a_surviving_reader_removed() {
    let result = reduce(
        project("config { type: \"table\" }\nSELECT id FROM ${ref(\"staged\")}\n"),
        &ReduceOptions::default(),
    );
    let json = result.to_json();
    let gone: Vec<&str> = result
        .removed
        .iter()
        .filter_map(|e| e["model"].as_str())
        .collect();
    for group in json["deletion_groups"].as_array().into_iter().flatten() {
        if group["reason"] == "unneeded_by_kept_outputs" {
            for item in group["items"].as_array().unwrap() {
                for reader in item["readers"].as_array().unwrap() {
                    assert!(gone.contains(&reader.as_str().unwrap()), "{json}");
                }
            }
        }
    }
    assert!(result.verified, "{json}");
}
