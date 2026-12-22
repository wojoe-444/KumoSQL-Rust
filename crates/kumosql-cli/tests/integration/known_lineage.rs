//! `--known-lineage` and the `known_lineage` key through the binary: tables that no SQL builds.

use kumosql_cli::Command;
use serde_json::{json, Value};

use crate::job_procedures::Folder;

const STATED: &str = "tables:
  ml.scores:
    columns:
      user_id: [shop.stg.user_id]
      score: [acme.shop.stg.amount]
";

/// A Python job builds `ml.scores` from `stg`, and `rpt` reads it.
fn project(name: &str) -> Folder {
    let folder = Folder::new(name);
    folder.write(
        "definitions/stg.sqlx",
        "config { type: \"table\" }\nselect user_id, amount from acme.raw.events\n",
    );
    folder.write(
        "definitions/rpt.sqlx",
        "config { type: \"table\" }\nselect user_id, score from acme.ml.scores\n",
    );
    folder.write("stated.yaml", STATED);
    folder
}

fn attached(table: &str, columns: usize, in_project: bool, read: bool) -> Value {
    json!({"table": table, "columns": columns, "in_project": in_project, "read": read})
}

/// `[status, reasons, sources]` of each column of `lineage`, by `table.column`.
fn rows(report: &Value) -> std::collections::BTreeMap<String, Value> {
    let name = |c: &Value| {
        format!(
            "{}.{}",
            c["node"].as_str().unwrap(),
            c["column"].as_str().unwrap()
        )
    };
    let rows = report["column_lineage"].as_array().unwrap().iter();
    rows.map(|row| {
        let sources: Vec<String> = row["sources"]
            .as_array()
            .unwrap()
            .iter()
            .map(name)
            .collect();
        (name(row), json!([row["status"], row["reasons"], sources]))
    })
    .collect()
}

#[test]
fn impact_goes_on_through_a_table_that_no_sql_builds() {
    let folder = project("stated-impact");
    let args = [".", "--target", "shop.stg.amount"];
    let plain = folder.report(Command::Impact, &args, &[]);
    assert_eq!(plain["affected"], json!([]));
    assert!(plain.get("known_lineage").is_none());

    folder.write(
        "stated.csv",
        "Table,Column,Source_Table,Source_Column\nml.scores,user_id,shop.stg,user_id\nml.scores,score,shop.stg,amount\n",
    );
    folder.write(
        "stated.jsonl",
        "{\"table\":\"acme.ml.scores\",\"column\":\"user_id\",\"source_table\":\"acme.shop.stg\",\"source_column\":\"user_id\"}\n{\"table\":\"acme.ml.scores\",\"column\":\"score\",\"source_table\":\"acme.shop.stg\",\"source_column\":\"amount\"}\n",
    );
    for file in ["stated.yaml", "stated.csv", "stated.jsonl"] {
        let report = folder.report(Command::Impact, &args, &["--known-lineage", file]);
        let affected: Vec<[&Value; 2]> = report["affected"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| [&m["model"], &m["owned"]])
            .collect();
        assert_eq!(
            json!(affected),
            json!([["acme.ml.scores", false], ["acme.shop.rpt", true]]),
            "{file}"
        );
        let edges = report["column_impact"]["edges"].as_array().unwrap();
        let sources: Vec<&Value> = edges.iter().map(|e| &e["source"]).collect();
        assert_eq!(
            json!(sources),
            json!(["known_lineage", "project"]),
            "{file}"
        );
        assert_eq!(
            report["known_lineage"],
            json!([attached("acme.ml.scores", 2, false, true)])
        );
    }
}

#[test]
fn what_is_not_stated_stays_unknown() {
    let folder = project("stated-partly");
    folder.write(
        "part.yaml",
        "tables: {ml.scores: {columns: {score: [shop.stg.amount], version: []}}, ml.typo: {columns: {x: [a.b.c]}}}",
    );
    folder.write(
        "definitions/every.sqlx",
        "config { type: \"table\" }\nselect * from acme.ml.scores\n",
    );
    let args = ["--project", ".", "--known-lineage", "part.yaml"];
    let report = folder.report(Command::Lineage, &args, &[]);
    assert_eq!(
        report["known_lineage"],
        json!([
            attached("acme.ml.scores", 2, false, true),
            attached("acme.ml.typo", 1, false, false)
        ])
    );
    let found = rows(&report);
    assert_eq!(
        found["acme.shop.rpt.user_id"],
        json!(["traced", ["not_stated"], ["acme.ml.scores.user_id"]])
    );
    assert_eq!(
        found["acme.ml.scores.version"],
        json!(["constant", ["filters_unknown"], []])
    );
    // the star is not the two stated columns
    assert_eq!(
        found["acme.shop.every.*"],
        json!(["unknown", ["unexpanded_star"], []])
    );
    assert_eq!(report["complete"], false);

    // a schema says which columns the table has
    folder.write(
        "schema.sql",
        "CREATE TABLE `acme.ml.scores` (user_id INT64, score FLOAT64, version STRING);",
    );
    let listed = rows(&folder.report(Command::Lineage, &args, &["--schema", "schema.sql"]));
    for column in ["user_id", "score", "version"] {
        assert_eq!(
            listed[&format!("acme.shop.every.{column}")][0],
            "traced",
            "{column}"
        );
    }
    assert!(!listed.contains_key("acme.ml.scores.*"));

    // a column that no stated one reads may feed one that is not stated
    let unknown = |all_columns: bool| {
        folder.write(
            "score.yaml",
            &format!(
                "tables: {{ml.scores: {{columns: {{score: [shop.stg.amount]}}, all_columns: {all_columns}}}}}"
            ),
        );
        let args = [".", "--target", "shop.stg.user_id"];
        let report = folder.report(Command::Impact, &args, &["--known-lineage", "score.yaml"]);
        assert_eq!(report["affected"], json!([]));
        let unknown = report["unknown"].as_array().unwrap().iter();
        unknown.map(|u| u["reason"].clone()).collect::<Vec<_>>()
    };
    let after = json!("downstream_of_unknown_reader");
    assert_eq!(unknown(false), [json!("not_stated"), after.clone(), after]);
    assert!(unknown(true).is_empty());
}

#[test]
fn a_statement_wins_over_the_sql_of_a_model() {
    let folder = project("stated-model");
    folder.write(
        "over.yaml",
        "tables:
  shop.stg:
    columns: {amount: [raw.paid.total]}
    filters: [{condition: kept, columns: [raw.paid.kept]}]
",
    );
    let more = ["--known-lineage", "over.yaml"];
    let report = folder.report(Command::Lineage, &["--project", "."], &more);
    assert_eq!(
        report["known_lineage"],
        json!([attached("acme.shop.stg", 1, true, false)])
    );
    let found = rows(&report);
    assert_eq!(
        found["acme.shop.stg.amount"],
        json!(["traced", [], ["acme.raw.paid.total"]])
    );
    assert_eq!(
        found["acme.shop.stg.user_id"],
        json!(["traced", [], ["acme.raw.events.user_id"]])
    );
    // the column of a stated filter breaks the table too
    let args = [".", "--target", "raw.paid.kept"];
    let impact = folder.report(Command::Impact, &args, &more);
    assert_eq!(impact["affected"][0]["model"], "acme.shop.stg");
    assert_eq!(impact["affected"][0]["via"], "condition_only");
}

#[test]
fn the_other_commands_and_the_config_key_use_it() {
    let folder = project("stated-commands");
    folder.write(
        "before.sql",
        "CREATE TABLE `acme.raw.events` (user_id INT64, amount INT64);",
    );
    folder.write(
        "after.sql",
        "CREATE TABLE `acme.raw.events` (user_id INT64);",
    );
    for path in ["workflow_settings.yaml", "definitions/rpt.sqlx"] {
        let text = std::fs::read_to_string(folder.0.join(path)).unwrap();
        folder.write(&format!("next/{path}"), &text);
    }
    folder.write(
        "next/definitions/stg.sqlx",
        "config { type: \"table\" }\nselect user_id, amount * 2 as amount from acme.raw.events\n",
    );
    folder.write("next/dataform.json", "{}");
    folder.write(
        "kumosql.yaml",
        "known_lineage: [stated.yaml]\nignore: [next]\n",
    );
    folder.write(
        "arguments.json",
        "{\"table\": \"shop.stg\", \"column\": \"amount\"}",
    );
    let runs: [(Command, &[&str], &str); 4] = [
        (
            Command::SchemaChange,
            &[".", "--before", "before.sql", "--after", "after.sql"],
            "acme.shop.rpt",
        ),
        (Command::ChangeReport, &[".", "next"], "shop.rpt"),
        (Command::CiCheck, &[".", "next"], "shop.rpt"),
        (Command::UnusedColumns, &["."], ""),
    ];
    let used = json!([attached("acme.ml.scores", 2, false, true)]);
    for (command, args, reached) in runs {
        let configured = folder.report(command, args, &["--config", "kumosql.yaml"]);
        assert_eq!(configured["known_lineage"], used, "{}", command.name());
        assert!(
            configured.to_string().contains(reached),
            "{}",
            command.name()
        );
        let without = folder.report(command, args, &["--no-config"]);
        assert!(without.get("known_lineage").is_none(), "{}", command.name());
    }
    let call = |more: &[&str]| {
        let args = [
            "mcp",
            "call",
            ".",
            "impact",
            "--arguments",
            "arguments.json",
        ];
        folder.output(&[&args[..], more].concat())
    };
    let answer = call(&["--known-lineage", "stated.yaml", "--no-config"]);
    assert_eq!(answer["known_lineage"], used);
    assert!(answer["result"].to_string().contains("rpt"), "{answer:#}");
    assert!(!call(&["--no-config"])["result"].to_string().contains("rpt"));

    let config = folder.report(Command::Config, &["--explain"], &[]);
    assert_eq!(config["settings"]["known_lineage"], json!(["stated.yaml"]));
    assert_eq!(config["origins"]["known_lineage"], "file");
    // a command that plans changes to the project sees the project only
    let graph = folder.report(Command::PipelineGraph, &["."], &[]);
    assert!(graph.get("known_lineage").is_none());
    folder.refused(&["reduce", ".", "--known-lineage", "stated.yaml"]);
}

#[test]
fn a_file_that_states_no_lineage_is_refused_without_its_text() {
    let folder = project("stated-bad");
    for (text, why) in [
        ("", "is not a `tables` mapping"),
        (
            "tables: {ml.s: {cols: {secret: []}}}",
            "is not a `tables` mapping",
        ),
        (
            "tables: {secret: {columns: {a: []}}}",
            "a table is not named",
        ),
        (
            "tables: {ml.s: {columns: {}}}",
            "states no column of `ml.s`",
        ),
        (
            "tables: {ml.s: {columns: {a: [secret.x]}}}",
            "`ml.s`: a source is not",
        ),
        (
            "tables: {ml.s: {columns: {a: ['(select secret).b.c']}}}",
            "`ml.s`: a source is not",
        ),
        (
            "tables: {ml.s: {columns: {a: [], A: []}}}",
            "states `ml.s.a` a second time",
        ),
        (
            "[{\"table\": \"a.b\", \"column\": \"c\", \"source_table\": \"secret.e\"}]",
            "row 1: ",
        ),
        (
            "[{\"column\": \"secret\"}]",
            "row 1: it needs a table and a column",
        ),
    ] {
        folder.write("bad.yaml", text);
        let args = [
            "impact",
            ".",
            "--target",
            "shop.stg",
            "--known-lineage",
            "bad.yaml",
        ];
        let refusal = folder.refused(&args);
        assert!(
            refusal.contains(why) && refusal.contains("bad.yaml"),
            "{text}: {refusal}"
        );
    }
    // two files may state different columns of one table, not the same one
    folder.write(
        "more.yaml",
        "tables: {acme.ml.scores: {columns: {rank: []}}}",
    );
    folder.write(
        "again.yaml",
        "tables: {acme.ml.scores: {columns: {score: []}}}",
    );
    let with = |second: &'static str| {
        let args = [
            "--target",
            "shop.stg.amount",
            "--known-lineage",
            "stated.yaml",
        ];
        [&["impact", "."][..], &args, &["--known-lineage", second]].concat()
    };
    assert_eq!(
        folder.output(&with("more.yaml"))["known_lineage"],
        json!([attached("acme.ml.scores", 3, false, true)])
    );
    let refusal = folder.refused(&with("again.yaml"));
    assert!(refusal.contains("a second time"), "{refusal}");
}
