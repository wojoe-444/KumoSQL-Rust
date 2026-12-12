//! The same synthetic documents, indexed from disk and from caller-owned buffers.

use std::collections::BTreeMap;
use std::io::{Cursor, Write};

use kumosql_assets::asset_index::{ingest, rename, CheckOptions, PlanOptions};
use kumosql_assets::{
    ingest_boundary_spec, ingest_job_records, ingest_notebooks_in_memory,
    ingest_workbooks_in_memory, AssetIndex,
};
use kumosql_pipeline::boundary::parse_boundary_in_memory;
use serde_json::json;

const NOTEBOOK: &str = r#"{"nbformat":4,"nbformat_minor":5,"metadata":{},"cells":[{"cell_type":"code","metadata":{},"outputs":[],"execution_count":null,"source":["%%bigquery\n","SELECT COUNT(*) FROM `demo.ds.events`"]}]}"#;
const WORKBOOK: &str = r#"<workbook><datasources>
    <datasource name="counts" caption="Event Counts">
        <connection class="bigquery">
            <relation name="Counts" type="text">SELECT COUNT(*) FROM `demo.ds.events`</relation>
        </connection>
    </datasource>
</datasources></workbook>"#;

// Only the source identity and observation times depend on where and when we read the batch.
fn assert_same_rows(disk: &AssetIndex, memory: &AssetIndex) {
    let rows = |index: &AssetIndex| {
        let mut edges = index.data.edges.values().cloned().collect::<Vec<_>>();
        for edge in &mut edges {
            edge.source.clear();
            edge.first_seen.clear();
            edge.last_seen.clear();
        }
        let mut refs = index.data.refs.clone();
        for row in &mut refs {
            row.source.clear();
        }
        let mut gaps = index.data.gaps.values().cloned().collect::<Vec<_>>();
        for gap in &mut gaps {
            gap.source.clear();
        }
        (edges, refs, gaps)
    };
    assert_eq!(rows(disk), rows(memory));
}

#[test]
fn notebook_cells_and_gaps_match_and_reingest_replaces_the_batch() {
    let dir = tempfile::tempdir().unwrap();
    let other = json!({"cells": [
        {"cell_type":"code","source":"print('ignore')"},
        {"cell_type":"code","source":"%%sql --project lab\nCREATE TABLE ds.t AS SELECT 1"},
        {"cell_type":"code","source":"%%bigquery\nCALL missing_procedure()"}
    ]})
    .to_string();
    let batch = [
        ("counts.ipynb", NOTEBOOK),
        ("other.ipynb", other.as_str()),
        ("invalid.ipynb", "{}"),
    ];
    for (name, text) in batch {
        std::fs::write(dir.path().join(name), text).unwrap();
    }
    let mut disk = AssetIndex::in_memory();
    let mut memory = AssetIndex::in_memory();
    let expected = ingest::ingest_notebooks(&mut disk, &[dir.path().into()], "demo", "ds").unwrap();
    let actual = ingest_notebooks_in_memory(&mut memory, batch, "demo", "ds", "analysis").unwrap();
    assert_eq!(actual, expected);
    assert_eq!(actual["sql_cells"], 3);
    assert_eq!(actual["gaps"], 2);
    assert_same_rows(&disk, &memory);
    assert!(memory
        .data
        .edges
        .values()
        .any(|e| e.asset == "demo.ds.events"
            && e.actor == "counts.ipynb#cell1"
            && e.relation == "reads"
            && e.detail["cell"] == 1));
    assert!(memory.data.edges.values().any(|e| e.asset == "lab.ds.t"
        && e.actor == "other.ipynb#cell2"
        && e.relation == "writes"));
    assert!(memory.gaps(&[]).iter().any(|g| g.what == "cell 3"));

    let updated = NOTEBOOK.replace("events", "visits");
    ingest_notebooks_in_memory(
        &mut memory,
        [("counts.ipynb", updated)],
        "demo",
        "ds",
        "memory:analysis",
    )
    .unwrap();
    assert_eq!(memory.sources().len(), 1);
    assert_eq!(memory.data.edges.len(), 1);
    assert_eq!(
        memory.data.edges.values().next().unwrap().asset,
        "demo.ds.visits"
    );
    assert!(memory.gaps(&[]).is_empty());
}

#[test]
fn tableau_custom_sql_archive_and_gaps_match_and_reingest_replaces_references() {
    let dir = tempfile::tempdir().unwrap();
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file("inside.twb", zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(WORKBOOK.as_bytes()).unwrap();
    let package = zip.finish().unwrap().into_inner();
    let broken_sql = WORKBOOK.replace("SELECT COUNT(*) FROM `demo.ds.events`", "SELECT (");
    let batch = [
        ("counts.twb", WORKBOOK.as_bytes()),
        ("packed.twbx", package.as_slice()),
        ("unknown.twb", broken_sql.as_bytes()),
        ("bad.twbx", b"not a zip".as_slice()),
    ];
    for (name, bytes) in batch {
        std::fs::write(dir.path().join(name), bytes).unwrap();
    }
    let mut disk = AssetIndex::in_memory();
    let mut memory = AssetIndex::in_memory();
    let expected = ingest::ingest_workbooks(&mut disk, &[dir.path().into()]).unwrap();
    let actual = ingest_workbooks_in_memory(&mut memory, batch, "reports").unwrap();
    assert_eq!(actual, expected);
    assert_eq!(actual["gaps"], 2);
    assert_same_rows(&disk, &memory);
    assert_eq!(memory.data.refs.len(), 2);
    assert!(memory
        .data
        .edges
        .values()
        .any(|e| e.asset == "demo.ds.events"
            && e.actor == "counts.twb!Event Counts"
            && e.detail["via"] == "custom_sql"
            && e.detail["relation"] == "Counts"
            && e.origin == "parsed"));
    assert!(memory
        .gaps(&[])
        .iter()
        .any(|g| g.what == "data source Event Counts"));

    ingest_workbooks_in_memory(
        &mut memory,
        [("counts.twb", WORKBOOK.replace("events", "visits"))],
        "reports",
    )
    .unwrap();
    assert_eq!(memory.data.edges.len(), 1);
    assert_eq!(memory.data.refs.len(), 1);
    assert_eq!(memory.data.refs[0].asset, "demo.ds.visits");
    assert!(memory.gaps(&[]).is_empty());
}

#[test]
fn absolute_labels_are_never_refresh_or_rename_targets() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("counts.twb");
    std::fs::write(&path, WORKBOOK).unwrap();
    let label = path.to_str().unwrap();
    let mut index = AssetIndex::in_memory();
    ingest_workbooks_in_memory(&mut index, [(label, WORKBOOK)], label).unwrap();
    ingest_notebooks_in_memory(&mut index, [("../counts.ipynb", NOTEBOOK)], "", "", label).unwrap();
    assert_eq!(index.sources().len(), 2);
    for source in index.sources() {
        assert_eq!(source.location, format!("memory:{label}"));
        assert!(ingest::source_roots(source).is_none());
    }
    let before = index.data.clone();
    assert!(ingest::refresh(&mut index).unwrap().is_empty());
    assert_eq!(index.data, before);
    let pairs = [("demo.ds.events".into(), "visits".into())];
    let plan = rename::make_plan(
        &index,
        &pairs,
        PlanOptions {
            edit_workbooks: true,
            ..Default::default()
        },
    )
    .unwrap();
    for field in ["roots", "files", "workbooks", "workbook_patches"] {
        assert_eq!(plan[field], json!([]), "{plan}");
    }
    let check = rename::index_check(&index, &pairs, &[], CheckOptions::default()).unwrap();
    assert_eq!(check["searched"]["workbooks"], 0, "{check}");

    // The caller can still explicitly ingest the real file with the same name.
    ingest::ingest_workbooks(&mut index, &[path]).unwrap();
    assert_eq!(index.sources().len(), 3);
    let plan = rename::make_plan(&index, &pairs, PlanOptions::default()).unwrap();
    assert_eq!(plan["workbooks"].as_array().unwrap().len(), 1);
}

#[test]
fn rejected_batches_leave_the_index_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("index.json");
    let mut index = AssetIndex::open(&path, None).unwrap();
    ingest_notebooks_in_memory(&mut index, [("counts.ipynb", NOTEBOOK)], "", "", "demo").unwrap();
    ingest_workbooks_in_memory(&mut index, [("counts.twb", WORKBOOK)], "demo").unwrap();
    let before = index.data.clone();
    let empty: [(&str, &str); 0] = [];
    assert!(ingest_notebooks_in_memory(&mut index, empty, "", "", "demo").is_err());
    assert!(ingest_workbooks_in_memory(&mut index, empty, "demo").is_err());
    assert_eq!(index.data, before);

    let mut reader = AssetIndex::open_read_only(path).unwrap();
    let spec = parse_boundary_in_memory(
        "consumers: [{name: demo, path: 'docs/*.md'}]",
        &BTreeMap::new(),
    )
    .unwrap();
    assert!(ingest_boundary_spec(&mut reader, &spec, "demo").is_err());
    assert!(ingest_job_records(&mut reader, &[], "", &[], &BTreeMap::new(), "demo").is_err());
    assert!(
        ingest_notebooks_in_memory(&mut reader, [("bad.ipynb", "{}")], "", "", "demo").is_err()
    );
    assert!(ingest_workbooks_in_memory(&mut reader, [("bad.twb", "")], "demo").is_err());
    assert_eq!(reader.data, before);
}

#[test]
fn parsed_boundary_uses_supplied_sql_and_replaces_edges_and_gaps() {
    let yaml = r#"
producers:
  - {table: demo.ds.orders, by: {kind: job, id: load}, sql: load.sql}
  - {table: demo.ds.other, by: {kind: job, id: opaque}, sql_unavailable: external}
consumers:
  - {name: weekly, kind: dashboard, sql: dashboard.sql}
  - {name: docs, path: 'docs/*.md'}
"#;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("boundary.yml");
    let files = BTreeMap::from([
        (
            "dashboard.sql".into(),
            "SELECT id FROM demo.ds.orders".into(),
        ),
        ("load.sql".into(), "SELECT id FROM demo.raw.incoming".into()),
    ]);
    let mut spec = parse_boundary_in_memory(yaml, &files).unwrap();
    std::fs::write(&path, yaml).unwrap();
    for (label, sql) in &files {
        std::fs::write(dir.path().join(label), sql).unwrap();
    }
    let mut disk = AssetIndex::in_memory();
    let mut memory = AssetIndex::in_memory();
    let expected = ingest::ingest_boundary(&mut disk, &path).unwrap();
    spec.base = dir.path().into();
    std::fs::write(dir.path().join("dashboard.sql"), "SELECT 1").unwrap();
    let actual = ingest_boundary_spec(&mut memory, &spec, "external").unwrap();
    assert_eq!(actual, expected);
    assert_eq!(actual["gaps"], 2);
    assert_same_rows(&disk, &memory);
    assert!(memory
        .data
        .edges
        .values()
        .any(|e| e.actor == "dashboard weekly"
            && e.asset == "demo.ds.orders"
            && e.path == "dashboard.sql"
            && e.relation == "reads"));
    assert!(memory
        .data
        .edges
        .values()
        .any(|e| e.actor == "job load" && e.asset == "demo.ds.orders" && e.relation == "writes"));
    let replacement = parse_boundary_in_memory(
        "consumers: [{name: updated, inline_sql: 'SELECT id FROM demo.ds.visits'}]",
        &BTreeMap::new(),
    )
    .unwrap();
    ingest_boundary_spec(&mut memory, &replacement, "external").unwrap();
    assert_eq!(memory.data.edges.len(), 1);
    assert_eq!(
        memory.data.edges.values().next().unwrap().asset,
        "demo.ds.visits"
    );
    assert!(memory.gaps(&[]).is_empty());
    assert!(memory.data.definitions.is_empty());
    assert!(ingest::refresh(&mut memory).unwrap().is_empty());
}

#[test]
fn supplied_jobs_match_exports_deduplicate_and_keep_query_text_out_of_storage() {
    let jobs = vec![
        json!({"jobReference":{"projectId":"demo-lab","jobId":"load_1"},"configuration":{"jobType":"LOAD","load":{"destinationTable":{"projectId":"demo-lab","datasetId":"raw","tableId":"events"}}},"statistics":{"creationTime":"1763632800000","endTime":"1763632860000"}}),
        json!({"job_id":"query_1","project_id":"demo-lab","parent_job_id":"script","user_email":"reader@example.test","query":"SELECT 'private-marker' FROM `demo-lab.raw.events`"}),
        json!({"job_id":"script","statement_type":"SCRIPT","query":"SELECT * FROM demo.ds.skipped"}),
        json!({"job_id":"dry","dry_run":true,"query":"SELECT * FROM demo.ds.skipped"}),
        json!(42),
    ];
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("jobs.json");
    std::fs::write(&path, serde_json::to_vec(&jobs).unwrap()).unwrap();
    let covers = ["demo-lab".to_string()];
    let missing = BTreeMap::from([("other".into(), "not exported".into())]);
    let mut disk = AssetIndex::in_memory();
    let mut memory = AssetIndex::in_memory();
    for round in 0..2 {
        let expected = ingest::ingest_jobs(&mut disk, Some(&path), "", &covers, &missing).unwrap();
        let actual =
            ingest_job_records(&mut memory, &jobs, "", &covers, &missing, "history").unwrap();
        assert_eq!(actual, expected);
        assert_same_rows(&disk, &memory);
        for key in ["dry_run", "script_parent", "invalid_record"] {
            assert_eq!(actual[key], 1);
        }
        assert_eq!(
            actual[if round == 0 {
                "jobs"
            } else {
                "already_indexed"
            }],
            2
        );
        assert_eq!(memory.data.jobs.len(), 2);
        assert_eq!(memory.gaps(&[])[0].scope, "project:other");
        for relation in ["reads", "writes"] {
            assert!(memory
                .data
                .edges
                .values()
                .any(|e| e.asset == "demo-lab.raw.events"
                    && e.relation == relation
                    && e.origin == "observed"
                    && e.count == 1));
        }
    }
    assert!(ingest::refresh(&mut memory).unwrap().is_empty());
    let dest = dir.path().join("hashed.json");
    let mut hashed = AssetIndex::open(&dest, Some(true)).unwrap();
    ingest_job_records(&mut hashed, &jobs, "", &covers, &missing, "history").unwrap();
    let saved = std::fs::read_to_string(&dest).unwrap();
    assert!(!saved.contains("private-marker"));
    assert!(!saved.contains("reader@example.test"));
    let reopened = AssetIndex::open_read_only(&dest).unwrap();
    assert_eq!(hashed.salt(), reopened.salt());
    assert_eq!(hashed.data.jobs, reopened.data.jobs);
}
