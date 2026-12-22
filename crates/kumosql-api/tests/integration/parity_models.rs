//! `semantic-parity --model`: both sides are models of a project, named like the other commands
//! name them, with their resolved SQL and files in the output.
//!
//! Everything is local: projects are throwaway folders, and the git tests build a throwaway
//! repository (they skip when `git` is not on PATH). Nothing touches the network.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::{run, ModelSelection, Request};
use serde_json::Value;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Dir {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "kumosql-parity-models-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.0.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const SETTINGS: &str = "defaultDataset: shop\n";

/// A project where `fct_sales_old` reads the intermediate `stg_orders` and `fct_sales_new` reads
/// the same upstream table directly.
fn project() -> Dir {
    let dir = Dir::new();
    dir.write("workflow_settings.yaml", SETTINGS);
    dir.write(
        "definitions/stg_orders.sqlx",
        "config { type: \"view\" }\nselect order_id, amount from shop_raw.orders\n",
    );
    dir.write(
        "definitions/fct_sales_old.sqlx",
        "config { type: \"table\" }\nselect order_id, amount as net from ${ref(\"stg_orders\")}\n",
    );
    dir.write(
        "definitions/fct_sales_new.sqlx",
        "config { type: \"table\" }\nselect order_id, amount as net from shop_raw.orders\n",
    );
    dir
}

fn selection(project: &Path, model: &str, replaces: &str) -> ModelSelection {
    ModelSelection {
        model: model.into(),
        replaces: Some(replaces.into()),
        project: Some(project.to_path_buf()),
        ..Default::default()
    }
}

fn parity(models: ModelSelection) -> (i32, Value, String) {
    let output = run(
        &Request::SemanticParity {
            legacy_sql: String::new(),
            replacement_sql: None,
            columns: None,
            star: None,
            workbook: None,
            contracts: None,
            schema: None,
            same_tie_breaking: false,
            congruence: false,
            shared_choice: false,
            admission: Default::default(),
            reconcile: Default::default(),
            models: Some(models),
            now: None,
        },
        false,
    );
    (
        output.exit_code,
        serde_json::from_str(&output.stdout).unwrap(),
        output.stderr.unwrap_or_default(),
    )
}

#[test]
fn two_models_of_one_project_are_resolved_by_name() {
    let dir = project();
    let (code, doc, err) = parity(selection(&dir.0, "fct_sales_new", "fct_sales_old"));
    assert_eq!(code, 0, "{err}");
    assert_eq!(doc["left"]["model"], "shop.fct_sales_old");
    assert_eq!(doc["right"]["model"], "shop.fct_sales_new");
    assert_eq!(doc["left"]["file"], "definitions/fct_sales_old.sqlx");
    assert_eq!(doc["right"]["file"], "definitions/fct_sales_new.sqlx");
    // the ref is resolved to the table the project graph names
    let left = doc["left"]["sql"].as_str().unwrap();
    assert!(left.to_lowercase().contains("shop.stg_orders"), "{left}");
    assert!(doc["left"].get("revision").is_none());
    assert!(doc["left"].get("inlined").is_none());
    // not like for like: one reads the intermediate table, the other its source
    assert_ne!(doc["status"], "equivalent", "{doc}");
}

#[test]
fn a_full_key_and_a_trailing_part_name_the_same_model() {
    let dir = project();
    let (code, doc, err) = parity(selection(&dir.0, "shop.fct_sales_new", "fct_sales_old"));
    assert_eq!(code, 0, "{err}");
    assert_eq!(doc["right"]["model"], "shop.fct_sales_new");
}

#[test]
fn an_unknown_model_is_a_not_found_error() {
    let dir = project();
    let (code, _, err) = parity(selection(&dir.0, "fct_sales_new", "fct_sales_missing"));
    assert_ne!(code, 0);
    assert!(err.contains("--replaces"), "{err}");
    assert!(err.contains("fct_sales_missing"), "{err}");
}

#[test]
fn an_ambiguous_name_lists_the_candidates_and_not_the_sql() {
    let dir = project();
    dir.write(
        "definitions/a/orders.sqlx",
        "config { type: \"table\", schema: \"a\" }\nselect 1 as secret_marker_column\n",
    );
    dir.write(
        "definitions/b/orders.sqlx",
        "config { type: \"table\", schema: \"b\" }\nselect 2 as secret_marker_column\n",
    );
    let (code, _, err) = parity(selection(&dir.0, "fct_sales_new", "orders"));
    assert_ne!(code, 0);
    assert!(err.contains("ambiguous"), "{err}");
    assert!(
        err.contains("a.orders") && err.contains("b.orders"),
        "{err}"
    );
    assert!(!err.contains("secret_marker_column"), "{err}");
    // a longer name settles it
    let (code, doc, err) = parity(selection(&dir.0, "fct_sales_new", "a.orders"));
    assert_eq!(code, 0, "{err}");
    assert_eq!(doc["left"]["model"], "a.orders");
}

#[test]
fn a_model_needs_replaces_or_a_state() {
    let dir = project();
    let mut models = selection(&dir.0, "fct_sales_new", "x");
    models.replaces = None;
    let (code, _, err) = parity(models);
    assert_ne!(code, 0);
    assert!(err.contains("--replaces"), "{err}");
}

#[test]
fn inlining_an_old_only_intermediate_makes_the_comparison_like_for_like() {
    let dir = project();
    let mut models = selection(&dir.0, "fct_sales_new", "fct_sales_old");
    models.inline_left = vec!["stg_orders".into()];
    let (code, doc, err) = parity(models);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        doc["left"]["inlined"],
        serde_json::json!(["shop.stg_orders"])
    );
    assert!(doc["right"].get("inlined").is_none());
    let left = doc["left"]["sql"].as_str().unwrap().to_lowercase();
    assert!(left.contains("with stg_orders as"), "{left}");
    assert!(left.contains("shop_raw.orders"), "{left}");
    assert!(
        matches!(
            doc["status"].as_str(),
            Some("equivalent" | "parity_with_assumptions")
        ),
        "{doc}"
    );
    // `all` finds the same intermediate: the only model the old side alone reads
    let mut models = selection(&dir.0, "fct_sales_new", "fct_sales_old");
    models.inline_left = vec!["all".into()];
    let (code, all, err) = parity(models);
    assert_eq!(code, 0, "{err}");
    assert_eq!(all["left"]["inlined"], doc["left"]["inlined"]);
    assert_eq!(all["status"], doc["status"]);
}

#[test]
fn inlining_a_model_the_side_does_not_read_is_refused() {
    let dir = project();
    let mut models = selection(&dir.0, "fct_sales_new", "fct_sales_old");
    models.inline_right = vec!["stg_orders".into()];
    let (code, _, err) = parity(models);
    assert_ne!(code, 0);
    assert!(err.contains("--inline-right"), "{err}");
    assert!(err.contains("does not read"), "{err}");
}

#[test]
fn an_incremental_intermediate_is_never_inlined() {
    let dir = project();
    dir.write(
        "definitions/stg_events.sqlx",
        "config { type: \"incremental\" }\nselect order_id, amount from shop_raw.orders\n",
    );
    dir.write(
        "definitions/fct_events.sqlx",
        "config { type: \"table\" }\nselect order_id, amount as net from ${ref(\"stg_events\")}\n",
    );
    let mut models = selection(&dir.0, "fct_sales_new", "fct_events");
    models.inline_left = vec!["stg_events".into()];
    let (code, _, err) = parity(models);
    assert_ne!(code, 0);
    assert!(err.contains("incremental"), "{err}");
    assert!(err.contains("cannot inline"), "{err}");
    // and `all` refuses the same way instead of skipping it
    let mut models = selection(&dir.0, "fct_sales_new", "fct_events");
    models.inline_left = vec!["all".into()];
    let (code, _, err) = parity(models);
    assert_ne!(code, 0);
    assert!(err.contains("incremental"), "{err}");
}

#[test]
fn an_intermediate_with_post_operations_is_never_inlined() {
    let dir = project();
    dir.write(
        "definitions/stg_ops.sqlx",
        "config { type: \"table\" }\nselect order_id, amount from shop_raw.orders\npost_operations { grant select on ${self()} to \"group:readers@example.invalid\" }\n",
    );
    dir.write(
        "definitions/fct_ops.sqlx",
        "config { type: \"table\" }\nselect order_id, amount as net from ${ref(\"stg_ops\")}\n",
    );
    let mut models = selection(&dir.0, "fct_sales_new", "fct_ops");
    models.inline_left = vec!["stg_ops".into()];
    let (code, _, err) = parity(models);
    assert_ne!(code, 0);
    assert!(err.contains("operations"), "{err}");
}

#[test]
fn an_intermediate_with_a_limit_is_never_inlined() {
    let dir = project();
    dir.write(
        "definitions/stg_top.sqlx",
        "config { type: \"table\" }\nselect order_id, amount from shop_raw.orders limit 10\n",
    );
    dir.write(
        "definitions/fct_top.sqlx",
        "config { type: \"table\" }\nselect order_id, amount as net from ${ref(\"stg_top\")}\n",
    );
    let mut models = selection(&dir.0, "fct_sales_new", "fct_top");
    models.inline_left = vec!["stg_top".into()];
    let (code, _, err) = parity(models);
    assert_ne!(code, 0);
    assert!(err.contains("same rows"), "{err}");
}

const WEEKLY_RAW: &str = "config { type: \"table\" }\nSELECT order_id, amount AS net, ${calendar.today()} AS d\nFROM ${ref(\"orders\")}\n";
const CALENDAR: &str =
    "function today() { return new Date().toISOString(); }\nmodule.exports = { today };\n";
const GRAPH: &str = r#"{
  "tables": [{
    "type": "table",
    "target": {"database": "acme", "schema": "core", "name": "weekly"},
    "fileName": "definitions/weekly.sqlx",
    "query": "SELECT order_id, amount AS net, 'x' AS d FROM `acme.raw.orders`",
    "dependencyTargets": [{"database": "acme", "schema": "raw", "name": "orders"}]
  }, {
    "type": "table",
    "target": {"database": "acme", "schema": "core", "name": "weekly_copy"},
    "fileName": "definitions/weekly_copy.sqlx",
    "query": "SELECT order_id, amount AS net, 'x' AS d FROM `acme.raw.orders`",
    "dependencyTargets": [{"database": "acme", "schema": "raw", "name": "orders"}]
  }],
  "declarations": [{"target": {"database": "acme", "schema": "raw", "name": "orders"}, "fileName": "definitions/orders.sqlx"}]
}"#;

fn compiled_project() -> Dir {
    let dir = Dir::new();
    dir.write(
        "workflow_settings.yaml",
        "defaultProject: acme\ndefaultDataset: core\n",
    );
    dir.write("includes/calendar.js", CALENDAR);
    dir.write(
        "definitions/orders.sqlx",
        "config { type: \"declaration\", database: \"acme\", schema: \"raw\", name: \"orders\" }\n",
    );
    dir.write("definitions/weekly.sqlx", WEEKLY_RAW);
    dir.write("definitions/weekly_copy.sqlx", WEEKLY_RAW);
    dir.write("graph.json", GRAPH);
    dir
}

#[test]
fn an_expression_that_cannot_be_resolved_names_the_model_not_the_expression() {
    let dir = compiled_project();
    let (code, _, err) = parity(selection(&dir.0, "weekly", "weekly_copy"));
    assert_ne!(code, 0);
    assert!(err.contains("weekly"), "{err}");
    assert!(err.contains("--compiled"), "{err}");
    assert!(!err.contains("calendar.today"), "{err}");
}

#[test]
fn a_compiled_graph_supplies_the_sql_of_each_model() {
    let dir = compiled_project();
    let mut models = selection(&dir.0, "weekly", "weekly_copy");
    models.compiled = Some(dir.0.join("graph.json"));
    let (code, doc, err) = parity(models);
    assert_eq!(code, 0, "{err}");
    assert_eq!(doc["left"]["model"], "acme.core.weekly_copy");
    assert_eq!(doc["right"]["model"], "acme.core.weekly");
    assert_eq!(doc["right"]["file"], "definitions/weekly.sqlx");
    let sql = doc["right"]["sql"].as_str().unwrap();
    assert!(sql.contains("'x' AS d"), "{sql}");
    assert!(sql.contains("acme.raw.orders"), "{sql}");
    assert_eq!(doc["status"], "equivalent", "{doc}");
}

// ---------------------------------------------------------------------------------- git revisions

fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn git(dir: &Dir, args: &[&str]) {
    let output = Command::new("git")
        .args([
            "-c",
            "user.name=Test Author",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.autocrlf=false",
        ])
        .args(args)
        .current_dir(&dir.0)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?} failed");
}

fn commit(dir: &Dir, tag: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", tag]);
    git(dir, &["tag", tag]);
}

fn sales(source: &str) -> String {
    format!("config {{ type: \"table\" }}\nselect order_id, amount as net from {source}\n")
}

/// `fct_sales` in two commits: `v1` reads the intermediate `stg_orders`, `v2` reads its source.
fn two_states() -> Dir {
    let dir = Dir::new();
    git(&dir, &["init", "-q"]);
    dir.write("workflow_settings.yaml", SETTINGS);
    dir.write(
        "definitions/stg_orders.sqlx",
        "config { type: \"view\" }\nselect order_id, amount from shop_raw.orders\n",
    );
    dir.write(
        "definitions/fct_sales.sqlx",
        &sales("${ref(\"stg_orders\")}"),
    );
    commit(&dir, "v1");
    std::fs::remove_file(dir.0.join("definitions/stg_orders.sqlx")).unwrap();
    dir.write("definitions/fct_sales.sqlx", &sales("shop_raw.orders"));
    commit(&dir, "v2");
    dir
}

fn between_revisions(dir: &Dir) -> ModelSelection {
    ModelSelection {
        model: "fct_sales".into(),
        base: Some("v1".into()),
        head: Some("v2".into()),
        repo: Some(dir.0.clone()),
        ..Default::default()
    }
}

#[test]
fn one_model_is_compared_across_two_git_revisions() {
    if !git_available() {
        return;
    }
    let dir = two_states();
    let (code, doc, err) = parity(between_revisions(&dir));
    assert_eq!(code, 0, "{err}");
    assert_eq!(doc["left"]["model"], "shop.fct_sales");
    assert_eq!(doc["left"]["revision"], "v1");
    assert_eq!(doc["right"]["revision"], "v2");
    assert_eq!(doc["left"]["file"], "definitions/fct_sales.sqlx");
    assert!(doc["left"]["sql"]
        .as_str()
        .unwrap()
        .to_lowercase()
        .contains("shop.stg_orders"));
    assert!(doc["right"]["sql"]
        .as_str()
        .unwrap()
        .contains("shop_raw.orders"));
    assert_ne!(doc["status"], "equivalent", "{doc}");
}

#[test]
fn an_intermediate_that_exists_only_in_the_old_revision_can_be_inlined() {
    if !git_available() {
        return;
    }
    let dir = two_states();
    let mut models = between_revisions(&dir);
    models.inline_left = vec!["all".into()];
    let (code, doc, err) = parity(models);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        doc["left"]["inlined"],
        serde_json::json!(["shop.stg_orders"])
    );
    assert!(
        matches!(
            doc["status"].as_str(),
            Some("equivalent" | "parity_with_assumptions")
        ),
        "{doc}"
    );
    // naming it on the new side, which has no such model, says so
    let mut models = between_revisions(&dir);
    models.inline_right = vec!["stg_orders".into()];
    let (code, _, err) = parity(models);
    assert_ne!(code, 0);
    assert!(err.contains("--inline-right"), "{err}");
}

#[test]
fn an_unknown_revision_is_an_error_naming_it() {
    if !git_available() {
        return;
    }
    let dir = two_states();
    let mut models = between_revisions(&dir);
    models.base = Some("no-such-tag".into());
    let (code, _, err) = parity(models);
    assert_ne!(code, 0);
    assert!(err.contains("no-such-tag"), "{err}");
}

#[test]
fn sql_arguments_and_a_model_cannot_be_mixed() {
    let dir = project();
    let output = run(
        &Request::SemanticParity {
            legacy_sql: "SELECT 1 AS a".into(),
            replacement_sql: None,
            columns: None,
            star: None,
            workbook: None,
            contracts: None,
            schema: None,
            same_tie_breaking: false,
            congruence: false,
            shared_choice: false,
            admission: Default::default(),
            reconcile: Default::default(),
            models: Some(selection(&dir.0, "fct_sales_new", "fct_sales_old")),
            now: None,
        },
        false,
    );
    assert_ne!(output.exit_code, 0);
    assert!(output.stderr.unwrap_or_default().contains("no SQL"));
}

fn parity_with_schema(models: ModelSelection, schema: Option<PathBuf>) -> (i32, Value, String) {
    let output = run(
        &Request::SemanticParity {
            legacy_sql: String::new(),
            replacement_sql: None,
            columns: None,
            star: None,
            workbook: None,
            contracts: None,
            schema,
            same_tie_breaking: false,
            congruence: false,
            shared_choice: false,
            admission: Default::default(),
            reconcile: Default::default(),
            models: Some(models),
            now: None,
        },
        false,
    );
    (
        output.exit_code,
        serde_json::from_str(&output.stdout).unwrap(),
        output.stderr.unwrap_or_default(),
    )
}

fn declaration_project() -> Dir {
    let dir = Dir::new();
    dir.write(
        "workflow_settings.yaml",
        "defaultProject: proj\ndefaultDataset: ds\n",
    );
    dir.write(
        "definitions/orders_decl.sqlx",
        "config { type: \"declaration\", database: \"proj\", schema: \"raw\", name: \"orders\" }\n",
    );
    dir.write(
        "definitions/orders_copy.sqlx",
        "config { type: \"table\" }\nSELECT order_id, amount FROM ${ref(\"orders\")}\n",
    );
    dir.write(
        "definitions/orders_filtered.sqlx",
        "config { type: \"table\" }\nSELECT order_id, amount FROM ${ref(\"orders\")} WHERE amount > 0\n",
    );
    dir.write(
        "schema.json",
        r#"{
  "proj.raw.orders": {
    "fields": [
      {"name": "order_id", "type": "INT64"},
      {"name": "amount", "type": "FLOAT64"}
    ]
  }
}"#,
    );
    dir.write(
        "other_schema.json",
        r#"{
  "proj.raw.unrelated": {
    "fields": [
      {"name": "id", "type": "INT64"}
    ]
  }
}"#,
    );
    dir
}

#[test]
fn a_declaration_target_compares_as_select_star_when_schema_is_provided() {
    let dir = declaration_project();
    let schema = Some(dir.0.join("schema.json"));

    let (code, doc, err) =
        parity_with_schema(selection(&dir.0, "orders_copy", "orders"), schema.clone());
    assert_eq!(code, 0, "{err}");
    assert_eq!(doc["left"]["model"], "proj.raw.orders");
    assert_eq!(doc["left"]["file"], "definitions/orders_decl.sqlx");
    assert_eq!(doc["left"]["sql"], "SELECT * FROM `proj.raw.orders`");
    assert!(
        matches!(
            doc["status"].as_str(),
            Some("equivalent" | "parity_with_assumptions")
        ),
        "{doc:#}"
    );

    let (code, doc, err) = parity_with_schema(
        selection(&dir.0, "orders_filtered", "orders"),
        schema.clone(),
    );
    assert_eq!(code, 0, "{err}");
    assert_ne!(doc["status"], "equivalent", "{doc:#}");

    // Works symmetrically when the declaration is passed to --model.
    let (code, doc, err) = parity_with_schema(selection(&dir.0, "orders", "orders_copy"), schema);
    assert_eq!(code, 0, "{err}");
    assert_eq!(doc["right"]["model"], "proj.raw.orders");
    assert_eq!(doc["right"]["sql"], "SELECT * FROM `proj.raw.orders`");
}

#[test]
fn a_declaration_target_without_schema_returns_an_actionable_error() {
    let dir = declaration_project();
    let (code, _, err) = parity_with_schema(selection(&dir.0, "orders_copy", "orders"), None);
    assert_ne!(code, 0);
    assert!(err.contains("--replaces"), "{err}");
    assert!(err.contains("proj.raw.orders"), "{err}");
    assert!(err.contains("declaration without SQL"), "{err}");
    assert!(err.contains("--schema"), "{err}");

    // Same when --schema does not contain the declaration's table.
    let (code, _, err) = parity_with_schema(
        selection(&dir.0, "orders_copy", "orders"),
        Some(dir.0.join("other_schema.json")),
    );
    assert_ne!(code, 0);
    assert!(err.contains("declaration without SQL"), "{err}");
    assert!(err.contains("--schema"), "{err}");

    // Ambiguous short declaration name lists the candidates.
    dir.write(
        "definitions/orders_alt.sqlx",
        "config { type: \"declaration\", database: \"proj\", schema: \"raw_alt\", name: \"orders\" }\n",
    );
    let (code, _, err) = parity_with_schema(
        selection(&dir.0, "orders_copy", "orders"),
        Some(dir.0.join("schema.json")),
    );
    assert_ne!(code, 0);
    assert!(err.contains("ambiguous"), "{err}");
    assert!(
        err.contains("proj.raw.orders") && err.contains("proj.raw_alt.orders"),
        "{err}"
    );
}

#[test]
fn inlining_a_named_model_into_a_declaration_side_is_refused() {
    let dir = declaration_project();
    let mut models = selection(&dir.0, "orders_copy", "orders");
    models.inline_left = vec!["orders_copy".into()];
    let (code, _, err) = parity_with_schema(models, Some(dir.0.join("schema.json")));
    assert_ne!(code, 0);
    assert!(err.contains("--inline-left"), "{err}");
    assert!(err.contains("declaration"), "{err}");
}
