//! Plan, apply and check a rename of tables across Dataform SQLX, scheduled-job SQL, Malloy,
//! notebooks, YAML, Markdown docs, generated files and Tableau workbooks (`.twb`, `.twbx`), from
//! the reference records of the asset index.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use kumosql_assets::asset_index::ingest as I;
use kumosql_assets::asset_index::rename::{
    self as R, apply_and_check, apply_plan, check, index_check, load_plan, make_plan, plan_check,
    read_pairs, render_apply, render_check, render_plan, resolve_pairs, CheckOptions, PlanOptions,
    KIND_ORDER,
};
use kumosql_assets::asset_index::AssetIndex;
use kumosql_assets::bi_workbook::{self as B, twbx};

const COMPILED: &str = "dataform/compiled/order_facts.sql";

fn repo_files() -> Vec<(&'static str, &'static str)> {
    vec![
        ("dataform/workflow_settings.yaml", "defaultProject: acme-core\ndefaultDataset: sales\n"),
        ("dataform/definitions/raw.sqlx", "config { type: \"declaration\", database: \"acme-core\", schema: \"raw\", name: \"orders_raw\" }\n"),
        ("dataform/definitions/orders.sqlx", "config { type: \"table\" }\nSELECT order_id, customer_id, amount FROM ${ref(\"orders_raw\")}\n"),
        (
            "dataform/definitions/dim_customers.sqlx",
            "config { type: \"table\", name: \"customers\" }\nSELECT customer_id, MAX(order_id) AS last_order FROM ${ref(\"orders\")} GROUP BY 1\n",
        ),
        (
            "dataform/definitions/order_facts.sqlx",
            "config { type: \"table\" }\nSELECT o.order_id, c.last_order FROM ${ref(\"orders\")} o JOIN ${ref(\"sales\", \"customers\")} c USING (customer_id)\n-- legacy: acme-core.sales.orders and sales.customers\n",
        ),
        (COMPILED, "SELECT o.order_id FROM `acme-core`.`sales`.`orders` o\n"),
        ("jobs/nightly.sql", "CREATE OR REPLACE TABLE `acme-core.marts.order_counts` AS\nSELECT customer_id, COUNT(*) AS n FROM `acme-core.sales.orders` GROUP BY 1;\n"),
        (
            "docs/tables.md",
            "# Tables\n\n## orders\n\nBuilt in [orders](../dataform/definitions/orders.sqlx); see also [the customers table](../dataform/definitions/dim_customers.sqlx).\nQuery `acme-core.sales.orders` or sales.customers; `customers` feeds reports.\nThe orders and the customers in a sentence are prose.\n",
        ),
        ("docs/catalog.yml", "tables:\n  - name: orders\n    columns:\n      - name: customers\n  - name: customers\n"),
        (
            "docs/orders.malloy",
            "source: orders is bigquery.table('acme-core.sales.orders') extend {\n  join_one: customers is bigquery.table('acme-core.sales.customers') on customer_id = customers.customer_id\n}\n",
        ),
    ]
}

fn notebook() -> String {
    serde_json::to_string_pretty(&json!({"nbformat": 4, "nbformat_minor": 5, "metadata": {}, "cells": [
        {"cell_type": "markdown", "metadata": {}, "source": ["Orders per customer, from sales.customers\n"]},
        {"cell_type": "code", "execution_count": 1, "metadata": {}, "outputs": [],
         "source": ["%%bigquery df\n", "SELECT COUNT(*) FROM `acme-core.sales.orders`\n"]},
    ]}))
    .unwrap()
}

const PAIRS: [&str; 4] = [
    "acme-core.sales.orders",
    "orders_v2",
    "sales.customers",
    "clients",
];

fn pairs(names: &[&str]) -> Vec<(String, String)> {
    names
        .chunks(2)
        .map(|c| (c[0].to_string(), c[1].to_string()))
        .collect()
}

fn write_files(folder: &Path, files: &[(&str, &str)]) {
    for (name, text) in files {
        let path = folder.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

struct Repo {
    _dir: tempfile::TempDir,
    base: PathBuf,
    repo: PathBuf,
    index: PathBuf,
}

fn build_with(files: &[(&str, &str)], notebook_too: bool) -> Repo {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    let repo = base.join("repo");
    write_files(&repo, files);
    if notebook_too {
        std::fs::write(repo.join("docs/analysis.ipynb"), notebook()).unwrap();
    }
    let path = base.join("assets.json");
    let mut index = AssetIndex::open(&path, None).unwrap();
    I::ingest_dataform(&mut index, &repo.join("dataform"), None, false, &[]).unwrap();
    if repo.join("jobs").is_dir() {
        I::ingest_sql_jobs(
            &mut index,
            &repo.join("jobs"),
            None,
            "acme-core",
            "",
            false,
            &[],
        )
        .unwrap();
    }
    if repo.join("docs").is_dir() {
        I::ingest_docs(&mut index, &repo.join("docs")).unwrap();
    }
    I::rescan_references(&mut index).unwrap();
    Repo {
        _dir: dir,
        base,
        repo,
        index: path,
    }
}

fn build() -> Repo {
    build_with(&repo_files(), true)
}

fn snapshot(folder: &Path) -> BTreeMap<String, Vec<u8>> {
    kumosql_assets::asset_index::references::files_under(folder)
        .into_iter()
        .map(|(path, relative)| (relative, std::fs::read(path).unwrap()))
        .collect()
}

fn read(repo: &Path, name: &str) -> String {
    String::from_utf8(std::fs::read(repo.join(name)).unwrap()).unwrap()
}

fn plan_of(repo: &Repo, names: &[&str], options: PlanOptions) -> Value {
    let index = AssetIndex::open_read_only(&repo.index).unwrap();
    make_plan(&index, &pairs(names), options).unwrap()
}

fn generated_too() -> PlanOptions {
    PlanOptions {
        edit_generated: true,
        ..PlanOptions::default()
    }
}

// --------------------------------------------------------------------------- one plan, one apply, a clean check

#[test]
fn a_rename_is_one_plan_one_apply_and_a_clean_check_across_sqlx_sql_malloy_notebooks_and_docs() {
    let repo = build();
    let before = snapshot(&repo.repo);
    let plan = plan_of(&repo, &PAIRS, generated_too());
    assert_eq!(snapshot(&repo.repo), before); // a plan writes nothing
    assert_eq!(plan["ready"], true, "{}", render_plan(&plan, 50));
    let news: Vec<&str> = plan["renames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["new"].as_str().unwrap())
        .collect();
    assert_eq!(
        news,
        ["acme-core.sales.orders_v2", "acme-core.sales.clients"]
    );
    let kinds: BTreeSet<&str> = plan["summary"]["by_kind"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    for kind in [
        "framework_ref",
        "qualified_name",
        "partial_name",
        "config_name",
        "yaml_name",
        "markdown_link",
        "markdown_heading",
        "markdown_code",
        "file_name",
        "generated",
    ] {
        assert!(kinds.contains(kind), "{kind} missing from {kinds:?}");
    }
    let groups: Vec<String> = plan["references"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            if r.get("generated").and_then(Value::as_bool) == Some(true) {
                "generated".to_string()
            } else {
                r["kind"].as_str().unwrap().to_string()
            }
        })
        .collect();
    let order = |g: &String| KIND_ORDER.iter().position(|k| k == g).unwrap_or(99);
    let mut sorted = groups.clone();
    sorted.sort_by_key(order);
    assert_eq!(groups, sorted); // sorted by kind, generated files last
    let text = render_plan(&plan, 50);
    assert!(
        text.contains("READY")
            && text.contains("framework references")
            && text.contains("file names")
    );
    assert!(plan["files"]
        .as_array()
        .unwrap()
        .iter()
        .all(|f| f["sha256"].as_str().unwrap().len() == 64));
    let renamed: Vec<&str> = plan["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["rename_to"].as_str())
        .map(|p| p.rsplit('/').next().unwrap())
        .collect();
    assert_eq!(renamed, ["orders_v2.sqlx"]);

    let (result, checked, code) = apply_and_check(&plan, CheckOptions::default());
    let text = render_apply(&result, &plan);
    assert_eq!(
        code,
        R::EXIT_OK,
        "{text}\n{}",
        render_check(checked.as_ref().unwrap(), 50)
    );
    assert!(
        text.contains("APPLIED:") && text.contains("1 renamed"),
        "{text}"
    );
    let r = &repo.repo;
    assert!(!r.join("dataform/definitions/orders.sqlx").exists());
    assert_eq!(
        read(r, "dataform/definitions/orders_v2.sqlx"),
        repo_files()[2].1
    );
    assert_eq!(
        read(r, "dataform/definitions/dim_customers.sqlx"),
        "config { type: \"table\", name: \"clients\" }\nSELECT customer_id, MAX(order_id) AS last_order FROM ${ref(\"orders_v2\")} GROUP BY 1\n"
    );
    assert_eq!(
        read(r, "dataform/definitions/order_facts.sqlx"),
        "config { type: \"table\" }\nSELECT o.order_id, c.last_order FROM ${ref(\"orders_v2\")} o JOIN ${ref(\"sales\", \"clients\")} c USING (customer_id)\n-- legacy: acme-core.sales.orders_v2 and sales.clients\n"
    );
    assert_eq!(
        read(r, COMPILED),
        "SELECT o.order_id FROM `acme-core`.`sales`.`orders_v2` o\n"
    );
    assert_eq!(
        read(r, "jobs/nightly.sql"),
        "CREATE OR REPLACE TABLE `acme-core.marts.order_counts` AS\nSELECT customer_id, COUNT(*) AS n FROM `acme-core.sales.orders_v2` GROUP BY 1;\n"
    );
    assert_eq!(
        read(r, "docs/tables.md"),
        "# Tables\n\n## orders_v2\n\nBuilt in [orders_v2](../dataform/definitions/orders_v2.sqlx); see also [the customers table](../dataform/definitions/dim_customers.sqlx).\nQuery `acme-core.sales.orders_v2` or sales.clients; `clients` feeds reports.\nThe orders and the customers in a sentence are prose.\n"
    );
    // a column named like a table is not a reference
    assert_eq!(
        read(r, "docs/catalog.yml"),
        "tables:\n  - name: orders_v2\n    columns:\n      - name: customers\n  - name: clients\n"
    );
    assert_eq!(
        read(r, "docs/orders.malloy"),
        "source: orders is bigquery.table('acme-core.sales.orders_v2') extend {\n  join_one: customers is bigquery.table('acme-core.sales.clients') on customer_id = customers.customer_id\n}\n"
    );
    let notebook = read(r, "docs/analysis.ipynb");
    assert!(
        notebook.contains("`acme-core.sales.orders_v2`") && notebook.contains("from sales.clients"),
        "{notebook}"
    );
    serde_json::from_str::<Value>(&notebook).unwrap(); // still a notebook

    // the check doubles as a CI check: from the plan, from the names and the index, and from the names alone
    assert_eq!(
        plan_check(&plan, &[], CheckOptions::default()).unwrap()["passed"],
        true
    );
    let index = AssetIndex::open_read_only(&repo.index).unwrap();
    assert_eq!(
        index_check(&index, &pairs(&PAIRS), &[], CheckOptions::default()).unwrap()["passed"],
        true
    );
    let renames = resolve_pairs(None, &pairs(&PAIRS), None, false).unwrap();
    assert_eq!(
        check(
            &renames,
            std::slice::from_ref(&repo.repo),
            &[],
            &[],
            CheckOptions::default()
        )["passed"],
        true
    );
    drop(index);
    let mut refreshed = AssetIndex::open(&repo.index, None).unwrap();
    let results = I::refresh(&mut refreshed).unwrap();
    assert!(results.iter().all(|r| r["status"] == "read"), "{results:?}");
    let defined: BTreeSet<&String> = refreshed
        .data
        .definitions
        .values()
        .map(|d| &d.asset)
        .collect();
    assert!(
        defined.contains(&"acme-core.sales.orders_v2".to_string())
            && !defined.contains(&"acme-core.sales.orders".to_string())
    );
    assert!(refreshed
        .data
        .refs
        .iter()
        .all(|r| r.asset != "acme-core.sales.orders"));
    assert_eq!(
        index_check(&refreshed, &pairs(&PAIRS), &[], CheckOptions::default()).unwrap()["passed"],
        true
    ); // and the refreshed index agrees
}

#[test]
fn the_check_fails_while_any_old_reference_is_left() {
    let repo = build();
    let plan = plan_of(&repo, &PAIRS, generated_too());
    assert_eq!(
        apply_and_check(&plan, CheckOptions::default()).2,
        R::EXIT_OK
    );
    std::fs::write(
        repo.repo.join("jobs/late.sql"),
        "select * from ${ref(\"orders\")} join `acme-core.sales.orders` using (id)\n",
    )
    .unwrap();
    let result = plan_check(&plan, &[], CheckOptions::default()).unwrap();
    assert_eq!(result["passed"], false);
    let left: BTreeSet<(String, String, String)> = result["left"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            (
                i["path"].as_str().unwrap().to_string(),
                i["kind"].as_str().unwrap().to_string(),
                i["should_be"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        left,
        [
            (
                "late.sql".to_string(),
                "framework_ref".to_string(),
                "ref(\"orders_v2\")".to_string()
            ),
            (
                "late.sql".to_string(),
                "qualified_name".to_string(),
                "`acme-core.sales.orders_v2`".to_string()
            ),
        ]
        .into_iter()
        .collect()
    );
    let text = render_check(&result, 50);
    assert!(
        text.contains("CHECK FAILED") && text.contains("late.sql:1:"),
        "{text}"
    );
}

// -------------------------------------------------------------------------------------------- safety

#[test]
fn a_file_changed_after_the_plan_refuses_the_whole_apply() {
    let repo = build();
    let plan = plan_of(&repo, &PAIRS, PlanOptions::default());
    let changed = repo.repo.join("jobs/nightly.sql");
    let mut text = read(&repo.repo, "jobs/nightly.sql");
    text.push_str("-- edited by someone else\n");
    std::fs::write(&changed, &text).unwrap();
    let before = snapshot(&repo.repo);
    let result = apply_plan(&plan);
    let shown = render_apply(&result, &plan);
    assert!(
        shown.contains("REFUSED: nothing was written")
            && shown.contains("nightly.sql: changed since the plan was made"),
        "{shown}"
    );
    assert_eq!(snapshot(&repo.repo), before); // not one file written, not one renamed
                                              // the index still has the old hash
    let again = plan_of(&repo, &PAIRS, PlanOptions::default());
    assert_eq!(again["ready"], false);
    let shown = render_plan(&again, 50);
    assert!(
        shown.contains("NOT READY") && shown.contains("changed since the index read it"),
        "{shown}"
    );
    // read the files again, plan and apply: the edit by someone else is kept
    let mut index = AssetIndex::open(&repo.index, None).unwrap();
    I::rescan_references(&mut index).unwrap();
    let plan = make_plan(&index, &pairs(&PAIRS), generated_too()).unwrap();
    assert_eq!(
        apply_and_check(&plan, CheckOptions::default()).2,
        R::EXIT_OK
    );
    assert!(read(&repo.repo, "jobs/nightly.sql")
        .ends_with("`acme-core.sales.orders_v2` GROUP BY 1;\n-- edited by someone else\n"));
}

#[test]
fn a_file_rename_never_replaces_an_existing_file() {
    let repo = build();
    let plan = plan_of(
        &repo,
        &["acme-core.sales.orders", "orders_v2"],
        PlanOptions::default(),
    );
    std::fs::write(
        repo.repo.join("dataform/definitions/orders_v2.sqlx"),
        "-- someone else's file\n",
    )
    .unwrap();
    let before = snapshot(&repo.repo);
    let result = apply_plan(&plan);
    assert!(render_apply(&result, &plan).contains("a file of that name exists"));
    assert_eq!(snapshot(&repo.repo), before);
    let plan = plan_of(
        &repo,
        &["acme-core.sales.orders", "orders_v2"],
        PlanOptions::default(),
    );
    assert_eq!(plan["ready"], false);
    assert!(plan["refused"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["reason"].as_str().unwrap().contains("already exists")));
    let actions: Vec<&str> = plan["references"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["kind"] == "file_name")
        .map(|r| r["action"].as_str().unwrap())
        .collect();
    assert_eq!(actions, ["conflict"]);
}

#[test]
fn byte_order_marks_and_crlf_line_ends_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    write_files(
        &repo,
        &[(
            "dataform/workflow_settings.yaml",
            "defaultProject: acme-core\ndefaultDataset: sales\n",
        )],
    );
    std::fs::create_dir_all(repo.join("dataform/definitions")).unwrap();
    let orders = b"\xef\xbb\xbfconfig { type: \"table\" }\r\nSELECT 1 AS id\r\n".to_vec();
    std::fs::write(repo.join("dataform/definitions/orders.sqlx"), &orders).unwrap();
    std::fs::write(
        repo.join("dataform/definitions/report.sqlx"),
        b"\xef\xbb\xbfconfig { type: \"view\" }\r\n-- r\xc3\xa9sum\xc3\xa9\r\nSELECT id FROM ${ref(\"orders\")}\r\n",
    )
    .unwrap();
    let path = dir.path().join("assets.json");
    let mut index = AssetIndex::open(&path, None).unwrap();
    I::ingest_dataform(&mut index, &repo.join("dataform"), None, false, &[]).unwrap();
    I::rescan_references(&mut index).unwrap();
    let plan = make_plan(
        &index,
        &pairs(&["sales.orders", "orders_v2"]),
        PlanOptions::default(),
    )
    .unwrap();
    assert_eq!(
        apply_and_check(&plan, CheckOptions::default()).2,
        R::EXIT_OK,
        "{}",
        render_plan(&plan, 50)
    );
    assert_eq!(
        std::fs::read(repo.join("dataform/definitions/report.sqlx")).unwrap(),
        b"\xef\xbb\xbfconfig { type: \"view\" }\r\n-- r\xc3\xa9sum\xc3\xa9\r\nSELECT id FROM ${ref(\"orders_v2\")}\r\n"
    );
    assert_eq!(
        std::fs::read(repo.join("dataform/definitions/orders_v2.sqlx")).unwrap(),
        orders
    );
}

#[test]
fn a_new_name_that_contains_another_old_name_is_renamed_once() {
    let repo = build();
    let names = [
        "acme-core.sales.orders",
        "customers_by_order",
        "acme-core.sales.customers",
        "clients",
    ];
    let plan = plan_of(&repo, &names, PlanOptions::default());
    assert_eq!(apply_plan(&plan)["applied"], true);
    let facts = read(&repo.repo, "dataform/definitions/order_facts.sqlx");
    assert!(
        facts.contains("${ref(\"customers_by_order\")} o JOIN ${ref(\"sales\", \"clients\")}"),
        "{facts}"
    );
    assert!(facts.contains("-- legacy: acme-core.sales.customers_by_order and sales.clients\n"));
    let roots: Vec<PathBuf> = plan["roots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| PathBuf::from(r.as_str().unwrap()))
        .collect();
    let renames = resolve_pairs(None, &pairs(&names), None, false).unwrap();
    assert_eq!(
        check(
            &renames,
            &roots,
            &[],
            &[],
            CheckOptions {
                ignore_generated: true,
                ..CheckOptions::default()
            }
        )["passed"],
        true
    );
}

#[test]
fn an_unready_plan_is_never_applied() {
    let result = apply_plan(
        &json!({"ready": false, "refused": [{"reason": "stale"}], "files": [{"file": "x"}]}),
    );
    assert_eq!(result["applied"], false);
    assert_eq!(result["refused"], json!([{"reason": "stale"}]));
    assert_eq!(result["written"], json!([]));
}

// ---------------------------------------------------------------------------- what a plan leaves alone

#[test]
fn generated_files_are_left_to_regenerate_and_the_check_says_so() {
    let repo = build();
    let plan = plan_of(&repo, &PAIRS, PlanOptions::default());
    let generated: Vec<&Value> = plan["references"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r.get("generated").and_then(Value::as_bool) == Some(true))
        .collect();
    assert!(!generated.is_empty());
    assert!(generated.iter().all(|r| r["action"] == "regenerate"));
    let (result, checked, code) = apply_and_check(&plan, CheckOptions::default());
    assert_eq!(code, R::EXIT_LEFT);
    let text = format!(
        "{}\n{}",
        render_apply(&result, &plan),
        render_check(checked.as_ref().unwrap(), 50)
    );
    assert!(
        text.contains("to regenerate")
            && text.contains("in generated files (1)")
            && text.contains("regenerate the generated files"),
        "{text}"
    );
    assert_eq!(
        read(&repo.repo, COMPILED),
        "SELECT o.order_id FROM `acme-core`.`sales`.`orders` o\n"
    ); // not edited by hand
    assert_eq!(
        plan_check(
            &plan,
            &[],
            CheckOptions {
                ignore_generated: true,
                ..CheckOptions::default()
            }
        )
        .unwrap()["passed"],
        true
    );
    std::fs::write(
        repo.repo.join(COMPILED),
        "SELECT o.order_id FROM `acme-core`.`sales`.`orders_v2` o\n",
    )
    .unwrap(); // what compile writes
    assert_eq!(
        plan_check(&plan, &[], CheckOptions::default()).unwrap()["passed"],
        true
    );
}

fn ambiguous_files() -> Vec<(&'static str, &'static str)> {
    vec![
        ("dataform/workflow_settings.yaml", "defaultProject: acme-core\ndefaultDataset: sales\n"),
        ("dataform/definitions/orders.sqlx", "config { type: \"table\" }\nSELECT 1 AS id\n"),
        ("dataform/definitions/archive_orders.sqlx", "config { type: \"table\", schema: \"archive\", name: \"orders\" }\nSELECT 2 AS id\n"),
        ("dataform/definitions/report.sqlx", "config { type: \"view\" }\nSELECT * FROM ${ref(\"orders\")} JOIN `acme-core.sales.orders` USING (id)\n"),
    ]
}

#[test]
fn a_reference_that_may_name_another_table_is_left_unless_asked() {
    let repo = build_with(&ambiguous_files(), false);
    let plan = plan_of(
        &repo,
        &["acme-core.sales.orders", "orders_v2"],
        PlanOptions::default(),
    );
    let actions: BTreeMap<(String, String), &Value> = plan["references"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                (
                    r["path"].as_str().unwrap().to_string(),
                    r["kind"].as_str().unwrap().to_string(),
                ),
                r,
            )
        })
        .collect();
    let reference = actions[&(
        "definitions/report.sqlx".to_string(),
        "framework_ref".to_string(),
    )];
    assert_eq!(reference["action"], "ambiguous");
    assert_eq!(
        reference["may_also_name"],
        json!(["acme-core.archive.orders"])
    );
    assert!(reference["reason"]
        .as_str()
        .unwrap()
        .contains("--include-ambiguous"));
    assert_eq!(
        actions[&(
            "definitions/report.sqlx".to_string(),
            "qualified_name".to_string()
        )]["action"],
        "edit"
    );
    assert_eq!(
        actions[&(
            "definitions/orders.sqlx".to_string(),
            "file_name".to_string()
        )]["action"],
        "rename_file"
    ); // the file that defines it names it
    assert!(!actions.contains_key(&(
        "definitions/archive_orders.sqlx".to_string(),
        "config_name".to_string()
    ))); // that name: is the other table's
    let (_, checked, code) = apply_and_check(&plan, CheckOptions::default());
    assert_eq!(code, R::EXIT_OK);
    assert!(render_check(checked.as_ref().unwrap(), 50).contains("ambiguous (not counted")); // listed, and not a failure
    assert_eq!(
        read(&repo.repo, "dataform/definitions/report.sqlx"),
        "config { type: \"view\" }\nSELECT * FROM ${ref(\"orders\")} JOIN `acme-core.sales.orders_v2` USING (id)\n"
    );
    assert_eq!(
        read(&repo.repo, "dataform/definitions/archive_orders.sqlx"),
        ambiguous_files()[2].1
    );
}

#[test]
fn include_ambiguous_renames_them_too() {
    let repo = build_with(&ambiguous_files(), false);
    let options = PlanOptions {
        include_ambiguous: true,
        ..PlanOptions::default()
    };
    let plan = plan_of(&repo, &["acme-core.sales.orders", "orders_v2"], options);
    assert_eq!(
        apply_and_check(&plan, CheckOptions::default()).2,
        R::EXIT_OK
    );
    assert!(read(&repo.repo, "dataform/definitions/report.sqlx").contains("${ref(\"orders_v2\")}"));
}

#[test]
fn a_dataset_move_edits_qualified_names_keeps_bare_ones_and_names_the_definition() {
    let repo = build();
    let plan = plan_of(
        &repo,
        &["acme-core.sales.orders", "acme-core.archive.orders"],
        generated_too(),
    );
    let kept: BTreeSet<&str> = plan["references"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| {
            ["framework_ref", "file_name", "markdown_heading"]
                .contains(&r["kind"].as_str().unwrap())
        })
        .map(|r| r["action"].as_str().unwrap())
        .collect();
    assert_eq!(kept, ["keep"].into_iter().collect());
    let by_hand: Vec<(String, String)> = plan["check_by_hand"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["path"].as_str().unwrap_or("").to_string(),
                c["table"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        by_hand,
        [(
            "definitions/orders.sqlx".to_string(),
            "acme-core.sales.orders".to_string()
        )]
    );
    assert_eq!(apply_plan(&plan)["applied"], true);
    assert!(read(&repo.repo, "docs/tables.md").contains("Query `acme-core.archive.orders`"));
    assert!(read(&repo.repo, "docs/tables.md").contains("## orders\n")); // a bare name reads the same after a dataset move
    let roots: Vec<PathBuf> = plan["roots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| PathBuf::from(r.as_str().unwrap()))
        .collect();
    let renames = resolve_pairs(
        None,
        &pairs(&["acme-core.sales.orders", "acme-core.archive.orders"]),
        None,
        false,
    )
    .unwrap();
    assert_eq!(
        check(&renames, &roots, &[], &[], CheckOptions::default())["passed"],
        true
    );
}

#[test]
fn markdown_links_follow_the_file_they_point_to() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    write_files(
        &repo,
        &[
            ("dataform/workflow_settings.yaml", "defaultProject: acme-core\ndefaultDataset: sales\n"),
            ("dataform/definitions/orders.sqlx", "config { type: \"table\" }\nSELECT 1 AS id\n"),
            ("docs/specs/orders.pdf", "%PDF-1.4\n"),
            (
                "docs/index.md",
                "[orders](../dataform/definitions/orders.sqlx)\n[the spec](specs/orders.pdf)\n[old page](wiki/orders.md)\n[console](https://console.example.com/acme-core.sales.orders)\n",
            ),
        ],
    );
    let path = dir.path().join("assets.json");
    let mut index = AssetIndex::open(&path, None).unwrap();
    I::ingest_dataform(&mut index, &repo.join("dataform"), None, false, &[]).unwrap();
    I::ingest_docs(&mut index, &repo.join("docs")).unwrap();
    I::rescan_references(&mut index).unwrap();
    let plan = make_plan(
        &index,
        &pairs(&["acme-core.sales.orders", "orders_v2"]),
        PlanOptions::default(),
    )
    .unwrap();
    let links: BTreeMap<(u64, u64), &Value> = plan["references"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["kind"] == "markdown_link")
        .map(|r| ((r["line"].as_u64().unwrap(), r["col"].as_u64().unwrap()), r))
        .collect();
    assert_eq!(links[&(1, 2)]["action"], "edit");
    assert_eq!(links[&(1, 34)]["action"], "edit"); // the text, and the target of a renamed file
    assert_eq!(links[&(2, 18)]["action"], "keep"); // an existing file that keeps its name
    assert!(links[&(2, 18)]["reason"]
        .as_str()
        .unwrap()
        .contains("does not rename"));
    assert_eq!(links[&(3, 17)]["action"], "edit"); // not a file here
    assert_eq!(links[&(4, 39)]["action"], "keep");
    assert!(links[&(4, 39)]["reason"].as_str().unwrap().contains("URL"));
    assert_eq!(apply_plan(&plan)["applied"], true);
    assert_eq!(
        read(&repo, "docs/index.md"),
        "[orders_v2](../dataform/definitions/orders_v2.sqlx)\n[the spec](specs/orders.pdf)\n[old page](wiki/orders_v2.md)\n[console](https://console.example.com/acme-core.sales.orders)\n"
    );
    let renames = resolve_pairs(
        None,
        &pairs(&["acme-core.sales.orders", "orders_v2"]),
        None,
        false,
    )
    .unwrap();
    assert_eq!(
        check(
            &renames,
            std::slice::from_ref(&repo),
            &[],
            &[],
            CheckOptions::default()
        )["passed"],
        true
    );
}

// ------------------------------------------------------------------------------------- workbooks

fn workbook_fixture() -> Vec<u8> {
    std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sales_overview.twb"))
        .unwrap()
}

fn package(path: &Path) {
    let mut archive = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    let deflated = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    let stored =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    archive.start_file("Sales.twb", deflated).unwrap();
    archive.write_all(&workbook_fixture()).unwrap();
    archive
        .start_file("Data/Extracts/orders.hyper", stored)
        .unwrap();
    archive
        .write_all(&(0..4096u32).map(|i| (i % 251) as u8).collect::<Vec<_>>())
        .unwrap();
    archive.finish().unwrap();
}

struct Books {
    _dir: tempfile::TempDir,
    base: PathBuf,
    twb: PathBuf,
    twbx: PathBuf,
    index: PathBuf,
}

fn books() -> Books {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    let folder = base.join("books");
    std::fs::create_dir_all(&folder).unwrap();
    let twb = folder.join("sales_overview.twb");
    std::fs::write(&twb, workbook_fixture()).unwrap();
    let twbx = folder.join("Sales.twbx");
    package(&twbx);
    write_files(
        &base.join("docs"),
        &[("orders.md", "Read from acme-analytics.sales.orders.\n")],
    );
    let index = base.join("assets.json");
    let mut opened = AssetIndex::open(&index, None).unwrap();
    I::ingest_workbooks(&mut opened, &[folder]).unwrap();
    I::ingest_docs(&mut opened, &base.join("docs")).unwrap();
    I::rescan_references(&mut opened).unwrap();
    Books {
        _dir: dir,
        base,
        twb,
        twbx,
        index,
    }
}

const WORKBOOK_PAIRS: [&str; 2] = ["acme-analytics.sales.orders", "orders_v2"];

#[test]
fn workbook_data_sources_are_routed_to_workbook_patch_by_default() {
    let b = books();
    let index = AssetIndex::open_read_only(&b.index).unwrap();
    let plan = make_plan(&index, &pairs(&WORKBOOK_PAIRS), PlanOptions::default()).unwrap();
    assert!(
        render_plan(&plan, 50).contains("BI workbook data sources (2)"),
        "{}",
        render_plan(&plan, 50)
    );
    let routed = plan["workbooks"].as_array().unwrap();
    assert_eq!(routed.len(), 2);
    assert!(routed.iter().all(|w| w["datasource"] == "Orders (sales)"));
    assert!(routed[0]["command"]
        .as_str()
        .unwrap()
        .ends_with("swap-datasource \"Orders (sales)\" --table acme-analytics.sales.orders=acme-analytics.sales.orders_v2 --apply"));
    let (twb, twbx) = (
        std::fs::read(&b.twb).unwrap(),
        std::fs::read(&b.twbx).unwrap(),
    );
    let (result, checked, code) = apply_and_check(&plan, CheckOptions::default());
    assert_eq!(code, R::EXIT_LEFT);
    assert!(render_check(checked.as_ref().unwrap(), 50)
        .contains("workbook data sources still reading an old table (2)"));
    assert_eq!(result["patched"], json!([]));
    assert_eq!(std::fs::read(&b.twb).unwrap(), twb); // never edited without --edit-workbooks
    assert_eq!(std::fs::read(&b.twbx).unwrap(), twbx);
    assert_eq!(
        std::fs::read_to_string(b.base.join("docs/orders.md")).unwrap(),
        "Read from acme-analytics.sales.orders_v2.\n"
    );
    assert_eq!(
        plan_check(
            &plan,
            &[],
            CheckOptions {
                ignore_workbooks: true,
                ..CheckOptions::default()
            }
        )
        .unwrap()["passed"],
        true
    );
}

#[test]
fn edit_workbooks_patches_twb_and_twbx_through_the_verified_patch_and_the_check_passes() {
    let b = books();
    let index = AssetIndex::open_read_only(&b.index).unwrap();
    let options = PlanOptions {
        edit_workbooks: true,
        ..PlanOptions::default()
    };
    let plan = make_plan(&index, &pairs(&WORKBOOK_PAIRS), options).unwrap();
    assert_eq!(plan["ready"], true, "{}", render_plan(&plan, 50));
    let patches = plan["workbook_patches"].as_array().unwrap();
    assert_eq!(patches.len(), 2);
    assert!(patches
        .iter()
        .all(|p| p["sha256"] != p["sha256_after"] && p["values_changed"].as_u64().unwrap() >= 1));
    let actions: BTreeSet<&str> = plan["references"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["kind"] == "workbook_relation")
        .map(|r| r["action"].as_str().unwrap())
        .collect();
    assert_eq!(actions, ["patch_workbook"].into_iter().collect());
    let before_twbx = std::fs::read(&b.twbx).unwrap();
    let (result, checked, code) = apply_and_check(&plan, CheckOptions::default());
    assert_eq!(
        code,
        R::EXIT_OK,
        "{}\n{}",
        render_apply(&result, &plan),
        render_check(checked.as_ref().unwrap(), 50)
    );
    assert_eq!(result["patched"].as_array().unwrap().len(), 2);
    // the .twb: only the relation's table changed, at its exact span
    let after = std::fs::read(&b.twb).unwrap();
    let old: Vec<&[u8]> = workbook_fixture()
        .split(|&c| c == b'\n')
        .map(|l| l.to_vec())
        .collect::<Vec<_>>()
        .iter()
        .map(|_| &b""[..])
        .collect();
    drop(old);
    let changed: Vec<(String, String)> = String::from_utf8(workbook_fixture())
        .unwrap()
        .lines()
        .zip(String::from_utf8(after.clone()).unwrap().lines())
        .filter(|(a, b)| a != b)
        .map(|(a, b)| (a.trim().to_string(), b.trim().to_string()))
        .collect();
    assert_eq!(changed.len(), 1, "{changed:?}");
    assert!(changed[0]
        .1
        .contains("table='[acme-analytics.sales].[orders_v2]'"));
    let view = B::read_workbook(&after, "x.twb").unwrap().view();
    assert!(B::tables_read(&view)
        .iter()
        .flat_map(|e| &e.tables)
        .any(|t| t.table == "acme-analytics.sales.orders_v2"));
    // the .twbx: the extract member is byte for byte the same
    let after_twbx = std::fs::read(&b.twbx).unwrap();
    let old_members = twbx::raw_members(&before_twbx).unwrap();
    let new_members = twbx::raw_members(&after_twbx).unwrap();
    assert_eq!(old_members[1], new_members[1]);
    assert_ne!(old_members[0], new_members[0]);
    assert_eq!(
        plan_check(&plan, &[], CheckOptions::default()).unwrap()["passed"],
        true
    );
}

#[test]
fn a_workbook_changed_after_the_plan_refuses_the_apply() {
    let b = books();
    let index = AssetIndex::open_read_only(&b.index).unwrap();
    let options = PlanOptions {
        edit_workbooks: true,
        ..PlanOptions::default()
    };
    let plan = make_plan(&index, &pairs(&WORKBOOK_PAIRS), options).unwrap();
    let mut data = std::fs::read(&b.twb).unwrap();
    data.extend_from_slice(b"\n");
    std::fs::write(&b.twb, &data).unwrap();
    let docs_before = std::fs::read(b.base.join("docs/orders.md")).unwrap();
    let result = apply_plan(&plan);
    assert_eq!(result["applied"], false);
    assert!(render_apply(&result, &plan).contains("changed since the plan was made"));
    assert_eq!(std::fs::read(&b.twb).unwrap(), data);
    assert_eq!(
        std::fs::read(b.base.join("docs/orders.md")).unwrap(),
        docs_before
    ); // nothing else was written either
}

#[test]
fn a_workbook_self_join_with_duplicate_relations_is_patched_once_and_accepts_duplicate_entries() {
    let original_xml = String::from_utf8(workbook_fixture()).unwrap();
    let custom_sql_start = original_xml
        .find(
            "<relation connection='bigquery.1m3v0f50x1mtbo1d4k6pq0t5o5s4' name='Customer Segments'",
        )
        .unwrap();
    let custom_sql_end = original_xml[custom_sql_start..]
        .find("</relation>")
        .map(|off| custom_sql_start + off + "</relation>".len())
        .unwrap();
    let mut self_join_xml = String::new();
    self_join_xml.push_str(&original_xml[..custom_sql_start]);
    self_join_xml.push_str(
        "<relation connection='bigquery.1m3v0f50x1mtbo1d4k6pq0t5o5s4' name='orders_prev' table='[acme-analytics.sales].[orders]' type='table' />",
    );
    self_join_xml.push_str(&original_xml[custom_sql_end..]);

    let make_self_join_repo = || {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().to_path_buf();
        let folder = base.join("books");
        std::fs::create_dir_all(&folder).unwrap();
        let twb = folder.join("self_join.twb");
        std::fs::write(&twb, &self_join_xml).unwrap();
        let index = base.join("assets.json");
        let mut opened = AssetIndex::open(&index, None).unwrap();
        I::ingest_workbooks(&mut opened, &[folder]).unwrap();
        I::rescan_references(&mut opened).unwrap();
        (dir, twb, index)
    };

    let options = PlanOptions {
        edit_workbooks: true,
        ..PlanOptions::default()
    };

    // 1. Fresh plan deduplicates workbook_patches[0]["patches"] and apply updates both relations.
    let (_dir1, twb1, index1) = make_self_join_repo();
    let opened1 = AssetIndex::open_read_only(&index1).unwrap();
    let plan1 = make_plan(&opened1, &pairs(&WORKBOOK_PAIRS), options).unwrap();
    assert_eq!(plan1["ready"], true, "{}", render_plan(&plan1, 50));
    let patches = plan1["workbook_patches"][0]["patches"].as_array().unwrap();
    assert_eq!(
        patches.len(),
        1,
        "expected deduplicated patches: {patches:?}"
    );
    let applied1 = apply_plan(&plan1);
    assert_eq!(
        applied1["applied"],
        true,
        "{}",
        render_apply(&applied1, &plan1)
    );
    assert_eq!(applied1["refused"], json!([]));
    let after1 = std::fs::read_to_string(&twb1).unwrap();
    assert_eq!(
        after1
            .matches("table='[acme-analytics.sales].[orders_v2]'")
            .count(),
        2
    );
    assert!(!after1.contains("table='[acme-analytics.sales].[orders]'"));

    // 2. Plan whose workbook_patches[0]["patches"] explicitly contains duplicates still applies cleanly.
    let (_dir2, twb2, index2) = make_self_join_repo();
    let opened2 = AssetIndex::open_read_only(&index2).unwrap();
    let mut plan2 = make_plan(&opened2, &pairs(&WORKBOOK_PAIRS), options).unwrap();
    assert_eq!(plan2["ready"], true, "{}", render_plan(&plan2, 50));
    let dup = plan2["workbook_patches"][0]["patches"][0].clone();
    plan2["workbook_patches"][0]["patches"]
        .as_array_mut()
        .unwrap()
        .push(dup);
    assert_eq!(
        plan2["workbook_patches"][0]["patches"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let applied2 = apply_plan(&plan2);
    assert_eq!(
        applied2["applied"],
        true,
        "{}",
        render_apply(&applied2, &plan2)
    );
    assert_eq!(applied2["refused"], json!([]));
    let after2 = std::fs::read_to_string(&twb2).unwrap();
    assert_eq!(
        after2
            .matches("table='[acme-analytics.sales].[orders_v2]'")
            .count(),
        2
    );
    assert!(!after2.contains("table='[acme-analytics.sales].[orders]'"));
}

// -------------------------------------------------------------------------------------- names and usage

#[test]
fn batches_the_check_could_not_tell_apart_are_refused() {
    let repo = build();
    let index = AssetIndex::open_read_only(&repo.index).unwrap();
    for (names, message) in [
        (
            vec![
                "acme-core.sales.orders",
                "customers",
                "acme-core.sales.customers",
                "orders",
            ],
            "a chain or a swap",
        ),
        (
            vec![
                "acme-core.sales.orders",
                "orders_v2",
                "acme-core.sales.orders",
                "orders_v3",
            ],
            "named twice",
        ),
        (
            vec![
                "acme-core.sales.orders",
                "x",
                "acme-core.sales.customers",
                "x",
            ],
            "would both be renamed to",
        ),
        (
            vec!["sales.orders", "Sales.Orders"],
            "changes only the case",
        ),
        (vec!["sales.orders", "sales.orders"], "renamed to itself"),
        (vec!["sales.orders", "orders v2"], "is not a table name"),
        (vec!["sales.nope", "x"], "not a table the asset index knows"),
    ] {
        let error = make_plan(&index, &pairs(&names), PlanOptions::default()).unwrap_err();
        assert!(error.0.contains(message), "{names:?}: {}", error.0);
    }
    let odd: Vec<String> = vec!["sales.orders".into()];
    assert!(read_pairs(&odd, None)
        .unwrap_err()
        .0
        .contains("names come in pairs"));
    let plan_file = repo.base.join("p.json");
    std::fs::write(&plan_file, "{}").unwrap();
    assert!(load_plan(&plan_file)
        .unwrap_err()
        .0
        .contains("not a rename plan"));
    assert!(load_plan(&repo.base.join("missing.json"))
        .unwrap_err()
        .0
        .contains("cannot be read"));
}

#[test]
fn pairs_come_from_the_command_line_and_from_files() {
    let dir = tempfile::tempdir().unwrap();
    let txt = dir.path().join("pairs.txt");
    std::fs::write(&txt, "# renames\nsales.orders orders_v2\nsales.customers,clients\nraw.a = raw.b\nx -> y  # trailing\n").unwrap();
    let json_file = dir.path().join("pairs.json");
    std::fs::write(
        &json_file,
        r#"{"renames": [{"old": "a.b", "new": "a.c"}, ["d.e", "d.f"]]}"#,
    )
    .unwrap();
    let yml = dir.path().join("pairs.yml");
    std::fs::write(&yml, "sales.orders: orders_v2\nsales.customers: clients\n").unwrap();
    let names: Vec<String> = vec!["p.d.t".into(), "t2".into()];
    let expected: Vec<(String, String)> = [
        ("p.d.t", "t2"),
        ("sales.orders", "orders_v2"),
        ("sales.customers", "clients"),
        ("raw.a", "raw.b"),
        ("x", "y"),
    ]
    .iter()
    .map(|(a, b)| (a.to_string(), b.to_string()))
    .collect();
    assert_eq!(read_pairs(&names, Some(&txt)).unwrap(), expected);
    assert_eq!(
        read_pairs(&[], Some(&json_file)).unwrap(),
        pairs(&["a.b", "a.c", "d.e", "d.f"])
    );
    assert_eq!(
        read_pairs(&[], Some(&yml)).unwrap(),
        pairs(&["sales.orders", "orders_v2", "sales.customers", "clients"])
    );
    let bad = dir.path().join("bad.txt");
    std::fs::write(&bad, "one two three\n").unwrap();
    assert!(read_pairs(&[], Some(&bad))
        .unwrap_err()
        .0
        .contains("line 1"));
}

#[test]
fn new_names_keep_the_parts_they_leave_out() {
    let one = |old: &str, new: &str| {
        resolve_pairs(None, &pairs(&[old, new]), None, false)
            .unwrap()
            .remove(0)
    };
    assert_eq!(
        one("acme-core.sales.orders", "orders_v2").new_name(),
        "acme-core.sales.orders_v2"
    );
    assert_eq!(
        one("acme-core.sales.orders", "archive.orders").new_parts,
        ["acme-core".to_string(), "archive".into(), "orders".into()]
    );
    assert_eq!(
        one("`acme-core`.`sales`.`orders`", "other-proj:sales.orders").new_name(),
        "other-proj.sales.orders"
    );
}

#[test]
fn a_ci_check_needs_no_index() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    write_files(
        &repo,
        &[
            ("models/a.sql", "select * from `acme-core.sales.orders`\n"),
            ("README.md", "## orders\n"),
            (
                "x.malloy",
                "source: x is bigquery.table('acme-core.sales.orders')\n",
            ),
        ],
    );
    let renames = resolve_pairs(
        None,
        &pairs(&["acme-core.sales.orders", "orders_v2"]),
        None,
        false,
    )
    .unwrap();
    let result = check(
        &renames,
        std::slice::from_ref(&repo),
        &[],
        &[],
        CheckOptions::default(),
    );
    assert_eq!(result["passed"], false);
    assert!(
        render_check(&result, 50).contains("3 old reference(s) left"),
        "{}",
        render_check(&result, 50)
    );
    write_files(
        &repo,
        &[
            (
                "models/a.sql",
                "select * from `acme-core.sales.orders_v2`\n",
            ),
            ("README.md", "## orders_v2\n"),
            (
                "x.malloy",
                "source: x is bigquery.table('acme-core.sales.orders_v2')\n",
            ),
        ],
    );
    assert_eq!(
        check(&renames, &[repo], &[], &[], CheckOptions::default())["passed"],
        true
    );
}

#[test]
fn the_check_fails_when_a_root_is_missing_or_a_workbook_is_unreadable() {
    let dir = tempfile::tempdir().unwrap();
    let renames = resolve_pairs(
        None,
        &pairs(&["acme-core.sales.orders", "orders_v2"]),
        None,
        false,
    )
    .unwrap();

    // a folder that is gone was not searched: the check cannot pass over it
    let missing = dir.path().join("does_not_exist");
    let result = check(
        &renames,
        std::slice::from_ref(&missing),
        &[],
        &[],
        CheckOptions::default(),
    );
    assert_eq!(result["passed"], false);
    assert_eq!(result["check"], "incomplete");
    assert!(result["answer"]
        .as_str()
        .unwrap()
        .starts_with("incomplete: 1 path(s) could not be searched"));
    assert!(result["not_searched"]
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n["reason"].as_str().unwrap().contains("gone")));
    assert!(result["next"]
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n.as_str().unwrap().contains("not_searched")));
    let text = render_check(&result, 50);
    assert!(text.starts_with("CHECK FAILED"), "{text}");
    assert!(!text.contains("CHECK PASSED") && text.contains("not searched"));

    // a workbook that cannot be read may still name an old table
    let repo = dir.path().join("repo");
    write_files(
        &repo,
        &[
            (
                "models/a.sql",
                "select * from `acme-core.sales.orders_v2`\n",
            ),
            ("bad.twb", "not xml <<<"),
        ],
    );
    let result = check(
        &renames,
        std::slice::from_ref(&repo),
        &[],
        &[],
        CheckOptions::default(),
    );
    assert_eq!(result["passed"], false);
    assert_eq!(result["check"], "incomplete");
    assert!(result["not_searched"]
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n["reason"].as_str().unwrap().contains("workbook not read")));
    let text = render_check(&result, 50);
    assert!(text.starts_with("CHECK FAILED") && !text.contains("CHECK PASSED"));

    // old references and a path not searched together: both are counted
    write_files(
        &repo,
        &[("models/b.sql", "select * from `acme-core.sales.orders`\n")],
    );
    let result = check(&renames, &[repo], &[], &[], CheckOptions::default());
    assert_eq!(result["check"], "old references left");
    assert!(
        result["answer"]
            .as_str()
            .unwrap()
            .ends_with("; 1 path(s) not searched"),
        "{}",
        result["answer"]
    );
    // a long list of paths not searched is cut to the limit, with the rest counted
    let many: Vec<PathBuf> = (0..4)
        .map(|i| dir.path().join(format!("gone{i}")))
        .collect();
    let result = check(&renames, &many, &[], &[], CheckOptions::default());
    assert!(render_check(&result, 2).contains("  ... 2 more (see --json)"));
}

#[test]
fn the_plan_puts_source_gaps_first_and_renders_unknown() {
    let repo = build();
    {
        let mut index = AssetIndex::open(&repo.index, None).unwrap();
        let sid = index.sources()[0].id.clone();
        for i in 0..25 {
            index
                .add_gap(
                    &sid,
                    &format!("file:aaa_big_{i:02}.sql"),
                    "references",
                    "larger than 2 MB, not scanned",
                )
                .unwrap();
        }
        index
            .add_gap(
                &sid,
                "source",
                "references",
                "the folder has more files or bytes than one scan reads; later files were not scanned",
            )
            .unwrap();
        index.commit().unwrap();
    }
    let plan = plan_of(
        &repo,
        &["acme-core.sales.orders", "orders_v2"],
        PlanOptions::default(),
    );
    let whats: Vec<&str> = plan["unknown"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["what"].as_str().unwrap())
        .collect();
    assert_eq!(whats[0], "references in source", "{whats:?}");
    assert!(whats.contains(&"6 more reference gap(s)"), "{whats:?}");
    assert!(whats.contains(&"files outside the ingested folders"));
    let text = render_plan(&plan, 50);
    assert!(text.contains("\nunknown:\n"), "{text}");
    assert!(text.contains("  ? references in source: the folder has more files"));
}
