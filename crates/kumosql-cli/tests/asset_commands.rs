//! End-to-end tests of the data-asset commands: workbook (show, find, tables, patch), notebook
//! (timeline), assets (ingest, the six questions, sources, refresh) and rename-asset (plan,
//! apply, check). The workbook and notebook are the kumosql-assets crate's own fixtures, copied
//! into each test's folder so a patch never touches the originals.

mod common;

use common::{assets_fixture, Env};
use serde_json::Value;

fn workbook(env: &Env) -> String {
    let data = std::fs::read(assets_fixture("sales_overview.twb")).unwrap();
    let path = env.path("sales_overview.twb");
    std::fs::write(&path, data).unwrap();
    path.display().to_string()
}

// ---------------------------------------------------------------------------------- workbook

#[test]
fn workbook_show_find_and_tables_only_print() {
    let env = Env::new();
    let book = workbook(&env);
    let before = std::fs::read(&book).unwrap();

    let show = env.run(&["workbook", "show", &book]);
    show.expect(0);
    assert!(
        show.stdout
            .starts_with("Tableau workbook sales_overview.twb"),
        "{}",
        show.stdout
    );
    assert!(show.stdout.contains("DATA SOURCE Orders (sales)"));
    let capped = env.run(&["workbook", "show", &book, "--max-chars", "400"]);
    assert!(
        capped.stdout.contains("past the 400-character cap"),
        "{}",
        capped.stdout
    );
    let json = env.run(&["workbook", "show", &book, "--json"]);
    json.expect(0);
    assert_eq!(json.json()["datasources"].as_array().unwrap().len(), 3);

    let find = env.run(&["workbook", "find", &book, "Profit Ratio"]);
    find.expect(0);
    assert!(
        find.stdout
            .contains("formula: SUM([Profit]) / SUM([Sales])"),
        "{}",
        find.stdout
    );
    let found = env.run(&["workbook", "find", &book, "profit ratio", "--json"]);
    assert_eq!(found.json()["matches"][0]["caption"], "Profit Ratio");
    // nothing matches: exit 1, with near names
    env.run(&["workbook", "find", &book, "no such field"])
        .expect(1);
    let table = env.run(&["workbook", "find", &book, "--table", "sales.orders"]);
    table.expect(0);
    assert!(
        table.stdout.contains("read by 2 relations"),
        "{}",
        table.stdout
    );
    env.run(&["workbook", "find", &book, "--table", "nowhere.at_all"])
        .expect(1);
    // a field and --table together, or neither, is a usage error
    env.run(&["workbook", "find", &book]).expect(2);
    env.run(&["workbook", "find", &book, "Sales", "--table", "orders"])
        .expect(2);

    let tables = env.run(&["workbook", "tables", &book]);
    tables.expect(0);
    assert!(
        tables
            .stdout
            .contains("acme-analytics.sales.orders  (table)"),
        "{}",
        tables.stdout
    );
    let tables = env.run(&["workbook", "tables", &book, "--json"]);
    assert_eq!(tables.json()[0]["connection_class"], "bigquery");

    env.run(&["workbook", "show", "missing.twb"]).expect(2);
    assert_eq!(
        std::fs::read(&book).unwrap(),
        before,
        "show/find/tables only print"
    );
}

#[test]
fn workbook_patch_previews_writes_copies_and_refuses() {
    let env = Env::new();
    let book = workbook(&env);
    let before = std::fs::read(&book).unwrap();
    let rename = [
        "workbook",
        "patch",
        &book,
        "rename-field",
        "Profit Ratio",
        "Margin %",
    ];

    let preview = env.run(&rename);
    preview.expect(0);
    assert!(
        preview.stdout.starts_with("PATCH rename-field:"),
        "{}",
        preview.stdout
    );
    assert!(preview.stdout.contains("not written: this was a preview"));
    assert_eq!(
        std::fs::read(&book).unwrap(),
        before,
        "a preview writes nothing"
    );

    let report = env.run(&[&rename[..], &["--json"]].concat());
    report.expect(0);
    let report = report.json();
    assert_eq!(report["patch"], "rename-field");
    assert!(report["written"].is_null());
    assert_ne!(report["sha256_before"], report["sha256_after"]);

    // --output writes a copy (same suffix only), --apply the file itself
    env.run(&[&rename[..], &["--output", "copy.twbx"]].concat())
        .expect(2);
    let copy = env.run(&[&rename[..], &["--output", "copy.twb"]].concat());
    copy.expect(0);
    assert!(copy.stdout.contains("written: copy.twb"), "{}", copy.stdout);
    assert!(env.read("copy.twb").contains("Margin %"));
    assert_eq!(std::fs::read(&book).unwrap(), before);
    env.run(&[&rename[..], &["--apply", "--output", "x.twb"]].concat())
        .expect(2);
    env.run(&[&rename[..], &["--apply"]].concat()).expect(0);
    assert_ne!(std::fs::read(&book).unwrap(), before);
    assert!(std::fs::read_to_string(&book).unwrap().contains("Margin %"));

    // a refused patch exits 3 and writes nothing
    let after = std::fs::read(&book).unwrap();
    let refused = env.run(&[
        "workbook",
        "patch",
        &book,
        "rename-field",
        "No Such Field",
        "X",
        "--apply",
    ]);
    refused.expect(3);
    assert!(
        refused.stderr.contains("REFUSED (rename-field)"),
        "{}",
        refused.stderr
    );
    assert!(refused.stderr.contains("Nothing was written."));
    let refused = env.run(&[
        "workbook",
        "patch",
        &book,
        "set-format",
        "No Such Field",
        "p0%",
        "--json",
    ]);
    refused.expect(3);
    assert!(refused.json()["refused"].is_string());
    assert_eq!(std::fs::read(&book).unwrap(), after);
}

// ---------------------------------------------------------------------------------- notebook

#[test]
fn notebook_timeline_is_capped_selectable_and_read_only() {
    let env = Env::new();
    let notebook = assets_fixture("region_analysis.ipynb");
    let notebook = notebook.to_str().unwrap();
    let text = env.run(&["notebook", "timeline", notebook]);
    text.expect(0);
    assert!(
        text.stdout
            .starts_with("notebook region_analysis.ipynb (nbformat 4.5"),
        "{}",
        text.stdout
    );
    assert!(text.stdout.contains("cell 6: KeyError: 'target'"));
    let capped = env.run(&["notebook", "timeline", notebook, "--max-chars", "500"]);
    assert!(
        capped.stdout.contains("cells not shown"),
        "{}",
        capped.stdout
    );
    let errors = env.run(&["notebook", "timeline", notebook, "--errors-only", "--json"]);
    errors.expect(0);
    let data = errors.json();
    assert_eq!(data["cells"], 7);
    let shown: Vec<u64> = data["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["cell"].as_u64())
        .collect();
    assert_eq!(shown, [6], "{data}");
    let some = env.run(&["notebook", "timeline", notebook, "--cells", "1-2", "--json"]);
    assert_eq!(some.json()["selected"], serde_json::json!([1, 2]));
    env.run(&["notebook", "timeline", notebook, "--cells", "x-y"])
        .expect(2);
    env.write("not.ipynb", "{\"no\": \"cells\"}");
    let bad = env.run(&["notebook", "timeline", "not.ipynb"]);
    bad.expect(2);
    assert!(
        bad.stderr.contains("not a Jupyter notebook"),
        "{}",
        bad.stderr
    );
    env.run(&["notebook", "timeline", "missing.ipynb"])
        .expect(2);
}

// ---------------------------------------------------------------------------------- assets

fn ingest(env: &Env) -> String {
    env.project("proj");
    env.write(
        "proj/docs/orders.md",
        "# Orders\n\nThe cleaned rows live in p.staging.stg_orders.\n",
    );
    let index = env.path("index/assets.json").display().to_string();
    let run = env.run(&[
        "assets",
        "--index",
        &index,
        "ingest",
        "dataform",
        "proj",
        "--no-git",
        "--scan",
        "proj/docs",
    ]);
    run.expect(0);
    let out = run.json();
    assert_eq!(out["read"]["models"], 3, "{out}");
    assert!(out["references"]["references"].as_u64().unwrap() > 0);
    index
}

#[test]
fn assets_ingests_and_answers_one_bounded_question_per_call() {
    let env = Env::new();
    let index = ingest(&env);
    let before = env.snapshot("proj");
    let ask = |args: &[&str]| env.run(&[&["assets", "--index", index.as_str()][..], args].concat());

    let writers = ask(&["writers", "p.analytics.order_totals"]);
    writers.expect(0);
    let writers = writers.json();
    assert_eq!(writers["counts"]["code_writers"], 1, "{writers}");
    assert!(writers["answer"]
        .as_str()
        .unwrap()
        .contains("written by 1 in code"));

    let readers = ask(&["readers", "stg_orders"]);
    readers.expect(0);
    assert!(
        readers.stdout.len() <= 2_200,
        "answers are bounded: {}",
        readers.stdout.len()
    );
    for question in [
        &["freshness", "p.analytics.order_totals"][..],
        &["owner", "order_totals"][..],
        &["where-defined", "total"][..],
        &["where-defined", "status", "--table", "order_totals"][..],
    ] {
        let run = ask(question);
        run.expect(0);
        assert!(
            run.json()["answer"].is_string(),
            "{question:?}: {}",
            run.stdout
        );
    }
    let refs = ask(&["references", "p.staging.stg_orders", "--max-bytes", "20000"]);
    refs.expect(0);
    let refs = refs.json();
    assert!(
        refs["counts"]["references"].as_u64().unwrap() >= 3,
        "{refs}"
    );
    assert!(
        refs.to_string().contains("orders.md"),
        "the --scan folder is searched"
    );
    let kind = ask(&[
        "references",
        "stg_orders",
        "--kind",
        "framework_ref",
        "--max-bytes",
        "1000",
    ]);
    kind.expect(0);
    let compact = serde_json::to_string(&kind.json()).unwrap();
    assert!(
        compact.len() <= 1_000,
        "compact JSON exceeded --max-bytes 1000: {} bytes",
        compact.len()
    );

    // a table the index does not know: exit 1 and what to ask instead
    let unknown = ask(&["writers", "no_such_table"]);
    unknown.expect(1);
    assert!(unknown.json()["error"]
        .as_str()
        .unwrap()
        .contains("no table named"));

    let sources = ask(&["sources"]);
    sources.expect(0);
    let sources: Value = sources.json();
    assert_eq!(sources["sources"][0]["kind"], "dataform");
    ask(&["status"]).expect(0);
    let refreshed = ask(&["refresh"]);
    refreshed.expect(0);
    assert_eq!(refreshed.json()["sources"].as_array().unwrap().len(), 1);

    // other sources: job history (and its gaps), a boundary file, docs
    env.write(
        "jobs.json",
        r#"[{"job_id": "j1", "creation_time": "2026-11-01T00:00:00Z", "user_email": "ana@example.com",
             "project_id": "other", "destination_table": {"project_id": "p", "dataset_id": "analytics", "table_id": "order_totals"},
             "referenced_tables": [{"project_id": "p", "dataset_id": "staging", "table_id": "stg_orders"}], "query": "SELECT 1"}]"#,
    );
    ask(&[
        "ingest",
        "jobs",
        "jobs.json",
        "--unavailable",
        "prod=403 access denied",
    ])
    .expect(0);
    let readers = ask(&[
        "readers",
        "p.staging.stg_orders",
        "--principals",
        "hide",
        "--since",
        "2000-01-01",
    ]);
    readers.expect(0);
    assert!(
        !readers.stdout.contains("ana@example.com"),
        "hide drops people: {}",
        readers.stdout
    );
    ask(&["ingest", "jobs", "--unavailable", "=no project"]).expect(2);
    ask(&["ingest", "docs", "proj/docs"]).expect(0);
    ask(&["ingest", "docs", "missing-folder"]).expect(2);
    assert_eq!(
        env.snapshot("proj"),
        before,
        "ingest and questions never edit the project"
    );

    // no index yet: questions fail with how to build one
    let none = env.run(&["assets", "--index", "nowhere.json", "writers", "x"]);
    none.expect(2);
    assert!(
        none.stderr.contains("kumosql assets ingest"),
        "{}",
        none.stderr
    );
    // the default index lives in the data folder
    env.run(&["assets", "ingest", "dataform", "proj", "--no-git"])
        .expect(0);
    assert!(env.path("kumosql-home/asset-index/assets.json").is_file());
}

// ---------------------------------------------------------------------------------- rename-asset

#[test]
fn rename_asset_plans_applies_and_checks() {
    let env = Env::new();
    let index = ingest(&env);
    let before = env.snapshot("proj");
    let rename =
        |args: &[&str]| env.run(&[&["rename-asset", "--index", index.as_str()][..], args].concat());

    // the plan only reads; -o saves it
    let plan = rename(&[
        "p.staging.stg_orders",
        "stg_orders_v2",
        "--plan",
        "-o",
        "plans/rename.json",
    ]);
    plan.expect(0);
    assert!(
        plan.stdout.starts_with("RENAME PLAN: 1 table(s)"),
        "{}",
        plan.stdout
    );
    assert!(plan.stdout.contains("Saved the plan to"));
    assert!(env.path("plans/rename.json").is_file());
    assert_eq!(env.snapshot("proj"), before, "a plan writes nothing");
    let json = rename(&["p.staging.stg_orders", "stg_orders_v2", "--json"]);
    json.expect(0);
    assert_eq!(json.json()["ready"], true);

    // a check before the apply finds every old reference: exit 1
    let check = env.run(&["rename-asset", "--check", "plans/rename.json"]);
    check.expect(1);
    assert!(check.stdout.starts_with("CHECK FAILED"), "{}", check.stdout);
    // the same with names and a folder, no index at all
    env.run(&[
        "rename-asset",
        "p.staging.stg_orders",
        "stg_orders_v2",
        "--check",
        "--root",
        "proj",
    ])
    .expect(1);

    // apply writes, then checks
    let applied = env.run(&["rename-asset", "--apply", "plans/rename.json"]);
    applied.expect(0);
    assert!(applied.stdout.starts_with("APPLIED:"), "{}", applied.stdout);
    assert!(applied.stdout.contains("CHECK PASSED"));
    assert!(env
        .read("proj/definitions/order_totals.sqlx")
        .contains("ref(\"stg_orders_v2\")"));
    assert!(env
        .read("proj/docs/orders.md")
        .contains("p.staging.stg_orders_v2"));
    assert!(env.path("proj/definitions/stg_orders_v2.sqlx").is_file());
    env.run(&["rename-asset", "--check", "plans/rename.json"])
        .expect(0);
    let json = env.run(&["rename-asset", "--check", "plans/rename.json", "--json"]);
    assert_eq!(json.json()["passed"], true);
    // the same plan again: its files changed since, so it is refused and nothing is written
    let snapshot = env.snapshot("proj");
    env.run(&["rename-asset", "--apply", "plans/rename.json"])
        .expect(3);
    assert_eq!(env.snapshot("proj"), snapshot);

    // usage errors: odd names, an unknown table, a plan file and names together, no index
    rename(&["only_one"]).expect(2);
    rename(&["p.no.such_table", "x"]).expect(2);
    env.run(&["rename-asset", "a", "b", "--apply", "plans/rename.json"])
        .expect(2);
    env.run(&["rename-asset", "--check"]).expect(2);
    env.run(&["rename-asset", "--index", "nowhere.json", "a", "b"])
        .expect(2);
    // pairs from a file
    env.write(
        "pairs.txt",
        "# old new\np.analytics.order_totals order_totals_v2\n",
    );
    // the index read the files before the apply: a plan now is refused until it reads them again
    rename(&["--pairs", "pairs.txt"]).expect(3);
    let batch = rename(&["--pairs", "pairs.txt", "--rescan"]);
    batch.expect(0);
    assert!(
        batch
            .stdout
            .contains("order_totals -> p.analytics.order_totals_v2"),
        "{}",
        batch.stdout
    );
}
