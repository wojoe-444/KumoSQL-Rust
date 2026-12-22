//! A `${...}` expression that is not evaluated hides both the SQL and the tables an action reads,
//! so no command may call that action, or anything downstream of it, proven or unchanged, and the
//! reducer may not remove a table on the claim that nothing reads it. Synthetic projects, offline.

use std::collections::BTreeMap;

use kumosql_pipeline::loader::load_from_files_with;
use kumosql_pipeline::LoadOptions;
use kumosql_refactor::change_report::{build_change_report, ReportOptions};
use kumosql_refactor::ci_check;
use kumosql_refactor::project_reduction::verify::{verify_states, Verification};
use kumosql_refactor::project_reduction::{
    plan_refactor, reduce_files, PlanRefactorInputs, ReduceOptions,
};
use serde_json::{json, Value};

/// `filtered` and `source` use a loop, which the evaluator does not read; `source` is the only
/// place `hidden` is named.
const HELPERS: &str = "function filtered(column) {\n\
     \x20 for (let i = 0; i < 1; i++) {}\n\
     \x20 return column + \" > 0\";\n\
     }\n\
     function source(ctx) { return ctx.ref(\"hidden\"); }\n\
     module.exports = { filtered, source };\n";

fn files(list: &[(&str, &str)]) -> BTreeMap<String, String> {
    list.iter()
        .map(|(path, text)| (path.to_string(), text.to_string()))
        .collect()
}

fn base_project() -> BTreeMap<String, String> {
    files(&[
        (
            "workflow_settings.yaml",
            "defaultProject: p\ndefaultDataset: d\nvars:\n  floor: \"0\"\n",
        ),
        (
            "definitions/orders.sqlx",
            "config { type: \"declaration\", schema: \"raw\", name: \"orders\" }\n",
        ),
        (
            "definitions/staged.sqlx",
            "config { type: \"view\" }\nSELECT id, amount FROM ${ref(\"raw\", \"orders\")}\n",
        ),
        (
            "definitions/hidden.sqlx",
            "config { type: \"view\" }\nSELECT id, amount FROM ${ref(\"raw\", \"orders\")}\n",
        ),
        (
            "definitions/other.sqlx",
            "config { type: \"table\" }\nSELECT id FROM ${ref(\"staged\")}\n",
        ),
        (
            "definitions/report.sqlx",
            "config { type: \"table\" }\nSELECT id, amount FROM ${ref(\"staged\")}\nWHERE ${helpers.filtered(\"amount\")}\n",
        ),
        (
            "definitions/final.sqlx",
            "config { type: \"table\" }\nSELECT id FROM ${ref(\"report\")}\n",
        ),
        (
            "definitions/via.sqlx",
            "config { type: \"table\" }\nSELECT id FROM ${helpers.source(ctx)}\n",
        ),
        ("includes/helpers.js", HELPERS),
    ])
}

/// [`base_project`] with an edit made only inside the include file.
fn include_edit() -> BTreeMap<String, String> {
    with(
        base_project(),
        "includes/helpers.js",
        &HELPERS.replace("> 0", "> 100"),
    )
}

fn with(mut project: BTreeMap<String, String>, path: &str, text: &str) -> BTreeMap<String, String> {
    project.insert(path.to_string(), text.to_string());
    project
}

fn options() -> ReduceOptions {
    ReduceOptions {
        source_columns: json!({"p.raw.orders": {"columns": {"id": "INT64", "amount": "INT64"}}})
            .as_object()
            .unwrap()
            .clone(),
        ..ReduceOptions::default()
    }
}

fn verify(
    base: BTreeMap<String, String>,
    head: BTreeMap<String, String>,
    keep: &[&str],
) -> Verification {
    let keep: Vec<String> = keep.iter().map(|k| k.to_string()).collect();
    verify_states(base, head, &keep, &options()).unwrap()
}

fn label<'a>(verification: &'a Verification, model: &str) -> (&'a str, &'a str) {
    let found = verification
        .outputs
        .iter()
        .find(|o| o.model == format!("p.d.{model}"))
        .unwrap_or_else(|| panic!("no verdict for {model}: {:?}", verification.outputs));
    (found.label, found.reason.as_str())
}

fn assert_unknown(verification: &Verification, model: &str, names: &str) {
    let (got, reason) = label(verification, model);
    assert_eq!(got, "unknown", "{model}: {reason}");
    assert!(reason.contains(names), "{model}: {reason}");
    assert!(reason.contains("compiled"), "{model}: {reason}");
}

fn report(base: &BTreeMap<String, String>, head: &BTreeMap<String, String>) -> Value {
    let load = |files| load_from_files_with(files, &LoadOptions::default()).unwrap();
    build_change_report(
        &load(base),
        &load(head),
        &ReportOptions {
            base_texts: Some(base),
            head_texts: Some(head),
            generated_at: Some(String::new()),
            skip_overlaps: true,
            ..Default::default()
        },
    )
}

/// The label of each listed model.
fn changed(report: &Value) -> BTreeMap<String, String> {
    report["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["model"].as_str().unwrap().to_string(),
                c["verification"]["label"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// `change-report` lists exactly these as unproven, and `ci-check` does not pass the change.
fn assert_unproven(
    base: &BTreeMap<String, String>,
    head: &BTreeMap<String, String>,
    models: &[&str],
) {
    let report = report(base, head);
    let listed = changed(&report);
    for model in models {
        assert_eq!(
            listed.get(&format!("d.{model}")).map(String::as_str),
            Some("unproven"),
            "{report:#}"
        );
    }
    assert_eq!(ci_check::conclude(Some(&report), false), "neutral");
    // without the diagnostics of the loader, the entries alone must keep the check from passing
    let mut bare = report.clone();
    bare["diagnostics"] = json!([]);
    assert_eq!(
        ci_check::conclude(Some(&bare), false),
        "neutral",
        "{bare:#}"
    );
}

#[test]
fn verify_does_not_call_an_include_edit_unchanged() {
    let verification = verify(base_project(), include_edit(), &["final", "via", "other"]);
    assert_unknown(&verification, "final", "helpers.filtered");
    assert_unknown(&verification, "via", "helpers.source");
    assert_eq!(label(&verification, "other").0, "unchanged");
    assert!(!verification.verified());
}

/// A verdict that is `unknown` for another reason still names what was not evaluated.
#[test]
fn verify_names_the_helper_when_the_comparison_fails_too() {
    let head = with(
        include_edit(),
        "definitions/final.sqlx",
        "config { type: \"table\" }\nSELECT id + 1 AS id FROM ${ref(\"report\")}\n",
    );
    let verification = verify(base_project(), head, &["final"]);
    assert_unknown(&verification, "final", "helpers.filtered");
}

#[test]
fn verify_calls_byte_identical_files_unchanged() {
    let verification = verify(base_project(), base_project(), &["final", "via", "other"]);
    for model in ["final", "via", "other"] {
        assert_eq!(label(&verification, model).0, "unchanged", "{model}");
    }
}

#[test]
fn change_report_and_ci_check_list_what_an_include_edit_may_change() {
    assert_unproven(
        &base_project(),
        &include_edit(),
        &["report", "via", "final"],
    );
    let listed = changed(&report(&base_project(), &include_edit()));
    assert!(!listed.contains_key("d.other"), "{listed:?}");
}

#[test]
fn change_report_lists_nothing_for_byte_identical_files() {
    assert!(changed(&report(&base_project(), &base_project())).is_empty());
}

#[test]
fn reduce_keeps_a_table_only_an_unread_helper_names() {
    for keep in ["via", "other"] {
        let result = reduce_files(base_project(), &[keep.to_string()], &options()).unwrap();
        let shown = serde_json::to_string_pretty(&result.to_json()).unwrap();
        assert!(result.removed.is_empty(), "{shown}");
        assert!(result.files.is_empty(), "{shown}");
        assert!(
            result
                .notes
                .iter()
                .any(|n| n.contains("helpers.") && n.contains("--compiled")),
            "{shown}"
        );
    }
}

#[test]
fn plan_refactor_removes_no_table_an_unread_helper_may_read() {
    let planned = plan_refactor(
        base_project(),
        &["via".to_string()],
        &options(),
        &PlanRefactorInputs::default(),
    )
    .unwrap();
    let shown = format!("{:#?} {:?}", planned.plan, planned.stages);
    assert!(planned.plan.is_none(), "{shown}");
    assert_eq!(planned.run.result, base_project(), "{shown}");
}

/// Each way of hiding SQL from the loader: an include edit (or a settings edit) then leaves the
/// action's own file as it was.
#[test]
fn every_unevaluated_expression_makes_the_action_unknown() {
    let constants = "const limit = () => { for (;;) { return \"1\"; } };\n\
         const cutoff = limit();\n\
         const checks = [limit()];\n\
         module.exports = { cutoff, checks };\n";
    let edited = constants.replace("\"1\"", "\"2\"");
    let head = "config { type: \"table\" }\n";
    let body = "SELECT id FROM ${ref(\"staged\")}\n";
    let cases = [
        (
            "a property of an include",
            format!("{head}{body}WHERE amount > ${{constants.cutoff}}\n"),
            "constants.cutoff",
        ),
        (
            "a js block",
            format!("{head}js {{ const floor = constants.cutoff; }}\n{body}WHERE amount > ${{floor}}\n"),
            "floor",
        ),
        (
            "a pre operation",
            format!("{head}{body}pre_operations {{ SELECT ${{constants.cutoff}} AS c }}\n"),
            "constants.cutoff",
        ),
        (
            "a config value",
            format!("config {{ type: \"table\", assertions: {{ rowConditions: constants.checks }} }}\n{body}"),
            "rowConditions",
        ),
    ];
    for (what, report_text, names) in cases {
        let base = with(
            with(base_project(), "definitions/report.sqlx", &report_text),
            "includes/constants.js",
            constants,
        );
        let changed_include = with(base.clone(), "includes/constants.js", &edited);
        let verification = verify(base.clone(), changed_include.clone(), &["final"]);
        assert_unknown(&verification, "final", names);
        assert_unproven(&base, &changed_include, &["report", "final"]);
        assert!(!verification.verified(), "{what}");
    }
}

#[test]
fn a_project_variable_is_not_read_so_a_settings_edit_is_unknown() {
    let base = with(
        base_project(),
        "definitions/report.sqlx",
        "config { type: \"table\" }\nSELECT id FROM ${ref(\"staged\")}\nWHERE amount > ${dataform.projectConfig.vars.floor}\n",
    );
    let head = with(
        base.clone(),
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: d\nvars:\n  floor: \"100\"\n",
    );
    assert_unknown(
        &verify(base.clone(), head.clone(), &["final"]),
        "final",
        "dataform.projectConfig.vars.floor",
    );
    assert_unproven(&base, &head, &["report", "final"]);
}

#[test]
fn an_edit_in_a_file_an_include_requires_is_unknown() {
    let base = with(
        with(
            base_project(),
            "includes/helpers.js",
            "const inner = require(\"./inner\");\n\
             function filtered(column) { return column + inner.tail; }\n\
             function source(ctx) { return ctx.ref(\"hidden\"); }\n\
             module.exports = { filtered, source };\n",
        ),
        "includes/inner.js",
        "module.exports = { tail: \" > 0\" };\n",
    );
    let head = with(
        base.clone(),
        "includes/inner.js",
        "module.exports = { tail: \" > 100\" };\n",
    );
    assert_unknown(
        &verify(base.clone(), head.clone(), &["final"]),
        "final",
        "helpers.filtered",
    );
    assert_unproven(&base, &head, &["report", "final"]);
}

#[test]
fn a_helper_of_a_package_is_unknown_even_with_identical_project_files() {
    let project = with(
        base_project(),
        "includes/helpers.js",
        "const pkg = require(\"some-package\");\n\
         function filtered(column) { return pkg.filtered(column); }\n\
         function source(ctx) { return pkg.source(ctx); }\n\
         module.exports = { filtered, source };\n",
    );
    let verification = verify(project.clone(), project.clone(), &["final", "other"]);
    assert_unknown(&verification, "final", "helpers.filtered");
    assert_eq!(label(&verification, "other").0, "unchanged");
}

#[test]
fn a_definition_that_needs_running_keeps_every_table() {
    let mut project = base_project();
    for path in ["definitions/report.sqlx", "definitions/final.sqlx"] {
        project.remove(path);
    }
    project.remove("definitions/via.sqlx");
    project.remove("includes/helpers.js");
    let generator = "const names = require(\"includes/names\");\n\
         names.all().forEach(name => publish(name).query(ctx => `SELECT id FROM ${ctx.ref(\"hidden\")}`));\n";
    let project = with(
        with(project, "definitions/generated.js", generator),
        "includes/names.js",
        "module.exports = { all: () => [\"built\"] };\n",
    );
    let result = reduce_files(project, &["other".to_string()], &options()).unwrap();
    let shown = serde_json::to_string_pretty(&result.to_json()).unwrap();
    assert!(result.removed.is_empty(), "{shown}");
}

/// The compiled graph of [`base_project`], with the filter `report` compiles to.
fn graph(filter: &str) -> Value {
    let target =
        |schema: &str, name: &str| json!({"database": "p", "schema": schema, "name": name});
    let action = |name: &str, kind: &str, query: String, reads: &str| {
        let schema = if reads == "orders" { "raw" } else { "d" };
        json!({
            "target": target("d", name), "type": kind,
            "fileName": format!("definitions/{name}.sqlx"), "query": query,
            "dependencyTargets": [target(schema, reads)],
        })
    };
    let source = "SELECT id, amount FROM `p.raw.orders`".to_string();
    json!({
        "tables": [
            action("staged", "view", source.clone(), "orders"),
            action("hidden", "view", source, "orders"),
            action("other", "table", "SELECT id FROM `p.d.staged`".into(), "staged"),
            action("report", "table",
                format!("SELECT id, amount FROM `p.d.staged` WHERE {filter}"), "staged"),
            action("final", "table", "SELECT id FROM `p.d.report`".into(), "report"),
            action("via", "table", "SELECT id FROM `p.d.hidden`".into(), "hidden"),
        ],
        "declarations": [
            {"target": target("raw", "orders"), "fileName": "definitions/orders.sqlx"},
        ],
    })
}

fn verify_compiled(
    head: BTreeMap<String, String>,
    base_graph: Option<Value>,
    head_graph: Option<Value>,
) -> Verification {
    let options = ReduceOptions {
        compiled_graph: base_graph,
        head_compiled_graph: head_graph,
        ..options()
    };
    let keep = ["final", "via", "other"].map(str::to_string);
    verify_states(base_project(), head, &keep, &options).unwrap()
}

#[test]
fn two_compiled_graphs_say_what_an_include_edit_changed() {
    let verification = verify_compiled(
        include_edit(),
        Some(graph("amount > 0")),
        Some(graph("amount > 100")),
    );
    let (got, reason) = label(&verification, "final");
    assert_eq!(got, "unknown", "{reason}");
    assert!(!reason.contains("was not evaluated"), "{reason}");
    for model in ["via", "other"] {
        let (got, reason) = label(&verification, model);
        assert_eq!(got, "unchanged", "{model}: {reason}");
    }

    // the helper still means the same, and both graphs show it
    let same = verify_compiled(
        include_edit(),
        Some(graph("amount > 0")),
        Some(graph("amount > 0")),
    );
    assert!(same.verified(), "{:?}", same.outputs);

    // a rewording is proved on the compiled queries
    let reworded = verify_compiled(
        include_edit(),
        Some(graph("amount > 0")),
        Some(graph("0 < amount")),
    );
    assert!(reworded.verified(), "{:?}", reworded.outputs);
}

#[test]
fn one_compiled_graph_leaves_the_other_side_unknown() {
    for (base_graph, head_graph) in [
        (Some(graph("amount > 0")), None),
        (None, Some(graph("amount > 0"))),
    ] {
        let verification = verify_compiled(include_edit(), base_graph, head_graph);
        assert_unknown(&verification, "final", "helpers.filtered");
        assert_unknown(&verification, "via", "helpers.source");
    }
}

#[test]
fn compiled_graphs_that_differ_count_even_with_identical_files() {
    let verification = verify_compiled(
        base_project(),
        Some(graph("amount > 0")),
        Some(graph("amount > 100")),
    );
    assert_eq!(label(&verification, "final").0, "unknown");
}

#[test]
fn settings_the_compiled_graphs_give_differently_are_not_unchanged() {
    let mut head_graph = graph("amount > 0");
    head_graph["tables"][3]["preOps"] = json!(["DELETE FROM `p.d.log` WHERE TRUE"]);
    let verification = verify_compiled(include_edit(), Some(graph("amount > 0")), Some(head_graph));
    let (got, reason) = label(&verification, "final");
    assert_eq!(got, "unknown", "{reason}");
}

/// An action only the graphs list is compared too.
#[test]
fn an_action_only_the_graphs_list_is_compared() {
    let listed = |filter: &str| {
        let mut graph = graph("amount > 0");
        let target = json!({"database": "p", "schema": "d", "name": "built"});
        graph["tables"].as_array_mut().unwrap().push(json!({
            "target": target, "type": "view", "fileName": "definitions/generated.js",
            "query": format!("SELECT id FROM `p.raw.orders` WHERE {filter}"),
            "dependencyTargets": [{"database": "p", "schema": "raw", "name": "orders"}],
        }));
        graph["tables"][2]["query"] = json!("SELECT id FROM `p.d.built`");
        graph["tables"][2]["dependencyTargets"] = json!([target]);
        graph
    };
    let verification = verify_compiled(
        include_edit(),
        Some(listed("id > 0")),
        Some(listed("id > 1")),
    );
    let (got, reason) = label(&verification, "other");
    assert_eq!(got, "unknown", "{reason}");
}

#[test]
fn a_ref_passed_to_a_helper_is_a_read_of_its_action() {
    let helpers =
        "function source(ref) { return ref(\"hidden\"); }\nmodule.exports = { source };\n";
    let base = files(&[
        (
            "workflow_settings.yaml",
            "defaultProject: p\ndefaultDataset: d\n",
        ),
        (
            "definitions/orders.sqlx",
            "config { type: \"declaration\", schema: \"raw\", name: \"orders\" }\n",
        ),
        (
            "definitions/hidden.sqlx",
            "config { type: \"view\" }\nSELECT id, amount FROM ${ref(\"raw\", \"orders\")}\n",
        ),
        (
            "definitions/unused.sqlx",
            "config { type: \"view\" }\nSELECT id FROM ${ref(\"raw\", \"orders\")}\nWHERE id > 0\n",
        ),
        (
            "definitions/via.sqlx",
            "config { type: \"table\" }\nSELECT id FROM ${helpers.source(ref)}\n",
        ),
        ("includes/helpers.js", helpers),
    ]);
    let result = reduce_files(base.clone(), &["via".to_string()], &options()).unwrap();
    let shown = serde_json::to_string_pretty(&result.to_json()).unwrap();
    assert!(!shown.contains("was not evaluated"), "{shown}");
    // the call is a read of `hidden`: folding it away must rewrite the reader, not orphan it
    let via = result
        .files
        .iter()
        .find(|f| f.path == "definitions/via.sqlx");
    let via = via.expect("via rewritten");
    assert!(
        via.after.contains(r#"ref("raw", "orders")"#),
        "{}",
        via.after
    );
    assert!(
        result
            .removed
            .iter()
            .any(|r| r.to_string().contains("folded")),
        "{shown}"
    );

    let moved = with(
        base.clone(),
        "includes/helpers.js",
        &helpers.replace("\"hidden\"", "\"unused\""),
    );
    let verification = verify(base, moved, &["via"]);
    let (got, reason) = label(&verification, "via");
    assert!(!verification.verified(), "{got}: {reason}");
    assert_ne!(got, "unchanged", "{reason}");
}

/// A project whose `report` filters on a readable include value.
fn constant_project() -> BTreeMap<String, String> {
    let project = with(
        base_project(),
        "includes/helpers.js",
        "module.exports = { FLOOR: \"0\", NAMES: [\"id\"] };\n",
    );
    let project = with(
        project,
        "definitions/report.sqlx",
        "config { type: \"table\" }\nSELECT id, amount FROM ${ref(\"staged\")}\nWHERE amount > ${helpers.FLOOR}\n",
    );
    with(
        project,
        "definitions/via.sqlx",
        "config { type: \"table\" }\nSELECT ${helpers.NAMES.join(\", \")} FROM ${ref(\"hidden\")}\n",
    )
}

/// Modules are loaded once and shared, so code outside `includes/` that changes one changes what
/// every action reads from it.
#[test]
fn a_write_to_an_include_from_outside_makes_its_readers_unknown() {
    let sqlx = |code: &str| {
        let text = format!("config {{ type: \"view\" }}\njs {{\n  {code}\n}}\nSELECT 1 AS x\n");
        ("definitions/a_setup.sqlx", text)
    };
    let script = |code: &str| ("definitions/a_setup.js", format!("{code}\n"));
    let expression = |code: &str| {
        let text = format!("config {{ type: \"view\" }}\nSELECT ${{{code}}} AS x\n");
        ("definitions/a_setup.sqlx", text)
    };
    for (path, text) in [
        sqlx("helpers.FLOOR = \"5\";"),
        sqlx("const h = helpers; h.FLOOR = \"5\";"),
        sqlx("const h = require(\"includes/helpers\"); h.FLOOR = \"5\";"),
        sqlx("require(\"includes/helpers\")[\"FLOOR\"] = \"5\";"),
        sqlx("Object.assign(helpers, { FLOOR: \"5\" });"),
        sqlx("delete helpers.FLOOR;"),
        sqlx("helpers.NAMES.push(\"amount\");"),
        sqlx("const { NAMES } = helpers; NAMES.push(\"amount\");"),
        sqlx("const set = (h) => { h.FLOOR = \"5\"; }; set(helpers);"),
        script("helpers.FLOOR = \"5\";"),
        script("publish(\"made\").query(ctx => `SELECT 1 AS x`);\nhelpers.FLOOR = \"5\";"),
        expression("helpers.NAMES.push(\"amount\")"),
        expression("helpers.FLOOR = 5"),
    ] {
        let base = with(constant_project(), path, &text);
        // another edit, so that the two states are not the same files
        let head = with(
            base.clone(),
            "definitions/unrelated.sqlx",
            "config { type: \"view\" }\nSELECT 1 AS x\n",
        );
        let verification = verify(base, head, &["final", "via", "other"]);
        println!("{text}");
        assert_unknown(&verification, "final", "helpers.FLOOR");
        assert_unknown(&verification, "via", "helpers.NAMES");
        assert_eq!(label(&verification, "other").0, "unchanged", "{text}");
    }
}

/// Code that only reads a module, or changes something of its own, hides nothing.
#[test]
fn code_that_changes_no_include_hides_nothing() {
    for (path, text) in [
        (
            "definitions/a_setup.sqlx",
            "config { type: \"view\" }\njs {\n  const rows = [];\n  rows.push(helpers.FLOOR);\n}\nSELECT 1 AS x\n",
        ),
        (
            "definitions/a_setup.js",
            "const rows = [];\nrows.push(helpers.FLOOR);\npublish(\"made\").query(ctx => `SELECT 1 AS x`);\n",
        ),
        (
            "definitions/a_setup.sqlx",
            "config { type: \"view\" }\njs {\n  const local = {};\n  local.FLOOR = \"5\";\n}\nSELECT 1 AS x\n",
        ),
    ] {
        let base = with(constant_project(), path, text);
        let head = with(base.clone(), "definitions/orders.sqlx",
            "config { type: \"declaration\", schema: \"raw\", name: \"orders\", description: \"x\" }\n");
        let verification = verify(base, head, &["final", "via", "other"]);
        for model in ["final", "via", "other"] {
            let (got, reason) = label(&verification, model);
            assert_eq!(got, "unchanged", "{model}: {reason}\n{text}");
        }
    }
}

/// A project in which `definitions/generated.js` holds `script`, and only `built`, which an
/// include or a package makes, reads `hidden`.
fn generated_project(script: &str) -> BTreeMap<String, String> {
    let mut project = base_project();
    for path in ["report", "final", "via"] {
        project.remove(&format!("definitions/{path}.sqlx"));
    }
    let project = with(project, "definitions/generated.js", script);
    let project = with(
        project,
        "definitions/reader.sqlx",
        "config { type: \"table\" }\nSELECT id FROM ${ref(\"built\")}\n",
    );
    with(
        project,
        "includes/helpers.js",
        "function make(define) {\n  (define || publish)(\"built\").query(ctx => `SELECT id FROM ${ctx.ref(\"hidden\")} WHERE id > 0`);\n}\nmodule.exports = { make };\n",
    )
}

const LISTED: &str = "publish(\"listed\", { type: \"table\" }).query(ctx => `SELECT id FROM ${ctx.ref(\"staged\")}`);\n";

/// A file whose own actions are read can still have an include or a package make others.
#[test]
fn a_definition_that_also_has_others_make_actions_is_not_fully_read() {
    for call in [
        "helpers.make();",
        "const { make } = require(\"includes/helpers\");\nmake();",
        "helpers.make(publish);",
        "const define = publish;\ndefine(\"built\").query(ctx => `SELECT id FROM ${ctx.ref(\"hidden\")}`);",
        "const pack = require(\"some-package\");\npack(\"built\");",
    ] {
        let base = generated_project(&format!("{LISTED}{call}\n"));
        let result = reduce_files(base.clone(), &["other".to_string()], &options()).unwrap();
        let shown = serde_json::to_string_pretty(&result.to_json()).unwrap();
        assert!(result.removed.is_empty(), "{call}: {shown}");

        let include = base["includes/helpers.js"].replace("> 0", "> 100");
        let head = with(base.clone(), "includes/helpers.js", &include);
        let verification = verify(base.clone(), head.clone(), &["reader", "other"]);
        let (got, reason) = label(&verification, "reader");
        assert_eq!(got, "unknown", "{call}: {reason}");
        assert_eq!(label(&verification, "other").0, "unchanged", "{call}");

        let report = report(&base, &head);
        assert_eq!(changed(&report).get("d.reader").map(String::as_str), Some("unproven"), "{call}: {report:#}");
        assert_ne!(ci_check::conclude(Some(&report), false), "success", "{call}");
    }
}

/// An edit to actions nothing reads must not pass the check either.
#[test]
fn an_edit_to_generated_actions_nothing_reads_does_not_pass() {
    for script in [
        "helpers.make();\n".to_string(),
        format!("{LISTED}helpers.make();\n"),
    ] {
        let mut base = generated_project(&script);
        base.remove("definitions/reader.sqlx");
        let include = base["includes/helpers.js"].replace("> 0", "> 100");
        let head = with(base.clone(), "includes/helpers.js", &include);
        let report = report(&base, &head);
        assert_ne!(
            ci_check::conclude(Some(&report), false),
            "success",
            "{script}: {report:#}"
        );
    }
}

/// A query set on a variable is not read, so the action's SQL is unknown.
#[test]
fn an_action_whose_query_is_set_elsewhere_is_unknown() {
    let script = "const t = publish(\"built\", { type: \"table\" });\nt.query(ctx => `SELECT id FROM ${ctx.ref(\"hidden\")} WHERE id > 0`);\n";
    let base = generated_project(script);
    let head = with(
        base.clone(),
        "definitions/generated.js",
        &script.replace("> 0", "> 100"),
    );
    let result = reduce_files(base.clone(), &["other".to_string()], &options()).unwrap();
    assert!(result.removed.is_empty(), "{:?}", result.removed);
    let verification = verify(base, head, &["built", "reader"]);
    for model in ["built", "reader"] {
        assert_eq!(label(&verification, model).0, "unknown", "{model}");
    }
}

/// A file that only makes its own actions stays fully read, whatever it calls of an include.
#[test]
fn a_definition_that_only_reads_an_include_is_fully_read() {
    let base = generated_project(&format!(
        "const names = [\"a\"].map(n => helpers.label(n));\n{LISTED}"
    ));
    let mut base = with(
        base,
        "includes/helpers.js",
        "const label = (n) => n;\nmodule.exports = { label };\n",
    );
    base.remove("definitions/reader.sqlx");
    let keep = ["other".to_string(), "listed".to_string()];
    let result = reduce_files(base, &keep, &options()).unwrap();
    let shown = serde_json::to_string_pretty(&result.to_json()).unwrap();
    assert!(
        shown.contains("hidden") && !result.removed.is_empty(),
        "{shown}"
    );
}

/// The items a definition loops over are not known when something changes the list.
#[test]
fn a_loop_over_a_list_that_changes_is_not_fully_read() {
    let script = "helpers.LIST.forEach(name => publish(name).query(ctx => `SELECT id FROM ${ctx.ref(\"staged\")}`));\n";
    for (include, setup) in [
        (
            "const LIST = [\"listed\"];\nLIST.push(\"built\");\nmodule.exports = { LIST };\n",
            "",
        ),
        (
            "module.exports = { LIST: [\"listed\"] };\n",
            "helpers.LIST.push(\"built\");\n",
        ),
    ] {
        let base = generated_project(&format!("{setup}{script}"));
        let base = with(base, "includes/helpers.js", include);
        let head = with(
            base.clone(),
            "includes/helpers.js",
            &format!("{include}// edited\n"),
        );
        let verification = verify(base, head, &["reader", "other"]);
        assert_eq!(
            label(&verification, "reader").0,
            "unknown",
            "{include}{setup}"
        );
        assert_eq!(label(&verification, "other").0, "unchanged");
    }
}
