//! Readers outside the project through the API: `usage`, `change-report --usage`,
//! `impact --usage` and a consumer export given to `untangle --usage`.
//!
//! Projects and exports are invented and written to throwaway folders.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::{run, ImpactKind, ParityCoreRequest, Request};
use serde_json::{json, Value};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "kumosql-consumers-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.0.join(rel);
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

fn project(scratch: &Scratch, name: &str, sales: &str, with_region: bool) -> PathBuf {
    scratch.write(
        &format!("{name}/workflow_settings.yaml"),
        "defaultDataset: shop\n",
    );
    scratch.write(
        &format!("{name}/definitions/fct_sales.sqlx"),
        &format!("config {{ type: \"table\" }}\n{sales}\n"),
    );
    scratch.write(
        &format!("{name}/definitions/rpt_daily.sqlx"),
        "config { type: \"table\" }\nselect id, amount from ${ref(\"fct_sales\")}\n",
    );
    if with_region {
        scratch.write(
            &format!("{name}/definitions/dim_region.sqlx"),
            "config { type: \"table\" }\nselect 1 as region_id, 'north' as region\n",
        );
    }
    scratch.0.join(name)
}

fn document(request: &Request) -> (i32, Value) {
    let output = run(request, false);
    (
        output.exit_code,
        serde_json::from_str(&output.stdout).unwrap_or_else(|_| panic!("{}", output.stdout)),
    )
}

const ROWS: &str = "consumer,consumer_type,table,columns,last_seen,frequency\n\
Weekly sales board,bi_workbook,shop.fct_sales,\"amount;region\",2026-11-12,42\n\
Region board,dashboard,shop.dim_region,region,2026-11-11,7\n\
nightly_export,scheduled_job,shop.rpt_daily,,2026-11-12,30\n\
Legacy board,bi_workbook,archive.old_sales,amount,2026-09-01,2\n";

fn change_report(base: &Path, head: &Path, usage: Vec<PathBuf>) -> (i32, Value) {
    document(&Request::ChangeReport {
        costs: None,
        base: base.to_path_buf(),
        head: head.to_path_buf(),
        repo: None,
        base_compiled: None,
        head_compiled: None,
        schema: None,
        usage,
        cost: Default::default(),
        gates: Default::default(),
        overlaps: false,
    })
}

#[test]
fn change_report_lists_consumers_by_type_with_their_columns() {
    let s = Scratch::new();
    let base = project(
        &s,
        "base",
        "select 1 as id, 10 as amount, 'n' as region",
        true,
    );
    let head = project(
        &s,
        "head",
        "select 1 as id, 20 as amount, 'n' as region",
        false,
    );
    let usage = s.write("usage.csv", ROWS);
    let (code, doc) = change_report(&base, &head, vec![usage]);
    assert_eq!(code, 0, "{doc}");
    let changes = doc["changes"].as_array().unwrap();
    let find = |model: &str| changes.iter().find(|c| c["model"] == model).unwrap();

    let sales = find("shop.fct_sales");
    let listed: Vec<(&str, &str, &str)> = sales["external_consumers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["type"].as_str().unwrap(),
                e["consumer"].as_str().unwrap(),
                e["reason"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        listed,
        [
            ("bi_workbook", "Weekly sales board", "query_changed"),
            ("scheduled_job", "nightly_export", "downstream_of_change"),
        ]
    );
    assert_eq!(
        sales["external_consumers"][0]["columns"],
        json!(["amount", "region"])
    );
    assert_eq!(sales["external_consumers"][0]["frequency"], json!(42));
    assert_eq!(
        sales["external_consumers"][0]["last_seen"],
        json!("2026-11-12T00:00:00.000000Z")
    );

    let region = find("shop.dim_region");
    assert_eq!(region["kind"], "removed");
    assert_eq!(region["external_consumers"][0]["consumer"], "Region board");
    assert_eq!(region["external_consumers"][0]["reason"], "table_removed");

    // a consumer of a table neither project defines is reported, not dropped
    let unmatched = doc["unmatched_external_consumers"].as_array().unwrap();
    assert_eq!(unmatched.len(), 1, "{doc}");
    assert_eq!(unmatched[0]["consumer"], "Legacy board");
    assert_eq!(unmatched[0]["table"], "archive.old_sales");
}

#[test]
fn without_usage_the_report_has_no_consumer_fields() {
    let s = Scratch::new();
    let base = project(&s, "base", "select 1 as id, 10 as amount", false);
    let head = project(&s, "head", "select 1 as id, 20 as amount", false);
    let (_, doc) = change_report(&base, &head, Vec::new());
    assert!(doc.get("unmatched_external_consumers").is_none());
    assert!(doc["changes"]
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c.get("external_consumers").is_none()));
}

#[test]
fn a_job_history_export_is_read_directly() {
    let s = Scratch::new();
    let base = project(&s, "base", "select 1 as id, 10 as amount", false);
    let head = project(&s, "head", "select 1 as id, 20 as amount", false);
    let jobs = s.write(
        "jobs.json",
        &json!([
            {"job_id": "j1", "user_email": "ana@example.com",
             "creation_time": "2026-11-01 06:00:00 UTC",
             "referenced_tables": [{"project_id": "p", "dataset_id": "shop", "table_id": "fct_sales"}],
             "query": "SELECT id, SUM(amount) FROM shop.fct_sales GROUP BY id"},
            {"job_id": "j2", "user_email": "ana@example.com", "creation_time": "2026-11-03T00:00:00Z",
             "referenced_tables": ["p.shop.fct_sales"], "query": "SELECT id FROM shop.fct_sales"}
        ])
        .to_string(),
    );
    let (code, doc) = change_report(&base, &head, vec![jobs]);
    assert_eq!(code, 0, "{doc}");
    let sales = doc["changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["model"] == "shop.fct_sales")
        .unwrap();
    let ana = &sales["external_consumers"][0];
    assert_eq!(ana["consumer"], "ana@example.com");
    assert_eq!(ana["type"], "warehouse_reader");
    assert_eq!(ana["columns"], json!(["amount", "id"]));
    assert_eq!(ana["frequency"], json!(2));
    assert_eq!(ana["last_seen"], json!("2026-11-03T00:00:00.000000Z"));
}

#[test]
fn impact_lists_readers_of_the_column_and_of_what_depends_on_it() {
    let s = Scratch::new();
    let dir = project(
        &s,
        "p",
        "select 1 as id, 10 as amount, 'n' as region",
        false,
    );
    let usage = s.write(
        "usage.csv",
        "consumer,consumer_type,table,columns\n\
         Amount board,dashboard,shop.fct_sales,amount\n\
         Region board,dashboard,shop.fct_sales,region\n\
         Blind job,scheduled_job,shop.fct_sales,\n\
         Daily export,scheduled_job,shop.rpt_daily,\n",
    );
    let (code, doc) = document(&Request::ParityCore(ParityCoreRequest::Impact {
        compiled: None,
        project_dir: dir,
        table: "shop.fct_sales".into(),
        column: Some("amount".into()),
        kind: Some(ImpactKind::DropColumn),
        schema: None,
        usage: vec![usage],
        view: Default::default(),
    }));
    assert_eq!(code, 0, "{doc}");
    let who: Vec<String> = doc["external_consumers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            format!(
                "{}:{}",
                e["consumer"].as_str().unwrap(),
                e["reason"].as_str().unwrap()
            )
        })
        .collect();
    // the reader of `region` only is not reached; the one that does not say is
    assert_eq!(
        who,
        [
            "Amount board:drop_column",
            "Blind job:drop_column",
            "Daily export:downstream_of_target",
        ],
        "{doc}"
    );
    assert_eq!(doc["safe_to_delete"], "unknown");
}

#[test]
fn the_usage_command_prints_one_document() {
    let s = Scratch::new();
    let rows = s.write("rows.csv", ROWS);
    let table = s.write("table.csv", "table_name,query_count\nshop.fct_sales,4\n");
    let (code, doc) = document(&Request::Usage {
        files: vec![rows, table],
    });
    assert_eq!(code, 0, "{doc}");
    assert_eq!(doc["schema"], "kumosql/usage/v1");
    assert_eq!(doc["sources"], json!(["rows.csv", "table.csv"]));
    let consumers = doc["consumers"].as_array().unwrap();
    let names: Vec<&str> = consumers
        .iter()
        .map(|c| c["consumer"].as_str().unwrap())
        .collect();
    // sorted by type, then name; a flat table usage file becomes unattributed readers
    assert_eq!(
        names,
        [
            "Legacy board",
            "Weekly sales board",
            "Region board",
            "(unattributed)",
            "nightly_export"
        ]
    );
    assert_eq!(doc["rows"]["read"], json!(5));
    // the output is itself a usage export
    let again = s.write("again.json", &serde_json::to_string(&doc).unwrap());
    let (code, second) = document(&Request::Usage { files: vec![again] });
    assert_eq!(code, 0);
    assert_eq!(second["consumers"], doc["consumers"]);
}

#[test]
fn bad_usage_files_name_the_file_and_never_quote_it() {
    let s = Scratch::new();
    let missing = s.0.join("nowhere.csv");
    let (code, doc) = document(&Request::Usage {
        files: vec![missing],
    });
    assert_ne!(code, 0);
    assert_eq!(doc["error"]["kind"], json!("not_found"), "{doc}");
    let secret = s.write("broken.json", "{\"consumers\": [ synthetic_private_marker");
    let (code, doc) = document(&Request::Usage {
        files: vec![secret],
    });
    assert_ne!(code, 0);
    let text = doc.to_string();
    assert!(text.contains("broken.json"), "{text}");
    assert!(!text.contains("synthetic_private_marker"), "{text}");
}

#[test]
fn untangle_reads_a_consumer_export() {
    let s = Scratch::new();
    let dir = project(&s, "p", "select 1 as id, 10 as amount", false);
    let usage = s.write("usage.csv", ROWS);
    let (code, doc) = document(&Request::Untangle {
        project_dir: dir,
        compiled: None,
        compare_dir: None,
        compare_compiled: None,
        repo: None,
        usage: vec![usage],
        generated_tags: Vec::new(),
        generated_paths: Vec::new(),
        options: Default::default(),
        schema: None,
    });
    assert_eq!(code, 0, "{doc}");
    assert!(doc["usage_rollup"].is_object(), "{doc}");
}
