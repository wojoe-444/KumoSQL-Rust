//! The local asset index: ingest, edges with evidence, the six bounded answers, references.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use chrono::{DateTime, TimeZone, Utc};
use serde_json::{json, Value};

use kumosql_assets::answer::{render, size, Answer, ToolError, DEFAULT_BYTES};
use kumosql_assets::asset_index::ingest as I;
use kumosql_assets::asset_index::{parse_since, Asker, AssetIndex};

const ETL: &str = "etl@acme-core.iam.gserviceaccount.com";

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 28, 0, 0, 0).unwrap()
}

fn workbook_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sales_overview.twb")
}

fn dataform() -> Vec<(&'static str, &'static str)> {
    vec![
        ("workflow_settings.yaml", "defaultProject: acme-core\ndefaultDataset: sales\n"),
        ("definitions/raw_orders.sqlx", "config { type: \"declaration\", database: \"acme-core\", schema: \"raw\", name: \"orders_raw\" }\n"),
        (
            "definitions/stg_orders.sqlx",
            "config {\n  type: \"table\",\n  bigquery: { labels: { owner: \"team-sales\" } },\n  columns: { amount_eur: \"Order amount in euros\" }\n}\nSELECT order_id, customer_id, amount * 1.1 AS amount_eur FROM ${ref(\"orders_raw\")}\n",
        ),
        ("definitions/customer_totals.sqlx", "config { type: \"table\" }\nSELECT customer_id, SUM(amount_eur) AS total FROM ${ref(\"stg_orders\")} GROUP BY customer_id\n"),
        ("definitions/report.sqlx", "config { type: \"view\" }\nSELECT customer_id, total FROM ${ref(\"customer_totals\")} WHERE total > 10\n"),
        (
            "docs/tables.md",
            "# Sales tables\n\n## customer_totals\n\nOne row per customer, built from [stg_orders](../definitions/stg_orders.sqlx) and read by `report`.\nQuery it as acme-core.sales.customer_totals or `acme-core`.sales.customer_totals.\nThe word customer_totals in a sentence is prose, not a reference. Sales. Orders are summed.\n",
        ),
        ("CODEOWNERS", "# owners\n/definitions/ @acme/data-eng\n*.md @acme/docs\n"),
    ]
}

fn write_files(folder: &Path, files: &[(&str, &str)]) -> PathBuf {
    for (name, text) in files {
        let path = folder.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    folder.to_path_buf()
}

fn git_commit(folder: &Path, author: &str) -> bool {
    let run = |args: &[&str]| {
        Command::new("git")
            .arg("-C")
            .arg(folder)
            .args([
                "-c",
                &format!("user.name={author}"),
                "-c",
                "user.email=ana@acme.example",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    };
    run(&["init", "-q"]) && run(&["add", "-A"]) && run(&["commit", "-q", "-m", "first"])
}

#[allow(clippy::too_many_arguments)]
fn job(
    id: &str,
    when: &str,
    project: &str,
    user: &str,
    reads: &[&str],
    dest: Option<&str>,
    statement: &str,
    query: &str,
) -> Value {
    let reference = |key: &str| {
        let parts: Vec<&str> = key.split('.').collect();
        json!({"project_id": parts[0], "dataset_id": parts[1], "table_id": parts[2]})
    };
    let mut row = json!({"job_id": id, "creation_time": when, "project_id": project, "user_email": user,
                         "statement_type": statement, "referenced_tables": reads.iter().map(|k| reference(k)).collect::<Vec<_>>(),
                         "total_bytes_billed": 10, "query": query});
    if let Some(dest) = dest {
        row["destination_table"] = reference(dest);
    }
    row
}

fn jobs_export(folder: &Path) -> PathBuf {
    let mut rows: Vec<Value> = (17..27)
        .map(|d| {
            job(
                &format!("load{d}"),
                &format!("2026-11-{d:02}T06:00:00Z"),
                "acme-core",
                ETL,
                &["acme-core.raw.orders_raw"],
                Some("acme-core.sales.stg_orders"),
                "CREATE_TABLE_AS_SELECT",
                "",
            )
        })
        .collect();
    let mut fail = job(
        "loadfail",
        "2026-11-27T06:00:00Z",
        "acme-core",
        ETL,
        &["acme-core.raw.orders_raw"],
        Some("acme-core.sales.stg_orders"),
        "CREATE_TABLE_AS_SELECT",
        "",
    );
    fail["error_result"] = json!({"reason": "invalidQuery"});
    rows.push(fail);
    let ct = "acme-core.sales.customer_totals";
    rows.push(job(
        "a1",
        "2026-10-01T10:00:00Z",
        "acme-bi",
        "ana@acme.example",
        &[ct],
        None,
        "SELECT",
        "",
    ));
    rows.push(job(
        "a2",
        "2026-11-20T10:00:00Z",
        "acme-bi",
        "ana@acme.example",
        &[ct],
        None,
        "SELECT",
        "",
    ));
    rows.push(job(
        "a3",
        "2026-11-25T10:00:00Z",
        "acme-bi",
        "ana@acme.example",
        &[ct],
        None,
        "SELECT",
        "",
    ));
    rows.push(job(
        "c1",
        "2026-06-01T10:00:00Z",
        "acme-bi",
        "carol@partner.example",
        &[ct],
        None,
        "SELECT",
        "",
    ));
    rows.push(job(
        "b1",
        "2026-11-21T10:00:00Z",
        "acme-core",
        "bob@acme.example",
        &[ct],
        None,
        "SELECT",
        "",
    ));
    rows.push(job(
        "b2",
        "2026-11-22T10:00:00Z",
        "acme-core",
        "bob@acme.example",
        &[ct, "acme-core.sales.stg_orders"],
        None,
        "SELECT",
        "",
    ));
    rows.push(job(
        "v1",
        "2026-11-01T00:00:00Z",
        "acme-core",
        ETL,
        &[ct],
        Some("acme-core.sales.report"),
        "CREATE_VIEW",
        "",
    ));
    rows.push(job(
        "d1",
        "2026-11-26T09:00:00Z",
        "acme-bi",
        "dave@acme.example",
        &[],
        None,
        "SELECT",
        "SELECT * FROM `acme-core.sales.customer_totals`",
    ));
    let mut dry = job(
        "dry",
        "2026-11-26T09:00:00Z",
        "acme-bi",
        "dave@acme.example",
        &[ct],
        None,
        "SELECT",
        "",
    );
    dry["dry_run"] = json!(true);
    rows.push(dry);
    rows.push(job(
        "parent",
        "2026-11-23T09:00:00Z",
        "acme-core",
        "eve@acme.example",
        &[ct],
        None,
        "SCRIPT",
        "",
    ));
    let mut child = job(
        "child",
        "2026-11-23T09:00:01Z",
        "acme-core",
        "eve@acme.example",
        &[ct],
        None,
        "SELECT",
        "",
    );
    child["parent_job_id"] = json!("parent");
    rows.push(child);
    rows.push(job(
        "blank",
        "2026-11-23T09:00:01Z",
        "acme-core",
        "eve@acme.example",
        &[],
        None,
        "SELECT",
        "",
    ));
    rows.push(job(
        "anon",
        "2026-11-24T09:00:00Z",
        "acme-core",
        "bob@acme.example",
        &["acme-core.sales.stg_orders"],
        Some("acme-core._abc123.anon"),
        "SELECT",
        "",
    ));
    let path = folder.join("jobs.jsonl");
    let text: Vec<String> = rows.iter().map(|r| r.to_string()).collect();
    std::fs::write(&path, text.join("\n") + "\n").unwrap();
    path
}

struct Built {
    _dir: tempfile::TempDir,
    base: PathBuf,
    path: PathBuf,
    jobs: PathBuf,
    git: bool,
}

/// A Dataform project in git, job history and a workbook, all in one index (built once).
fn built() -> &'static Built {
    static BUILT: OnceLock<Built> = OnceLock::new();
    BUILT.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().to_path_buf();
        let project = write_files(&base.join("project"), &dataform());
        let git = git_commit(&project, "Ana Writer");
        let jobs = jobs_export(&base);
        let books = base.join("books");
        std::fs::create_dir_all(&books).unwrap();
        std::fs::copy(workbook_fixture(), books.join("sales_overview.twb")).unwrap();
        let path = base.join("index.json");
        let mut index = AssetIndex::open(&path, None).unwrap();
        I::ingest_dataform(&mut index, &project, None, true, &[]).unwrap();
        let unavailable = BTreeMap::from([(
            "acme-marketing".to_string(),
            "403 access denied".to_string(),
        )]);
        I::ingest_jobs(
            &mut index,
            Some(&jobs),
            "",
            &["acme-core".into(), "acme-bi".into()],
            &unavailable,
        )
        .unwrap();
        I::ingest_workbooks(&mut index, &[books]).unwrap();
        I::rescan_references(&mut index).unwrap();
        Built {
            _dir: dir,
            base,
            path,
            jobs,
            git,
        }
    })
}

fn open() -> AssetIndex {
    AssetIndex::open_read_only(&built().path).unwrap()
}

fn shown(answer: Result<Answer, ToolError>, max_bytes: usize) -> Value {
    let answer = answer.unwrap_or_else(|e| panic!("refused: {}", e.message));
    let out = render(&answer, max_bytes);
    assert!(
        size(&out) <= max_bytes,
        "{} > {max_bytes}: {out}",
        size(&out)
    );
    out
}

fn unknown(out: &Value) -> BTreeMap<String, String> {
    out["unknown"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|u| {
                    (
                        u["what"].as_str().unwrap().to_string(),
                        u["reason"].as_str().unwrap().to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

// ------------------------------------------------------------------------------- the question

#[test]
fn who_outside_its_project_read_a_table_in_the_last_90_days_is_one_call_and_names_the_gaps() {
    let index = open();
    let asker = Asker::new(&index, "show", Some(now()));
    let out = shown(
        asker.readers("customer_totals", Some("90d"), true, true, 0),
        DEFAULT_BYTES,
    );
    assert_eq!(out["outside_project"], "acme-core");
    assert!(out["since"].as_str().unwrap().starts_with("2026-08-30"));
    let readers: BTreeMap<String, Value> = out["readers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["principal"].as_str().unwrap().to_string(), r.clone()))
        .collect();
    // bob and eve run inside acme-core; carol read in June
    assert_eq!(
        readers.keys().cloned().collect::<Vec<_>>(),
        ["ana@acme.example", "dave@acme.example"]
    );
    assert_eq!(readers["ana@acme.example"]["jobs"], 3);
    assert_eq!(readers["ana@acme.example"]["project"], "acme-bi");
    assert_eq!(readers["ana@acme.example"]["confidence"], "high"); // the warehouse listed the table
    assert_eq!(readers["dave@acme.example"]["confidence"], "medium"); // read from the query text
    let gaps = unknown(&out);
    assert_eq!(
        gaps["job history for project acme-marketing"],
        "not accessible: 403 access denied"
    );
    assert!(
        gaps["job history for project acme-analytics"].contains("not ingested"),
        "{gaps:?}"
    ); // the workbook's tables live there
    assert!(gaps["reads run in other projects"].contains("logged in the project that runs it"));
    assert!(gaps["tables of some jobs"].contains("1 job(s) had neither referenced tables"));
    assert_eq!(
        out["by_project"],
        json!([{"project": "acme-bi", "readers": 2, "jobs": 4}])
    );
    assert!(!gaps.keys().any(|w| w.contains("acme-core"))); // the table's own project is not "outside"
}

#[test]
fn readers_inside_and_out_with_code_readers() {
    let index = open();
    let asker = Asker::new(&index, "show", Some(now()));
    let out = shown(
        asker.readers("acme-core.sales.customer_totals", None, false, true, 0),
        6000,
    );
    let names: BTreeSet<&str> = out["readers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["principal"].as_str().unwrap())
        .collect();
    for name in [
        "bob@acme.example",
        "eve@acme.example",
        "carol@partner.example",
    ] {
        assert!(names.contains(name), "{names:?}");
    }
    let eve = out["readers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["principal"] == "eve@acme.example")
        .unwrap();
    assert_eq!(eve["jobs"], 1); // the script's child job, not its parent as well
    let report = out["code_readers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["actor"] == "acme-core.sales.report")
        .unwrap();
    assert_eq!(report["origin"], json!(["declared", "parsed"]));
    assert_eq!(report["confidence"], "high");
    assert_eq!(report["path"], "definitions/report.sqlx");
}

#[test]
fn a_view_definition_job_is_not_a_read() {
    let index = open();
    let asker = Asker::new(&index, "show", Some(now()));
    let out = shown(
        asker.readers("customer_totals", Some("2026-11-01"), false, true, 0),
        DEFAULT_BYTES,
    );
    let readers = out["readers"].as_array().unwrap();
    assert!(readers.iter().all(|r| r["jobs"].as_u64().unwrap() > 0));
    assert!(!readers.iter().any(|r| r["principal"] == ETL)); // CREATE VIEW moved no data
}

#[test]
fn since_takes_durations_and_dates() {
    let at = |text: Option<&str>| parse_since(text, now()).unwrap().map(|t| t.to_rfc3339());
    assert!(at(Some("90d")).unwrap().starts_with("2026-08-30"));
    assert!(at(Some("12w")).unwrap().starts_with("2026-09-05"));
    assert!(at(Some("2026-09-01")).unwrap().starts_with("2026-09-01"));
    assert_eq!(at(None), None);
    assert!(parse_since(Some("last tuesday"), now())
        .unwrap_err()
        .message
        .contains("not a time"));
}

#[test]
fn stale_history_warns_by_default_and_strict_freshness_rejects() {
    let index = open();
    let asker = Asker::new(&index, "hide", Some(now() + chrono::Duration::days(7)));
    for answer in [
        asker.writers("stg_orders", 0),
        asker.readers("customer_totals", None, false, true, 0),
        asker.freshness("stg_orders"),
        asker.freshness("report"),
    ] {
        let answer = answer.unwrap();
        let bounded = render(&answer, kumosql_assets::answer::MIN_BYTES);
        assert!(bounded["answer"]
            .as_str()
            .unwrap()
            .contains("Stale job history"));
        assert!(answer
            .unknowns()
            .iter()
            .any(|(_, reason)| reason.contains("stale job history")));
    }
    let strict = asker.with_strict_freshness();
    for answer in [
        strict.writers("stg_orders", 0),
        strict.readers("customer_totals", None, false, true, 0),
        strict.freshness("stg_orders"),
        strict.freshness("report"),
    ] {
        assert!(answer.is_err_and(|e| e.message.contains("stale job history")));
    }
    assert!(Asker::new(&index, "hide", Some(now()))
        .with_strict_freshness()
        .writers("stg_orders", 0)
        .is_ok());
}

#[test]
fn a_window_older_than_the_history_is_named() {
    let index = open();
    let asker = Asker::new(&index, "show", Some(now()));
    let out = shown(
        asker.readers("customer_totals", Some("2y"), false, true, 0),
        DEFAULT_BYTES,
    );
    assert!(
        unknown(&out)
            .keys()
            .any(|w| w.starts_with("reads before 2026-")),
        "{:?}",
        unknown(&out)
    );
}

// --------------------------------------------------------------------------------- principals

#[test]
fn the_agent_default_redacts_people_but_not_service_accounts() {
    let index = open();
    let mut asker = Asker::new(&index, "redact", Some(now()));
    let out = shown(
        asker.readers("customer_totals", Some("90d"), true, true, 0),
        DEFAULT_BYTES,
    );
    let principals: Vec<String> = out["readers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["principal"].as_str().unwrap().to_string())
        .collect();
    assert!(
        principals
            .iter()
            .all(|p| p.starts_with("user:") && p.ends_with("@acme.example") && !p.contains("ana")),
        "{principals:?}"
    );
    assert_eq!(principals.iter().collect::<BTreeSet<_>>().len(), 2); // two people stay two pseudonyms
    let again = shown(
        asker.readers("customer_totals", Some("90d"), true, true, 0),
        DEFAULT_BYTES,
    );
    let again: Vec<String> = again["readers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["principal"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(again, principals); // stable within one index
    let writers = shown(asker.writers("stg_orders", 0), DEFAULT_BYTES);
    assert_eq!(writers["observed_writers"][0]["principal"], ETL); // a service account names a job, not a person
    asker.mode = "hide".into();
    let hidden = shown(
        asker.readers("customer_totals", Some("90d"), true, true, 0),
        DEFAULT_BYTES,
    );
    assert!(hidden.get("readers").is_none());
    assert_eq!(hidden["by_project"][0]["project"], "acme-bi");
    assert!(!hidden.to_string().contains('@'));
}

#[test]
fn hashed_storage_keeps_no_identity_in_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hashed.json");
    let mut index = AssetIndex::open(&path, Some(true)).unwrap();
    I::ingest_jobs(
        &mut index,
        Some(&built().jobs),
        "",
        &["acme-core".into()],
        &BTreeMap::new(),
    )
    .unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(!text.contains("ana@acme.example") && !text.contains("acme.example"));
    let index = AssetIndex::open_read_only(&path).unwrap();
    let out = shown(
        Asker::new(&index, "show", Some(now())).readers(
            "customer_totals",
            Some("90d"),
            false,
            true,
            0,
        ),
        DEFAULT_BYTES,
    );
    assert!(out["readers"].as_array().unwrap().iter().all(|r| {
        let p = r["principal"].as_str().unwrap();
        p.starts_with("user:") || p.starts_with("serviceAccount:")
    }));
    let refused = AssetIndex::open(&path, Some(false)).unwrap_err();
    assert!(
        refused.0.contains("stores principals hashed"),
        "{}",
        refused.0
    );
}

// ----------------------------------------------------------------------- writers, freshness, owner

#[test]
fn writers_name_the_model_its_file_and_the_job_that_loads_it() {
    let index = open();
    let asker = Asker::new(&index, "show", Some(now()));
    let out = shown(asker.writers("stg_orders", 0), DEFAULT_BYTES);
    let code = out["code_writers"].as_array().unwrap();
    assert_eq!(code.len(), 1, "{code:?}");
    let seen = code[0]["seen_since"].as_str().unwrap().to_string();
    assert_eq!(seen.len(), 10);
    assert_eq!(
        code[0],
        json!({"actor": "acme-core.sales.stg_orders", "kind": "model", "project": "acme-core", "origin": ["declared"],
               "confidence": "high", "path": "definitions/stg_orders.sqlx", "seen_since": seen})
    );
    let observed = out["observed_writers"].as_array().unwrap();
    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0]["jobs"], 10); // the failed attempt is not a write
    assert_eq!(observed[0]["project"], "acme-core");
    let defined = out["defined_in"].as_array().unwrap();
    assert_eq!(defined.len(), 1);
    assert_eq!(defined[0]["path"], "definitions/stg_orders.sqlx");
    assert_eq!(defined[0]["kind"], "table");
    if built().git {
        let changed = defined[0]["last_changed"].as_str().unwrap();
        assert!(
            changed.contains("Ana Writer") && !changed.contains('@'),
            "{changed}"
        );
    }
    assert!(unknown(&out).contains_key("job history for project acme-marketing"));
}

#[test]
fn freshness_from_observed_loads() {
    let index = open();
    let asker = Asker::new(&index, "show", Some(now()));
    let out = shown(asker.freshness("stg_orders"), DEFAULT_BYTES);
    assert_eq!(out["last_load"], "2026-11-26T06:00:00Z");
    assert_eq!(out["typical_interval_hours"], 24.0);
    assert_eq!(out["counts"]["loads"], 10);
    assert_eq!(out["counts"]["failed_loads"], 1);
    assert!(out["last_failed_attempt"]
        .as_str()
        .unwrap()
        .starts_with("2026-11-27"));
    assert_eq!(out["status"], "failing"); // 11-27's attempt failed
    assert!(out["answer"]
        .as_str()
        .unwrap()
        .contains("after the last good one failed"));
    assert_eq!(
        out["loaded_by"][0],
        json!({"principal": ETL, "project": "acme-core", "loads": 10, "last": "2026-11-26T06:00:00Z"})
    );
}

#[test]
fn freshness_of_a_view_is_that_of_its_inputs() {
    let index = open();
    let asker = Asker::new(&index, "show", Some(now()));
    let out = shown(asker.freshness("report"), DEFAULT_BYTES);
    assert!(out["answer"].as_str().unwrap().contains("is a view"));
    assert_eq!(
        out["inputs"],
        json!([{"table": "acme-core.sales.customer_totals", "last_load": null}])
    );
    assert!(unknown(&out).values().any(|r| r.contains("show no load")));
}

#[test]
fn a_table_never_loaded_in_the_history_says_what_it_could_not_see() {
    let index = open();
    let asker = Asker::new(&index, "show", Some(now()));
    let out = shown(asker.freshness("customer_totals"), DEFAULT_BYTES);
    assert_eq!(out["counts"]["loads"], 0);
    assert!(out["answer"].as_str().unwrap().contains("no load"));
    assert!(unknown(&out)
        .values()
        .any(|r| r.contains("streaming inserts")));
}

#[test]
fn owner_puts_declared_owners_first() {
    let index = open();
    let asker = Asker::new(&index, "show", Some(now()));
    let out = shown(asker.owner("stg_orders"), DEFAULT_BYTES);
    let owners = out["owners"].as_array().unwrap();
    assert_eq!(owners[0]["owner"], "team-sales");
    assert_eq!(owners[0]["origin"], "declared");
    assert!(owners[0]["via"].as_str().unwrap().contains("labels.owner"));
    assert!(
        owners
            .iter()
            .any(|o| o["owner"] == "@acme/data-eng"
                && o["via"].as_str().unwrap().contains("CODEOWNERS")),
        "{owners:?}"
    );
    assert!(owners
        .iter()
        .any(|o| o["owner"] == ETL && o["origin"] == "observed"));
    if built().git {
        assert!(owners
            .iter()
            .any(|o| o["origin"] == "git" && o["owner"] == "Ana Writer"));
    }
    assert!(!unknown(&out).contains_key("declared owner"));
}

#[test]
fn owner_without_a_declaration_says_so() {
    let index = open();
    let asker = Asker::new(&index, "show", Some(now()));
    let out = shown(asker.owner("acme-analytics.sales.orders"), DEFAULT_BYTES);
    let gaps = unknown(&out);
    assert!(gaps.contains_key("declared owner") && gaps.contains_key("defining file"));
}

// ------------------------------------------------------------------------------- where_defined

#[test]
fn where_defined_tells_computed_from_passed_through() {
    let index = open();
    let asker = Asker::new(&index, "show", Some(now()));
    let out = shown(asker.where_defined("amount_eur", None, 0), DEFAULT_BYTES);
    assert_eq!(
        out["computed_in"],
        json!([{"table": "acme-core.sales.stg_orders", "path": "definitions/stg_orders.sqlx", "how": "computed",
                "from": ["acme-core.raw.orders_raw.amount"]}])
    );
    assert_eq!(
        out["declared_in"][0]["description"],
        "Order amount in euros"
    );
    let out = shown(asker.where_defined("customer_id", None, 0), DEFAULT_BYTES);
    let passed: BTreeSet<&str> = out["passed_through"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["table"].as_str().unwrap())
        .collect();
    for table in [
        "acme-core.sales.customer_totals",
        "acme-core.sales.report",
        "acme-core.sales.stg_orders",
    ] {
        assert!(passed.contains(table), "{passed:?}");
    }
    let out = shown(
        asker.where_defined("customer_totals.total", None, 0),
        DEFAULT_BYTES,
    );
    let tables: Vec<&str> = out["computed_in"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["table"].as_str().unwrap())
        .collect();
    assert_eq!(tables, ["acme-core.sales.customer_totals"]);
    let error = asker.where_defined("amount_euro", None, 0).unwrap_err();
    assert!(error.message.contains("no table in the index has a column"));
    assert_eq!(error.extra["candidates"][0], "amount_eur");
}

// ---------------------------------------------------------------------------------- references

#[test]
fn references_across_code_docs_and_workbooks_with_exact_spans() {
    let index = open();
    let asker = Asker::new(&index, "show", Some(now()));
    let out = shown(
        asker.references("customer_totals", None, true, true, 0),
        6000,
    );
    let kinds = &out["counts"]["by_kind"];
    assert_eq!(kinds["framework_ref"], 1, "{kinds}");
    assert_eq!(kinds["file_name"], 1);
    assert_eq!(kinds["markdown_heading"], 1);
    assert_eq!(kinds["qualified_name"], 2);
    let root = PathBuf::from(out["roots"]["1"].as_str().unwrap());
    for reference in out["references"].as_array().unwrap() {
        if reference["kind"] == "file_name" {
            assert_eq!(reference["path"], "definitions/customer_totals.sqlx");
            assert_eq!(reference["line"], 0);
            continue;
        }
        let text: Vec<char> = String::from_utf8(
            std::fs::read(root.join(reference["path"].as_str().unwrap())).unwrap(),
        )
        .unwrap()
        .chars()
        .collect();
        let offset = reference["offset"].as_u64().unwrap() as usize;
        let length = reference["length"].as_u64().unwrap() as usize;
        assert_eq!(
            text[offset..offset + length].iter().collect::<String>(),
            reference["text"].as_str().unwrap()
        );
        let table = reference["parts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p[0] == "table")
            .unwrap();
        let (s, e) = (
            table[1].as_u64().unwrap() as usize,
            table[2].as_u64().unwrap() as usize,
        );
        assert_eq!(
            text[s..e].iter().collect::<String>().to_lowercase(),
            "customer_totals"
        );
    }
    // the bare word in a sentence is not a reference
    assert!(!out["references"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["path"] == "docs/tables.md" && r["line"] == 7));
    let workbook = shown(
        asker.references("acme-analytics.sales.orders", None, true, false, 0),
        DEFAULT_BYTES,
    );
    assert_eq!(workbook["references"][0]["kind"], "workbook_relation");
}

#[test]
fn references_to_a_name_the_index_does_not_know_are_scanned_now() {
    let index = open();
    let asker = Asker::new(&index, "show", Some(now()));
    let out = shown(
        asker.references("legacy.customer_totals_old", None, true, false, 0),
        DEFAULT_BYTES,
    );
    assert!(out["answer"].as_str().unwrap().contains("scanned now"));
    assert_eq!(out["counts"]["references"], 0);
    let error = asker
        .references("sales.orders", None, true, false, 0)
        .unwrap_err(); // two workbook tables end with it
    assert!(error.message.contains("no single table matches"));
    assert_eq!(error.extra["candidates"].as_array().unwrap().len(), 2);
}

#[test]
fn a_file_that_is_not_an_index_is_never_written_to() {
    let dir = tempfile::tempdir().unwrap();
    let other = dir.path().join("app.db");
    std::fs::write(&other, b"SQLite format 3\0 something else").unwrap();
    let before = std::fs::read(&other).unwrap();
    let error = AssetIndex::open(&other, None).unwrap_err();
    assert!(error.0.contains("not an asset index"), "{}", error.0);
    assert_eq!(std::fs::read(&other).unwrap(), before);
    let json = dir.path().join("other.json");
    std::fs::write(&json, "{\"some\": \"config\"}").unwrap();
    assert!(AssetIndex::open(&json, None)
        .unwrap_err()
        .0
        .contains("not an asset index"));
}

#[test]
fn recorded_options_are_absolute_so_refresh_works_from_anywhere() {
    let dir = tempfile::tempdir().unwrap();
    let project = write_files(&dir.path().join("project"), &dataform());
    let wiki = write_files(
        &dir.path().join("wiki"),
        &[("page.md", "See acme-core.sales.customer_totals.")],
    );
    let mut index = AssetIndex::open(dir.path().join("i.json"), None).unwrap();
    I::ingest_dataform(
        &mut index,
        &project,
        None,
        false,
        std::slice::from_ref(&wiki),
    )
    .unwrap();
    I::rescan_references(&mut index).unwrap();
    let sources = index.sources();
    assert_eq!(sources.len(), 1);
    assert!(Path::new(&sources[0].location).is_absolute());
    assert!(sources[0].options["scan"]
        .as_array()
        .unwrap()
        .iter()
        .all(|p| Path::new(p.as_str().unwrap()).is_absolute()));
    let results = I::refresh(&mut index).unwrap();
    assert!(results.iter().all(|r| r["status"] == "read"), "{results:?}");
    let wiki_refs: Vec<&String> = index
        .data
        .refs
        .iter()
        .map(|r| &r.path)
        .filter(|p| p.ends_with("page.md"))
        .collect();
    assert!(!wiki_refs.is_empty() && wiki_refs[0].ends_with("wiki/page.md")); // a scan folder outside the project: its full path
}

// ---------------------------------------------------------------------- edges, refresh, idempotence

#[test]
fn edges_carry_origin_first_and_last_seen_and_confidence() {
    let index = open();
    let rows: Vec<_> = index
        .data
        .edges
        .values()
        .filter(|e| e.asset == "acme-core.sales.stg_orders")
        .collect();
    let origins: BTreeSet<(&str, &str, &str)> = rows
        .iter()
        .map(|r| {
            (
                r.relation.as_str(),
                r.actor_kind.as_str(),
                r.origin.as_str(),
            )
        })
        .collect();
    for wanted in [
        ("writes", "model", "declared"),
        ("writes", "principal", "observed"),
        ("reads", "model", "declared"),
        ("reads", "model", "parsed"),
    ] {
        assert!(origins.contains(&wanted), "{origins:?}");
    }
    let observed = rows
        .iter()
        .find(|r| r.origin == "observed" && r.relation == "writes")
        .unwrap();
    assert_eq!(observed.first_seen, "2026-11-17T06:00:00Z");
    assert_eq!(observed.last_seen, "2026-11-26T06:00:00Z");
    assert_eq!(observed.confidence, "high");
    assert_eq!(observed.count, 10);
    assert!(rows.iter().all(|r| !r.first_seen.is_empty()
        && !r.last_seen.is_empty()
        && ["high", "medium", "low"].contains(&r.confidence.as_str())));
}

#[test]
fn refresh_keeps_first_seen_and_jobs_are_not_counted_twice() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("again.json");
    std::fs::copy(&built().path, &path).unwrap();
    let mut index = AssetIndex::open(&path, None).unwrap();
    let firsts = |index: &AssetIndex| -> BTreeMap<(String, String, String), String> {
        index
            .data
            .edges
            .values()
            .filter(|e| e.origin != "observed")
            .map(|e| {
                (
                    (e.relation.clone(), e.actor.clone(), e.origin.clone()),
                    e.first_seen.clone(),
                )
            })
            .collect()
    };
    let before = firsts(&index);
    let jobs_before = index.data.jobs.len();
    let results = I::refresh(&mut index).unwrap();
    assert!(results.iter().all(|r| r["status"] == "read"), "{results:?}");
    assert_eq!(firsts(&index), before);
    assert_eq!(index.data.jobs.len(), jobs_before);
    let summary = &index
        .sources()
        .into_iter()
        .find(|s| s.kind == "job_history")
        .unwrap()
        .summary;
    assert_eq!(summary["already_indexed"], jobs_before);
    assert!(summary.get("jobs").is_none());
}

#[test]
fn the_index_file_is_deterministic_and_atomic() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("copy.json");
    std::fs::copy(&built().path, &path).unwrap();
    let index = AssetIndex::open(&path, None).unwrap();
    index.commit().unwrap();
    let first = std::fs::read(&path).unwrap();
    AssetIndex::open(&path, None).unwrap().commit().unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), first);
    let names: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["copy.json"]); // no temporary file left
    let read_only = AssetIndex::open_read_only(&path).unwrap();
    assert!(read_only.commit().is_err());
    assert!(
        AssetIndex::open_read_only(built().base.join("missing.json"))
            .unwrap_err()
            .0
            .contains("no asset index")
    );
}

#[test]
fn csv_exports_and_api_job_resources_are_read() {
    let dir = tempfile::tempdir().unwrap();
    let csv = dir.path().join("jobs.csv");
    let referenced =
        json!([{"project_id": "acme-core", "dataset_id": "sales", "table_id": "orders"}])
            .to_string()
            .replace('"', "\"\"");
    let destination =
        json!({"project_id": "acme-bi", "dataset_id": "_6f1c", "table_id": "anon123"})
            .to_string()
            .replace('"', "\"\"");
    std::fs::write(
        &csv,
        format!(
            "job_id,creation_time,project_id,user_email,statement_type,referenced_tables,destination_table,query\nj1,2026-11-20 10:00:00.123000 UTC,acme-bi,ana@acme.example,SELECT,\"{referenced}\",\"{destination}\",SELECT 1\n"
        ),
    )
    .unwrap();
    let resource = dir.path().join("jobs.json");
    std::fs::write(
        &resource,
        json!([{
            "jobReference": {"projectId": "acme-core", "jobId": "load_1"}, "user_email": ETL,
            "configuration": {"jobType": "LOAD", "load": {"destinationTable": {"projectId": "acme-core", "datasetId": "raw", "tableId": "events_20261120"}}},
            "statistics": {"creationTime": "1763632800000", "endTime": "1763632860000"},
        }])
        .to_string(),
    )
    .unwrap();
    let mut index = AssetIndex::open(dir.path().join("i.json"), None).unwrap();
    I::ingest_jobs(&mut index, Some(&csv), "", &[], &BTreeMap::new()).unwrap();
    I::ingest_jobs(&mut index, Some(&resource), "", &[], &BTreeMap::new()).unwrap();
    let asker = Asker::new(&index, "show", Some(now()));
    let out = shown(
        asker.readers("acme-core.sales.orders", Some("30d"), false, true, 0),
        DEFAULT_BYTES,
    );
    assert_eq!(
        out["readers"][0],
        json!({"principal": "ana@acme.example", "project": "acme-bi", "jobs": 1, "first": "2026-11-20T10:00:00Z",
               "last": "2026-11-20T10:00:00Z", "confidence": "high"})
    );
    let writes = index
        .data
        .job_refs
        .values()
        .filter(|r| r.role == "write")
        .count();
    assert_eq!(writes, 1); // the anonymous result table is no write
    let fresh = shown(
        asker.freshness("acme-core.raw.events_20261120"),
        DEFAULT_BYTES,
    ); // a daily shard answers for its folded table
    assert_eq!(fresh["table"], "acme-core.raw.events_*");
    assert_eq!(fresh["last_load"], "2025-11-20T10:01:00Z");
    assert_eq!(fresh["statements"], json!({"LOAD": 1}));
}

#[test]
fn a_source_that_is_gone_keeps_its_rows_and_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let project = write_files(&dir.path().join("gone"), &dataform());
    let mut index = AssetIndex::open(dir.path().join("i.json"), None).unwrap();
    I::ingest_dataform(&mut index, &project, None, false, &[]).unwrap();
    I::rescan_references(&mut index).unwrap();
    std::fs::remove_dir_all(&project).unwrap();
    let results = I::refresh(&mut index).unwrap();
    assert!(
        results[0]["status"].as_str().unwrap().starts_with("kept"),
        "{results:?}"
    );
    assert!(!index.data.edges.is_empty());
    assert!(index
        .gaps(&[])
        .iter()
        .any(|g| g.reason.contains("is gone") || g.reason.contains("was not found")));
}

// ----------------------------------------------------------------------- scheduled-job SQL, notebooks

#[test]
fn scheduled_job_sql_folder_with_a_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let folder = write_files(
        &dir.path().join("jobs"),
        &[
            ("nightly/refresh_dim.sql", "CREATE OR REPLACE TABLE `acme-core.marts.dim_customer` AS SELECT customer_id FROM sales.customer_totals;\n"),
            ("exports/weekly.sql", "SELECT customer_id, total FROM `acme-core.sales.customer_totals` WHERE total > 100\n"),
            ("broken.sql", "SELEC oops FROM\n"),
            ("jobs.yml", "jobs:\n  - file: exports/weekly.sql\n    destination: acme-core.exports.weekly_top\n    owner: crm-team\n    schedule: every monday 06:00\n  - file: missing.sql\n"),
        ],
    );
    let mut index = AssetIndex::open(dir.path().join("i.json"), None).unwrap();
    I::ingest_sql_jobs(&mut index, &folder, None, "acme-core", "", false, &[]).unwrap();
    let asker = Asker::new(&index, "show", Some(now()));
    let dim = shown(asker.writers("dim_customer", 0), DEFAULT_BYTES);
    let writer = &dim["code_writers"][0];
    assert_eq!(writer["actor"], "nightly/refresh_dim.sql");
    assert_eq!(writer["kind"], "job_file");
    assert_eq!(writer["project"], "acme-core");
    assert_eq!(writer["origin"], json!(["parsed"]));
    assert_eq!(writer["confidence"], "medium");
    assert!(writer["statement"].is_string());
    let weekly = shown(asker.writers("weekly_top", 0), DEFAULT_BYTES);
    assert_eq!(weekly["code_writers"][0]["origin"], json!(["declared"]));
    assert_eq!(weekly["code_writers"][0]["schedule"], "every monday 06:00");
    assert_eq!(
        shown(asker.owner("weekly_top"), DEFAULT_BYTES)["owners"][0]["owner"],
        "crm-team"
    );
    let readers = shown(
        asker.readers("acme-core.sales.customer_totals", None, false, true, 0),
        DEFAULT_BYTES,
    );
    let actors: BTreeSet<&str> = readers["code_readers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["actor"].as_str().unwrap())
        .collect();
    assert_eq!(
        actors,
        ["exports/weekly.sql", "nightly/refresh_dim.sql"]
            .into_iter()
            .collect()
    );
    let gaps: BTreeMap<(String, String), String> = index
        .gaps(&[])
        .into_iter()
        .map(|g| ((g.scope.clone(), g.what.clone()), g.reason.clone()))
        .collect();
    assert!(gaps[&("source".to_string(), "manifest".to_string())].contains("missing.sql"));
    assert!(
        gaps[&("file:broken.sql".to_string(), "destination".to_string())]
            .contains("writes no table")
    );
    assert!(
        gaps[&("file:broken.sql".to_string(), "statements".to_string())]
            .contains("could not be read")
    );
}

#[test]
fn notebooks_sql_cells_read_and_write_tables_and_their_text_is_searched() {
    let dir = tempfile::tempdir().unwrap();
    let notebook = json!({"nbformat": 4, "nbformat_minor": 5, "metadata": {}, "cells": [
        {"cell_type": "markdown", "metadata": {}, "source": "Margins from acme-core.sales.customer_totals"},
        {"cell_type": "code", "execution_count": 1, "metadata": {}, "outputs": [],
         "source": ["%%bigquery df --project acme-bi\n", "SELECT customer_id, total FROM `acme-core.sales.customer_totals`\n"]},
        {"cell_type": "code", "execution_count": 2, "metadata": {}, "outputs": [],
         "source": "%%bigquery\nCREATE OR REPLACE TABLE scratch.margins AS SELECT 1 AS x"},
        {"cell_type": "code", "execution_count": 3, "metadata": {}, "outputs": [], "source": "df.plot()"},
    ]});
    let books = dir.path().join("notebooks");
    std::fs::create_dir_all(&books).unwrap();
    std::fs::write(
        books.join("margins.ipynb"),
        serde_json::to_string_pretty(&notebook).unwrap(),
    )
    .unwrap();
    let mut index = AssetIndex::open(dir.path().join("i.json"), None).unwrap();
    let summary =
        I::ingest_notebooks(&mut index, std::slice::from_ref(&books), "acme-lab", "").unwrap();
    assert_eq!(summary["sql_cells"], 2);
    I::rescan_references(&mut index).unwrap();
    let asker = Asker::new(&index, "show", Some(now()));
    let readers = shown(
        asker.readers("acme-core.sales.customer_totals", None, false, true, 0),
        DEFAULT_BYTES,
    );
    let reader = &readers["code_readers"][0];
    assert_eq!(reader["actor"], "margins.ipynb#cell2");
    assert_eq!(reader["kind"], "notebook");
    assert_eq!(reader["project"], "acme-bi");
    let writers = shown(asker.writers("acme-lab.scratch.margins", 0), DEFAULT_BYTES);
    assert_eq!(writers["code_writers"][0]["actor"], "margins.ipynb#cell3");
    let refs = shown(
        asker.references("acme-core.sales.customer_totals", None, true, true, 0),
        4000,
    );
    assert_eq!(refs["counts"]["by_kind"]["qualified_name"], 2, "{refs}");
}

#[test]
fn a_call_runs_a_procedure_another_notebook_or_job_file_defines() {
    let dir = tempfile::tempdir().unwrap();
    let define = json!({"nbformat": 4, "nbformat_minor": 5, "metadata": {}, "cells": [
        {"cell_type": "code", "execution_count": 1, "metadata": {}, "outputs": [],
         "source": "%%bigquery\nCREATE OR REPLACE PROCEDURE ops.refresh_margins()\nBEGIN\n  CREATE OR REPLACE TABLE `acme-lab.scratch.margins` AS SELECT customer_id, total FROM `acme-core.sales.customer_totals`;\nEND"},
    ]});
    let run = json!({"nbformat": 4, "nbformat_minor": 5, "metadata": {}, "cells": [
        {"cell_type": "code", "execution_count": 1, "metadata": {}, "outputs": [],
         "source": "%%bigquery\nCALL ops.refresh_margins();"},
    ]});
    let books = dir.path().join("notebooks");
    std::fs::create_dir_all(&books).unwrap();
    std::fs::write(books.join("a_define.ipynb"), define.to_string()).unwrap();
    std::fs::write(books.join("b_run.ipynb"), run.to_string()).unwrap();
    let mut index = AssetIndex::open(dir.path().join("i.json"), None).unwrap();
    I::ingest_notebooks(&mut index, std::slice::from_ref(&books), "acme-lab", "").unwrap();
    let asker = Asker::new(&index, "show", Some(now()));
    let writers = shown(asker.writers("acme-lab.scratch.margins", 0), DEFAULT_BYTES);
    let actors: BTreeSet<&str> = writers["code_writers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["actor"].as_str().unwrap())
        .collect();
    assert!(actors.contains("b_run.ipynb#cell1"), "{writers}");
    assert!(!index
        .gaps(&[])
        .iter()
        .any(|g| g.scope == "file:b_run.ipynb"));

    let folder = write_files(
        &dir.path().join("jobs"),
        &[
            ("procs.sql", "CREATE OR REPLACE PROCEDURE ops.load_dim()\nBEGIN\n  INSERT INTO `acme-core.marts.dim_customer` (customer_id) SELECT customer_id FROM `acme-core.sales.customer_totals`;\nEND;\n"),
            ("nightly.sql", "CALL ops.load_dim();\n"),
        ],
    );
    let mut index = AssetIndex::open(dir.path().join("j.json"), None).unwrap();
    I::ingest_sql_jobs(&mut index, &folder, None, "acme-core", "", false, &[]).unwrap();
    let asker = Asker::new(&index, "show", Some(now()));
    let dim = shown(
        asker.writers("acme-core.marts.dim_customer", 0),
        DEFAULT_BYTES,
    );
    let actors: BTreeSet<&str> = dim["code_writers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["actor"].as_str().unwrap())
        .collect();
    assert!(actors.contains("nightly.sql"), "{dim}");
}

#[test]
fn codeowners_patterns_follow_last_match_wins() {
    let dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[(
            "CODEOWNERS",
            "* @all\n/definitions/ @eng\ndefinitions/marts/*.sqlx @marts\n**/legacy/ @legacy\n",
        )],
    );
    let (_, _, entries) = I::read_codeowners(dir.path()).unwrap();
    let owners = |path: &str| I::codeowners_match(&entries, path).unwrap().1;
    assert_eq!(owners("README.md"), ["@all"]);
    assert_eq!(owners("definitions/x.sqlx"), ["@eng"]);
    assert_eq!(owners("definitions/marts/y.sqlx"), ["@marts"]);
    assert_eq!(owners("definitions/marts/sub/y.sqlx"), ["@eng"]);
    assert_eq!(owners("a/legacy/b.sql"), ["@legacy"]);
}

#[test]
fn a_bounded_answer_pages_its_main_list() {
    let index = open();
    let asker = Asker::new(&index, "show", Some(now()));
    let answer = asker
        .readers("acme-core.sales.customer_totals", None, false, true, 0)
        .unwrap();
    let out = render(&answer, 1000);
    assert!(size(&out) <= 1000);
    assert!(
        out.get("more").is_some()
            || out.get("readers_shown").is_some()
            || size(&answer.full()) <= 1000
    );
    let second = render(
        &asker
            .readers("acme-core.sales.customer_totals", None, false, true, 1)
            .unwrap(),
        6000,
    );
    assert_eq!(
        second["readers_shown"]
            .as_str()
            .unwrap()
            .split(' ')
            .next()
            .unwrap()
            .split('-')
            .next()
            .unwrap(),
        "2"
    );
}

#[test]
fn readers_and_writers_under_hide_count_distinct_principals_per_project() {
    let dir = tempfile::tempdir().unwrap();
    let mut rows: Vec<Value> = (1..=5)
        .map(|i| {
            job(
                &format!("r{i}"),
                &format!("2026-11-2{i}T10:00:00Z"),
                "acme-bi",
                &format!("reader{i}@acme.example"),
                &["acme-core.sales.orders"],
                None,
                "SELECT",
                "",
            )
        })
        .collect();
    rows.extend((1..=5).map(|i| {
        job(
            &format!("w{i}"),
            &format!("2026-11-2{i}T11:00:00Z"),
            "acme-bi",
            &format!("writer{i}@acme.example"),
            &["acme-core.raw.orders_raw"],
            Some("acme-core.sales.orders"),
            "CREATE_TABLE_AS_SELECT",
            "",
        )
    }));
    let jobs_file = dir.path().join("jobs.jsonl");
    let text: Vec<String> = rows.iter().map(Value::to_string).collect();
    std::fs::write(&jobs_file, text.join("\n") + "\n").unwrap();
    let mut index = AssetIndex::open(dir.path().join("index.json"), None).unwrap();
    I::ingest_jobs(
        &mut index,
        Some(&jobs_file),
        "",
        &["acme-core".into(), "acme-bi".into()],
        &BTreeMap::new(),
    )
    .unwrap();
    let asker = Asker::new(&index, "hide", Some(now()));

    let readers = shown(
        asker.readers("acme-core.sales.orders", None, false, true, 0),
        DEFAULT_BYTES,
    );
    assert!(readers.get("readers").is_none());
    assert_eq!(readers["counts"]["observed_readers"], 5);
    assert_eq!(
        readers["by_project"],
        json!([{"project": "acme-bi", "readers": 5, "jobs": 5}])
    );
    assert!(!readers.to_string().contains('@'));

    let writers = shown(asker.writers("acme-core.sales.orders", 0), DEFAULT_BYTES);
    assert_eq!(writers["counts"]["observed_writers"], 5);
    let observed = writers["observed_writers"].as_array().unwrap();
    assert_eq!(observed.len(), 5);
    assert!(observed.iter().all(|w| w.get("principal").is_none()));
    assert!(!writers.to_string().contains('@'));
}
