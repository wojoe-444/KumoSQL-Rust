//! End-to-end tests of the commands over Dataform projects: pipeline-report, compare-outputs,
//! scopes, change-report, ci-check, incremental-report, prove-tables, consolidate-tables,
//! equivalence, refactor, minimize-tables, reduce-project, shared-model and workflow-configs.

mod common;

use common::{mcp_session, Env, ORDERS, SETTINGS};
use serde_json::json;

// ---------------------------------------------------------------------------------- pipeline-report

#[test]
fn pipeline_report_describes_the_whole_project() {
    let env = Env::new();
    let project = env.project("proj");
    let run = env.run(&["pipeline-report", project.to_str().unwrap()]);
    run.expect(0);
    let report = run.json();
    assert_eq!(report["models"], 3);
    assert_eq!(report["sources"], json!(["p.raw.orders"]));
    let order: Vec<&str> = report["order"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    let staging = order
        .iter()
        .position(|m| *m == "p.staging.stg_orders")
        .unwrap();
    let totals = order
        .iter()
        .position(|m| *m == "p.analytics.order_totals")
        .unwrap();
    assert!(staging < totals, "{order:?}");
    assert!(report["coverage"].is_object());

    env.run(&["pipeline-report", "proj", "-o", "report.json"])
        .expect(0);
    let saved: serde_json::Value = serde_json::from_str(&env.read("report.json")).unwrap();
    assert_eq!(saved, report, "the report is deterministic");

    env.run(&["pipeline-report", "missing-folder"]).expect(2);
    env.run(&["pipeline-report"]).expect(2);
}

#[test]
fn pipeline_report_includes_duplicates_and_honors_thresholds() {
    let env = Env::new();
    let sql = "SELECT o.id, o.customer_id, o.amount, o.created_at FROM `proj.raw.orders` AS o JOIN `proj.raw.customers` AS c ON o.customer_id = c.id WHERE o.amount > 0";
    env.write("copies/copy_a.sql", sql);
    env.write("copies/copy_b.sql", sql);
    env.write("copies/variant.sql", &format!("{sql} AND c.country = 'US'"));

    let run = env.run(&["pipeline-report", "copies"]);
    run.expect(0);
    let report = run.json();
    let duplicates = report["duplicates"].as_array().unwrap();
    assert_eq!(duplicates.len(), 1);
    let occurrences = duplicates[0]["occurrences"].as_array().unwrap();
    assert_eq!(occurrences.len(), 2);
    assert!(occurrences[0].as_str().unwrap().ends_with("copy_a (query)"));
    assert_eq!(report["near_duplicates"].as_array().unwrap().len(), 1);

    let strict = env.run(&["pipeline-report", "copies", "--similarity", "1"]);
    strict.expect(0);
    assert_eq!(strict.json()["duplicates"], report["duplicates"]);
    assert_eq!(strict.json()["near_duplicates"], json!([]));

    let large = env.run(&["pipeline-report", "copies", "--min-nodes", "10000"]);
    large.expect(0);
    assert_eq!(large.json()["duplicates"], json!([]));
    assert_eq!(large.json()["near_duplicates"], json!([]));

    env.run(&["pipeline-report", "copies", "--similarity", "NaN"])
        .expect(2);
}

#[test]
fn project_report_and_mcp_read_git_objects_and_refresh() {
    use kumosql_pipeline::git_repo::git;

    let env = Env::new();
    let repo = env.project("remote");
    let git = |args: &[&str]| git(args, Some(&repo), None).unwrap();
    let commit = |message| {
        git(&["add", "."]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            message,
        ]);
    };
    git(&["init", "-qb", "parity"]);
    commit("Install Dataform fixture");
    let repo = repo.to_str().unwrap();
    let report = env.run(&["pipeline-report", "--git", repo, "--branch", "parity"]);
    report.expect(0);
    assert_eq!(report.json()["models"], 3);

    env.write(
        "remote/definitions/new_model.sqlx",
        "config { type: \"view\" }\nSELECT 1 AS id\n",
    );
    commit("Add a model");

    let request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
        "name": "list_tables", "arguments": {"name_contains": "new_model"}
    }});
    let (answers, run) = mcp_session(
        &env,
        &[
            "mcp",
            "--git",
            repo,
            "--branch",
            "parity",
            "--refresh",
            "--offline",
            "--warm-wait",
            "30",
        ],
        &[request],
    );
    run.expect(0);
    assert_eq!(answers[0]["result"]["isError"], false, "{answers:?}");
    let body: serde_json::Value =
        serde_json::from_str(answers[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body["counts"]["matches"], 1, "{body:?}");
    assert!(body["tables"][0]
        .as_str()
        .unwrap()
        .starts_with("analytics.new_model | "));

    let cached = env.run(&["pipeline-report", "--git", repo, "--branch", "parity"]);
    cached.expect(0);
    assert_eq!(cached.json()["models"], 4);
}

#[test]
fn pipeline_report_assesses_a_change() {
    let env = Env::new();
    env.project("proj");
    let run = env.run(&[
        "pipeline-report",
        "proj",
        "--assess",
        "drop_column",
        "--target",
        "p.staging.stg_orders.amount",
    ]);
    run.expect(0);
    let impact = run.json();
    let affected: Vec<&str> = impact["affected"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["model"].as_str().unwrap())
        .collect();
    assert!(
        affected.contains(&"p.analytics.order_totals"),
        "{affected:?}"
    );
    assert_eq!(impact["safe_to_delete"], "unknown", "never claimed");

    env.run(&["pipeline-report", "proj", "--assess", "drop_column"])
        .expect(2);
    env.run(&[
        "pipeline-report",
        "proj",
        "--assess",
        "drop_column",
        "--target",
        "no_column_part",
    ])
    .expect(2);
}

#[test]
fn pipeline_report_release_gates_exit_3() {
    let env = Env::new();
    env.project("proj");
    env.run(&["pipeline-report", "proj", "--require-complete"])
        .expect(0);
    env.run(&["pipeline-report", "proj", "--min-coverage", "0.9"])
        .expect(0);

    // SELECT * from a source with no declared columns leaves the analysis incomplete
    env.write("star/workflow_settings.yaml", SETTINGS);
    env.write("star/definitions/orders.sqlx", ORDERS);
    env.write(
        "star/definitions/everything.sqlx",
        "config { type: \"view\" }\nSELECT * FROM ${ref(\"orders\")}\n",
    );
    let gated = env.run(&["pipeline-report", "star", "--require-complete"]);
    gated.expect(3);
    assert!(gated
        .stderr
        .contains("release gate failed (require_complete)"));
    assert_eq!(gated.json()["coverage"]["gate"]["passed"], false);
    let thresholds = env.write("thresholds.json", r#"{"min_columns_traced": 1.0}"#);
    env.run(&[
        "pipeline-report",
        "star",
        "--thresholds",
        thresholds.to_str().unwrap(),
    ])
    .expect(3);
    env.run(&["pipeline-report", "star", "--min-coverage", "7"])
        .expect(2);
}

#[test]
fn pipeline_report_samples_impact_reports_deterministically() {
    let env = Env::new();
    env.project("proj");
    let first = env.run(&[
        "pipeline-report",
        "proj",
        "--sample-impact",
        "2",
        "--seed",
        "s1",
    ]);
    first.expect(0);
    let sheet = first.json();
    assert_eq!(sheet.as_array().unwrap().len(), 2);
    assert!(sheet[0]["sample_id"].is_string());
    let again = env.run(&[
        "pipeline-report",
        "proj",
        "--sample-impact",
        "2",
        "--seed",
        "s1",
    ]);
    assert_eq!(again.stdout, first.stdout);
}

// ---------------------------------------------------------------------------------- scopes

#[test]
fn scopes_are_saved_in_the_data_folder_and_limit_reports() {
    let env = Env::new();
    env.project("proj");
    env.run(&["scopes", "add", "Analytics", "--field", "dataset=analytics"])
        .expect(0);
    let listed = env.run(&["scopes", "list"]);
    listed.expect(0);
    let scope: serde_json::Value =
        serde_json::from_str(listed.stdout.lines().next().unwrap()).unwrap();
    assert_eq!(scope["name"], "Analytics");
    assert!(
        env.home.join("state.json").is_file(),
        "saved in KUMOSQL_HOME"
    );

    let report = env.run(&["pipeline-report", "proj", "--scope", "Analytics"]);
    report.expect(0);
    assert_eq!(
        report.json()["scope"]["models"],
        json!(["p.analytics.order_totals", "p.analytics.order_totals_copy"])
    );
    env.run(&["pipeline-report", "proj", "--scope", "Nope"])
        .expect(2);

    env.run(&[
        "scopes",
        "add",
        "Views",
        "--rule",
        r#"{"field": "kind", "op": "in", "value": ["view"]}"#,
    ])
    .expect(0);
    assert_eq!(env.run(&["scopes", "list"]).stdout.lines().count(), 2);
    env.run(&[
        "scopes",
        "add",
        "Both",
        "--field",
        "kind=view",
        "--rule",
        "{}",
    ])
    .expect(2);
    env.run(&["scopes", "add", "Broken", "--rule", "not json"])
        .expect(2);

    let fields = env.run(&["scopes", "fields", "--root", "proj"]);
    fields.expect(0);
    assert!(fields
        .stdout
        .lines()
        .any(|l| l.starts_with("dataset\tmodel\ttext")));

    env.run(&["scopes", "remove", "Views"]).expect(0);
    env.run(&["scopes", "remove", "Views"]).expect(2);
}

// ---------------------------------------------------------------------------------- compare-outputs

#[test]
fn compare_outputs_generates_comparison_sql() {
    let env = Env::new();
    env.project("proj");
    let schema = env.source_schema();
    let schema = schema.to_str().unwrap();
    let compare = env.run(&[
        "compare-outputs",
        "compare",
        "proj",
        "--source-schema",
        schema,
        "--after-dataset-suffix",
        "_dev",
    ]);
    compare.expect(0);
    assert!(compare.stdout.contains("FARM_FINGERPRINT"));
    assert!(compare.stdout.contains("`p.analytics_dev.order_totals`"));

    let fingerprint = env.run(&[
        "compare-outputs",
        "fingerprint",
        "proj",
        "--source-schema",
        schema,
        "--side",
        "after",
        "--after-table-suffix",
        "_v2",
    ]);
    fingerprint.expect(0);
    assert!(fingerprint.stdout.contains("`p.analytics.order_totals_v2`"));

    let drill = env.run(&[
        "compare-outputs",
        "drilldown",
        "proj",
        "--source-schema",
        schema,
        "--after-dataset",
        "scratch",
        "--model",
        "p.analytics.order_totals",
        "--keys",
        "status",
        "--limit",
        "5",
    ]);
    drill.expect(0);
    assert!(drill.stdout.contains("`p.scratch.order_totals`"));

    env.run(&["compare-outputs", "compare", "proj", "--normalize", "nope"])
        .expect(2);
}

#[test]
fn compare_outputs_summarize_exit_codes() {
    let env = Env::new();
    let row = |model: &str, column: &str, matches: bool| {
        json!({"model": model, "column_name": column, "before_rows": 3, "after_rows": 3,
               "before_checksum": "1", "after_checksum": if matches { "1" } else { "2" },
               "matches": matches})
    };
    let same = env.write(
        "same.json",
        &json!([row("m", "*", true), row("m", "id", true)]).to_string(),
    );
    let run = env.run(&["compare-outputs", "summarize", same.to_str().unwrap()]);
    run.expect(0);
    assert_eq!(run.stdout, "m: match\n");

    let differs = env.write(
        "differs.json",
        &json!([row("m", "*", false), row("m", "id", false)]).to_string(),
    );
    let run = env.run(&["compare-outputs", "summarize", differs.to_str().unwrap()]);
    run.expect(3);
    assert!(
        run.stdout.starts_with("m: mismatch (values differ in id)"),
        "{}",
        run.stdout
    );

    let empty = env.write("empty.json", "[]");
    env.run(&["compare-outputs", "summarize", empty.to_str().unwrap()])
        .expect(2);
}

// ---------------------------------------------------------------------------------- change-report / ci-check

#[test]
fn change_report_feeds_ci_check() {
    let env = Env::new();
    env.project("base");
    env.project("head");
    env.write(
        "head/definitions/stg_orders.sqlx",
        "config { type: \"view\", schema: \"staging\" }\nSELECT id, amount, status FROM ${ref(\"orders\")} WHERE amount >= 1\n",
    );
    let cost = env.write(
        "cost.json",
        r#"{"staging.stg_orders": {"basis": "estimate", "before": 10, "after": 12}}"#,
    );
    let run = env.run(&[
        "change-report",
        "base",
        "head",
        "--cost",
        cost.to_str().unwrap(),
        "--title",
        "Nightly",
        "-o",
        "report.json",
    ]);
    run.expect(0);
    let report: serde_json::Value = serde_json::from_str(&env.read("report.json")).unwrap();
    let change = &report["report"]["changes"][0];
    assert_eq!(change["model"], "staging.stg_orders");
    assert_eq!(change["verification"]["label"], "unproven");
    assert_eq!(change["cost"]["basis"], "estimate");
    let consumers = change["consumers"]["models"].as_array().unwrap();
    assert_eq!(consumers.len(), 2);

    let check = env.run(&["ci-check", "report.json", "--comment-out", "comment.md"]);
    check.expect(0);
    assert_eq!(check.json()["conclusion"], "neutral");
    let comment = env.read("comment.md");
    assert!(comment.contains("<!-- kumosql-change-report -->"));
    assert!(comment.contains("staging.stg_orders"));

    let strict = env.run_with_stdin(
        &[
            "ci-check",
            "-",
            "--fail-on-unproven",
            "--exit-code",
            "--check-out",
            "check.json",
        ],
        &env.read("report.json"),
    );
    strict.expect(3);
    let saved: serde_json::Value = serde_json::from_str(&env.read("check.json")).unwrap();
    assert_eq!(saved["conclusion"], "failure");

    let bad_cost = env.write("bad-cost.json", r#"{"x": {"basis": "guess"}}"#);
    env.run(&[
        "change-report",
        "base",
        "head",
        "--cost",
        bad_cost.to_str().unwrap(),
    ])
    .expect(2);
    env.run(&["change-report", "base", "missing"]).expect(2);
}

#[test]
fn ci_check_without_a_readable_report_is_neutral() {
    let env = Env::new();
    let run = env.run(&["ci-check", "missing.json", "--exit-code"]);
    run.expect(0);
    assert_eq!(run.json()["conclusion"], "neutral");
    assert!(run.stderr.contains("could not read report"));
}

// ---------------------------------------------------------------------------------- incremental-report

#[test]
fn incremental_report_checks_incremental_models() {
    let env = Env::new();
    env.write("inc/workflow_settings.yaml", SETTINGS);
    env.write(
        "inc/definitions/events.sqlx",
        "config { type: \"declaration\", database: \"p\", schema: \"raw\", name: \"events\" }\n",
    );
    env.write(
        "inc/definitions/events_inc.sqlx",
        "config { type: \"incremental\", uniqueKey: [\"id\"] }\nSELECT id, amount, updated_at FROM ${ref(\"events\")}\n${when(incremental(), `WHERE updated_at > (SELECT MAX(updated_at) FROM ${self()})`)}\n",
    );
    let run = env.run(&["incremental-report", "inc", "--seeds", "3"]);
    run.expect(0);
    assert!(
        run.stdout.starts_with("1 incremental models"),
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains("append_only:"));

    let json = env.run(&["incremental-report", "inc", "--seeds", "3", "--json"]);
    json.expect(0);
    let value = json.json();
    assert_eq!(value["rows"][0]["model"], "p.analytics.events_inc");
    assert!(value["summary"]["mutable"].is_object());

    env.run(&["incremental-report", "missing"]).expect(2);
}

// ---------------------------------------------------------------------------------- prove-tables / consolidate-tables

#[test]
fn prove_tables_exit_codes() {
    let env = Env::new();
    env.project("proj");
    let same = env.run(&[
        "prove-tables",
        "order_totals",
        "order_totals_copy",
        "--project",
        "proj",
    ]);
    same.expect(0);
    assert_eq!(same.json()["status"], "equivalent");
    let different = env.run(&[
        "prove-tables",
        "order_totals",
        "stg_orders",
        "--project",
        "proj",
    ]);
    different.expect(2);
    assert_ne!(different.json()["status"], "equivalent");
    let missing = env.run(&["prove-tables", "order_totals", "nope", "--project", "proj"]);
    missing.expect(2);
    assert!(missing.stderr.contains("nope"));
}

#[test]
fn consolidate_tables_proves_a_fold_and_refuses_unsafe_ones() {
    let env = Env::new();
    env.write("fold/workflow_settings.yaml", SETTINGS);
    env.write("fold/definitions/orders.sqlx", ORDERS);
    env.write(
        "fold/definitions/stage.sqlx",
        "config { type: \"table\" }\nSELECT id, amount FROM ${ref(\"orders\")} WHERE amount > 0\n",
    );
    env.write(
        "fold/definitions/final.sqlx",
        "config { type: \"table\" }\nSELECT id FROM ${ref(\"stage\")}\n",
    );
    let before = env.snapshot("fold");
    let run = env.run(&["consolidate-tables", "fold", "final", "stage"]);
    run.expect(0);
    let value = run.json();
    assert_eq!(value["status"], "equivalent");
    assert!(value["sql"].as_str().unwrap().contains("p.raw.orders"));
    assert_eq!(
        env.snapshot("fold"),
        before,
        "a preview: nothing is written"
    );

    // stg_orders is still read by a table outside the fold
    env.project("proj");
    let refused = env.run(&["consolidate-tables", "proj", "order_totals", "stg_orders"]);
    refused.expect(2);
    assert_eq!(refused.json()["status"], "refused");
    assert!(refused.stderr.contains("order_totals_copy"));
}

// ---------------------------------------------------------------------------------- equivalence

#[test]
fn equivalence_entries_round_trip() {
    let env = Env::new();
    let saved = env.run(&[
        "equivalence",
        "add",
        "p.analytics.order_totals",
        "p.analytics.order_totals_copy",
        "--whole",
    ]);
    saved.expect(0);
    assert!(saved.stdout.starts_with("saved p.analytics.order_totals"));
    env.run(&[
        "equivalence",
        "add",
        "p.a.left",
        "p.a.right",
        "amount=amount_usd",
        "--status",
        "differs",
        "--explanation",
        "currency",
    ])
    .expect(0);

    let all = env.run(&["equivalence", "list"]);
    all.expect(0);
    assert_eq!(all.json().as_array().unwrap().len(), 2);
    let by_table = env.run(&["equivalence", "list", "--table", "order_totals_copy"]);
    assert_eq!(by_table.json().as_array().unwrap().len(), 1);
    let by_column = env.run(&["equivalence", "list", "--column", "amount_usd"]);
    assert_eq!(by_column.json()[0]["status"], "differs");
    let by_status = env.run(&["equivalence", "list", "--status", "equal"]);
    assert_eq!(by_status.json()[0]["whole"], true);

    // a second equivalence for the same right table is refused
    env.run(&[
        "equivalence",
        "add",
        "p.x.other",
        "p.analytics.order_totals_copy",
        "--whole",
    ])
    .expect(2);
    env.run(&["equivalence", "add", "p.a.l", "p.a.r", "no_equals_sign"])
        .expect(2);

    let removed = env.run(&["equivalence", "remove", "p.analytics.order_totals_copy"]);
    removed.expect(0);
    assert_eq!(removed.stdout, "removed\n");
    let again = env.run(&["equivalence", "remove", "p.analytics.order_totals_copy"]);
    assert_eq!(again.stdout, "nothing to remove\n");
}

// ---------------------------------------------------------------------------------- refactor

#[test]
fn refactor_searches_proved_moves_without_editing_the_project() {
    let env = Env::new();
    env.project("proj");
    let before = env.snapshot("proj");
    let run = env.run(&[
        "refactor",
        "proj",
        "--protect",
        "order_totals",
        "--editable",
        "stg_orders",
        "--editable",
        "order_totals_copy",
        "--max-seconds",
        "30",
        "--save",
    ]);
    run.expect(0);
    let value = run.json();
    assert_eq!(value["classes"]["protected"], 1);
    assert_eq!(value["classes"]["editable"], 2);
    let best = &value["front"][0];
    assert!(best["deleted"]
        .as_array()
        .unwrap()
        .contains(&json!("p.analytics.order_totals_copy")));
    assert_eq!(env.snapshot("proj"), before, "read only");

    // --save kept the choices in the data folder: a run without flags reuses them
    let reused = env.run(&["refactor", "proj", "--max-seconds", "30"]);
    reused.expect(0);
    assert_eq!(reused.json()["classes"], value["classes"]);

    env.run(&["refactor", "proj", "--protect-scope", "No Such Scope"])
        .expect(2);
}

// ---------------------------------------------------------------------------------- minimize-tables

#[test]
fn minimize_tables_reads_a_case_file_or_stdin() {
    let env = Env::new();
    let case = json!({
        "tables": {
            "stage": "SELECT id, amount FROM src WHERE amount > 0",
            "final": "SELECT id FROM stage"
        },
        "protected": ["final"],
        "sources": {"src": {"id": "INT64", "amount": "INT64"}}
    });
    let path = env.write("case.json", &case.to_string());
    let run = env.run(&[
        "minimize-tables",
        path.to_str().unwrap(),
        "--max-seconds",
        "30",
    ]);
    run.expect(0);
    let value = run.json();
    assert_eq!(value["removed"], json!(["stage"]));
    assert_eq!(value["proofs"]["final"]["status"], "proved");

    let piped = env.run_with_stdin(
        &["minimize-tables", "-", "--max-seconds", "30"],
        &case.to_string(),
    );
    piped.expect(0);
    assert_eq!(piped.json()["removed"], json!(["stage"]));

    env.run_with_stdin(&["minimize-tables", "-"], r#"{"tables": {}}"#)
        .expect(2);
    env.run_with_stdin(&["minimize-tables", "-"], "not json")
        .expect(2);
}

// ---------------------------------------------------------------------------------- reduce-project

#[test]
fn reduce_project_previews_by_default_and_writes_only_with_write() {
    let env = Env::new();
    env.project("proj");
    let before = env.snapshot("proj");
    let run = env.run(&[
        "reduce-project",
        "proj",
        "--keep",
        "order_totals",
        "--patch",
        "reduce.patch",
    ]);
    run.expect(0);
    let value = run.json();
    assert_eq!(value["verified"], true);
    assert!(value.get("diff").is_none(), "the diff goes to --patch");
    assert_eq!(env.snapshot("proj"), before, "preview only");
    let patch = env.read("reduce.patch");
    assert!(patch.contains("deleted file mode"), "{patch}");

    let diff = env.run(&[
        "reduce-project",
        "proj",
        "--keep",
        "order_totals",
        "--patch",
        "-",
    ]);
    diff.expect(0);
    assert_eq!(diff.stdout, patch);

    env.run(&[
        "reduce-project",
        "proj",
        "--keep",
        "order_totals",
        "--write",
    ])
    .expect(0);
    let after = env.snapshot("proj");
    assert!(
        !after.keys().any(|k| k.contains("order_totals_copy")),
        "{after:?}"
    );
    assert!(!after.keys().any(|k| k.contains("stg_orders")), "{after:?}");
    let kept = after
        .iter()
        .find(|(k, _)| k.ends_with("order_totals.sqlx"))
        .unwrap()
        .1;
    assert!(kept.contains("${ref(\"orders\")}"), "{kept}");

    env.run(&["reduce-project", "proj", "--keep", "nope"])
        .expect(2);
    env.run(&["reduce-project", "missing", "--keep", "x"])
        .expect(2);
}

// ---------------------------------------------------------------------------------- shared-model

#[test]
fn shared_model_lists_and_patches_without_editing() {
    let env = Env::new();
    env.write("shared/workflow_settings.yaml", SETTINGS);
    env.write("shared/definitions/orders.sqlx", ORDERS);
    let cte = "WITH paid AS (\n  SELECT id, amount, status FROM ${ref(\"orders\")} WHERE status = 'paid' AND amount > 10 AND id IS NOT NULL\n)\n";
    env.write(
        "shared/definitions/report_a.sqlx",
        &format!("config {{ type: \"table\" }}\n{cte}SELECT id, amount FROM paid\n"),
    );
    env.write(
        "shared/definitions/report_b.sqlx",
        &format!("config {{ type: \"view\" }}\n{cte}SELECT id FROM paid WHERE amount > 20\n"),
    );
    let before = env.snapshot("shared");
    let listed = env.run(&["shared-model", "shared"]);
    listed.expect(0);
    let group = listed.json()["groups"][0].clone();
    assert_eq!(group["extractable"], true);
    let id = group["id"].as_str().unwrap().to_string();

    let run = env.run(&[
        "shared-model",
        "shared",
        &id,
        "--patch",
        "shared.patch",
        "--name",
        "paid_orders",
    ]);
    run.expect(0);
    let patch = run.json();
    assert_eq!(patch["new_file"], "definitions/paid_orders.sqlx");
    assert!(patch["verdict"].as_str().unwrap().starts_with("proven"));
    assert!(env
        .read("shared.patch")
        .contains("+++ b/definitions/paid_orders.sqlx"));
    assert_eq!(
        env.snapshot("shared"),
        before,
        "only the patch file is written"
    );

    env.run(&["shared-model", "shared", "no-such-group"])
        .expect(2);
    env.run(&["shared-model", "missing"]).expect(2);
}

// ---------------------------------------------------------------------------------- workflow-configs

#[test]
fn workflow_configs_read_a_saved_listing_offline() {
    let env = Env::new();
    let listing = env.write(
        "configs.json",
        &json!({"workflowConfigs": [
            {"name": "projects/p/locations/us-central1/repositories/repo/workflowConfigs/nightly",
             "releaseConfig": "projects/p/locations/us-central1/repositories/repo/releaseConfigs/production",
             "cronSchedule": "0 3 * * *", "timeZone": "UTC",
             "invocationConfig": {"includedTags": ["daily"]}, "updateTime": "2026-11-01T00:00:00Z"},
            {"name": "projects/p/locations/us-central1/repositories/repo/workflowConfigs/adhoc",
             "disabled": true}
        ]})
        .to_string(),
    );
    let listing = listing.to_str().unwrap();
    let run = env.run(&[
        "workflow-configs",
        "git@github.com:org/repo.git",
        "--from-json",
        listing,
    ]);
    run.expect(0);
    let rows = run.json();
    assert_eq!(rows.as_array().unwrap().len(), 2);
    let nightly = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["WORKFLOW_CONFIGURATION"] == "nightly")
        .unwrap();
    assert_eq!(nightly["REPO"], "repo");
    assert_eq!(nightly["ACTIVE_PRODUCTION"], true);
    assert_eq!(nightly["TAGS"], "daily");
    assert!(run.stderr.contains("Matched Dataform repositories: repo"));

    env.run(&[
        "workflow-configs",
        "https://github.com/org/repo",
        "--from-json",
        listing,
        "--csv",
        "configs.csv",
    ])
    .expect(0);
    let csv = env.read("configs.csv");
    assert!(csv.starts_with("REPO,WORKFLOW_CONFIGURATION,TAGS,"));
    assert!(csv.contains("repo,nightly,daily,,False,False,0 3 * * *,UTC,False,production,True,"));

    // without a saved listing the Dataform API needs an explicit project
    let refused = env.run(&["workflow-configs", "https://github.com/org/repo"]);
    refused.expect(2);
    assert!(refused.stderr.contains("--project"));
    env.run(&[
        "workflow-configs",
        "https://github.com/org/repo",
        "--project",
        "bad/project",
    ])
    .expect(2);
}

// ---------------------------------------------------------------------------------- --timeout-ms

/// A Dataform folder where `stage` can be folded into `target` (and `unused` can go), with a
/// predicate whose proofs take far longer than 1 ms.
fn timeout_project(env: &Env, name: &str, target: &str) {
    env.write(
        &format!("{name}/workflow_settings.yaml"),
        "defaultProject: p\ndefaultDataset: d\n",
    );
    env.write(
        &format!("{name}/definitions/t.sqlx"),
        "config { type: \"declaration\", database: \"p\", schema: \"raw\", name: \"t\" }\n",
    );
    env.write(
        &format!("{name}/definitions/stage.sqlx"),
        &format!(
            "config {{ type: \"table\" }}\nSELECT x FROM ${{ref(\"t\")}} WHERE {} AND x > 5\n",
            common::slow_where()
        ),
    );
    env.write(
        &format!("{name}/definitions/{target}.sqlx"),
        "config { type: \"table\" }\nSELECT x FROM ${ref(\"stage\")} WHERE x > 4\n",
    );
    env.write(
        &format!("{name}/definitions/unused.sqlx"),
        "config { type: \"table\" }\nSELECT x FROM ${ref(\"t\")}\n",
    );
}

#[test]
fn the_proof_commands_list_timeout_ms_and_reject_values_out_of_range() {
    let env = Env::new();
    env.project("proj");
    for command in ["prove-tables", "consolidate-tables", "reduce-project"] {
        let help = env.run(&[command, "--help"]);
        help.expect(0);
        assert!(
            help.stdout.contains("--timeout-ms <MS>"),
            "{command}: {}",
            help.stdout
        );
        assert!(
            help.stdout.contains("[default: 5000]"),
            "{command}: {}",
            help.stdout
        );
    }
    for bad in ["0", "-5", "4294967296", "1.5", "abc", ""] {
        for args in [
            vec![
                "prove-tables",
                "order_totals",
                "order_totals_copy",
                "--project",
                "proj",
            ],
            vec!["consolidate-tables", "proj", "order_totals", "stg_orders"],
            vec!["reduce-project", "proj", "--keep", "order_totals"],
        ] {
            let mut command = args.clone();
            command.extend(["--timeout-ms", bad]);
            let run = env.run(&command);
            run.expect(2);
            assert!(
                run.stderr.contains("milliseconds from 1 to 4294967295"),
                "{command:?}: {}",
                run.stderr
            );
        }
    }
}

#[test]
fn prove_tables_timeout_ms_cuts_the_proof_and_never_decides_for_it() {
    let env = Env::new();
    let w = common::slow_where();
    env.write(
        "slow/slow_a.sql",
        &format!("SELECT x FROM t WHERE {w} AND x > 5"),
    );
    env.write(
        "slow/slow_b.sql",
        &format!("SELECT x FROM t WHERE x > 5 AND {w} AND x > 4"),
    );
    // unbounded, this pair takes seconds in a debug build; the limit ends each attempt early
    for extra in [
        &["--timeout-ms", "150"][..],
        &["--timeout-ms", "150", "--no-conditional"],
    ] {
        let mut args = vec!["prove-tables", "slow_a", "slow_b", "--project", "slow"];
        args.extend(extra);
        let run = env.run(&args);
        run.expect(2);
        let value = run.json();
        assert_eq!(value["status"], "unknown", "{value}");
        assert_eq!(value["timed_out"], true, "{value}");
        assert!(
            value["reason"].as_str().unwrap().contains("150 ms"),
            "{value}"
        );
        assert!(value.get("conditions").is_none());
    }

    // a limit that is not reached, the default, and the largest value change nothing
    env.project("proj");
    for extra in [
        &["--timeout-ms", "60000"][..],
        &["--timeout-ms", "4294967295"],
        &[],
    ] {
        let mut args = vec![
            "prove-tables",
            "order_totals",
            "order_totals_copy",
            "--project",
            "proj",
        ];
        args.extend(extra);
        let run = env.run(&args);
        run.expect(0);
        assert_eq!(run.json()["status"], "equivalent");
        assert!(run.json().get("timed_out").is_none());
    }
    // a pair that differs stays not proven, and is not reported as timed out
    let different = env.run(&[
        "prove-tables",
        "order_totals",
        "stg_orders",
        "--project",
        "proj",
        "--timeout-ms",
        "60000",
    ]);
    different.expect(2);
    assert!(different.json().get("timed_out").is_none());
}

#[test]
fn consolidate_tables_timeout_ms_leaves_the_fold_unproven() {
    let env = Env::new();
    timeout_project(&env, "fold", "final");
    let before = env.snapshot("fold");
    // A shortest-budget run can complete on a fast machine.
    let run = env.run(&[
        "consolidate-tables",
        "fold",
        "final",
        "stage",
        "--timeout-ms",
        "1",
    ]);
    let value = run.json();
    if value["timed_out"] == true {
        run.expect(3);
        assert_eq!(value["status"], "unknown", "{value}");
        assert!(
            value["reason"].as_str().unwrap().contains("timed out"),
            "{value}"
        );
    } else {
        run.expect(0);
        assert_eq!(value["status"], "equivalent", "{value}");
    }
    assert!(
        value["sql"].as_str().unwrap().contains("p.raw.t"),
        "the fold is still previewed"
    );
    assert_eq!(env.snapshot("fold"), before);

    for extra in [&["--timeout-ms", "60000"][..], &[]] {
        let mut args = vec!["consolidate-tables", "fold", "final", "stage"];
        args.extend(extra);
        let run = env.run(&args);
        run.expect(0);
        assert_eq!(run.json()["status"], "equivalent");
        assert!(run.json().get("timed_out").is_none());
    }
    // a refusal is not a timeout
    env.project("proj");
    let refused = env.run(&[
        "consolidate-tables",
        "proj",
        "order_totals",
        "stg_orders",
        "--timeout-ms",
        "1",
    ]);
    refused.expect(2);
    assert_eq!(refused.json()["status"], "refused");
}

#[test]
fn reduce_project_timeout_ms_counts_a_timeout_as_not_proved_and_writes_only_what_needs_no_proof() {
    let env = Env::new();
    timeout_project(&env, "red", "report");
    let before = env.snapshot("red");

    // The deterministic zero-budget cases are covered in the refactor crate. Here the
    // CLI's one-millisecond minimum may let some proof attempts finish.
    let run = env.run(&[
        "reduce-project",
        "red",
        "--keep",
        "report",
        "--timeout-ms",
        "1",
    ]);
    let value = run.json();
    run.expect(if value["verified"] == true { 0 } else { 3 });
    if value["timed_out"] == true && value["moves"] == json!([]) {
        assert!(
            value["rejected_moves"][0]["why"]
                .as_str()
                .unwrap()
                .contains("timed out"),
            "{value}"
        );
        assert_eq!(value["changed_files"], json!(["definitions/unused.sqlx"]));
    }
    assert_eq!(env.snapshot("red"), before, "a preview writes nothing");

    // --write applies what verified: the unused action goes, the unproved fold is not written
    let written = env.run(&[
        "reduce-project",
        "red",
        "--keep",
        "report",
        "--timeout-ms",
        "1",
        "--write",
    ]);
    let value = written.json();
    let verified = value["verified"] == true;
    written.expect(if verified { 0 } else { 3 });
    let after = env.snapshot("red");
    if verified {
        assert!(!after.keys().any(|k| k.contains("unused")), "{after:?}");
        let kept_stage = value["moves"] == json!([]);
        assert_eq!(after.keys().any(|k| k.ends_with("stage.sqlx")), kept_stage);
        let (_, report) = after
            .iter()
            .find(|(path, _)| path.ends_with("report.sqlx"))
            .unwrap();
        assert_eq!(report.contains("${ref(\"stage\")}"), kept_stage, "{report}");
    } else {
        assert_eq!(after, before);
    }

    // without a limit that bites (the default is 5000 ms) the fold is proved and written
    timeout_project(&env, "full", "report");
    let default = env.run(&["reduce-project", "full", "--keep", "report"]);
    default.expect(0);
    assert_eq!(
        default.json()["moves"],
        json!(["fold p.d.stage into p.d.report"])
    );
    assert!(default.json().get("timed_out").is_none());
    env.run(&[
        "reduce-project",
        "full",
        "--keep",
        "report",
        "--timeout-ms",
        "60000",
        "--write",
    ])
    .expect(0);
    let after = env.snapshot("full");
    assert!(
        !after.keys().any(|k| k.ends_with("stage.sqlx")),
        "{after:?}"
    );
}
