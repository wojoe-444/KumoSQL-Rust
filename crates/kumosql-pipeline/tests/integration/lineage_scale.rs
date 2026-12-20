//! Warehouse lineage at scale: target cones, capped job ids, shared and compact output, and the
//! JSON-lines record stream (see `kumosql_pipeline::lineage_table`).

use std::collections::BTreeSet;

use kumosql_pipeline::job_sql::parse_job_history_str;
use kumosql_pipeline::lineage_table::{
    ChainOutput, ChainStep, SharedChainStep, DEFAULT_DETAIL_JOB_IDS,
};
use kumosql_pipeline::*;

use super::lineage_table::{history, inputs, job, synthetic_history};

/// The full table's rows for the cone of `targets`: the column rows of the targets, and the table
/// rows of the targets and every table their rows reach. A table that is not a target has no
/// column rows in a targeted table, so its counts are zero.
fn cone_of(
    full: &LineageTable,
    targets: &TableFilter,
) -> (Vec<LineageColumnRow>, Vec<LineageTableRow>) {
    let columns: Vec<LineageColumnRow> = full
        .columns
        .iter()
        .filter(|r| targets.matches(&r.table))
        .cloned()
        .collect();
    let mut wanted: BTreeSet<&str> = BTreeSet::new();
    for row in &columns {
        wanted.insert(&row.table);
        wanted.extend(row.sources.iter().map(|s| s.table.as_str()));
        wanted.extend(row.chain.iter().map(|s| s.table.as_str()));
        wanted.extend(row.ends.iter().map(|e| e.table.as_str()));
    }
    wanted.extend(
        full.tables
            .iter()
            .filter(|t| targets.matches(&t.table))
            .map(|t| t.table.as_str()),
    );
    let tables = full
        .tables
        .iter()
        .filter(|t| wanted.contains(t.table.as_str()))
        .cloned()
        .map(|mut t| {
            if !targets.matches(&t.table) {
                t.column_rows = 0;
                t.complete_rows = 0;
            }
            t
        })
        .collect();
    (columns, tables)
}

#[test]
fn a_target_table_equals_the_cone_of_the_full_table() {
    let full = inputs().build();
    let mut patterns: Vec<String> = full
        .tables
        .iter()
        .filter(|t| t.column_rows > 0)
        .map(|t| t.table.clone())
        .collect();
    patterns.extend(
        [
            "acme.mart.*",
            "acme.work.*",
            "acme.*.sales*",
            "acme.nothing.*",
        ]
        .map(String::from),
    );
    assert!(patterns.len() > 8, "{patterns:?}");
    for pattern in &patterns {
        let filter = TableFilter::matching([pattern]);
        let targeted = inputs().with_targets(filter.clone()).build();
        let (columns, tables) = cone_of(&full, &filter);
        assert_eq!(targeted.columns, columns, "{pattern}");
        assert_eq!(targeted.tables, tables, "{pattern}");
        assert_eq!(targeted.summary.column_rows, columns.len(), "{pattern}");
    }
    // and several patterns at once
    let several = TableFilter::matching(["acme.mart.sales", "acme.mart.orders_daily"]);
    let targeted = inputs().with_targets(several.clone()).build();
    let (columns, tables) = cone_of(&full, &several);
    assert_eq!((targeted.columns, targeted.tables), (columns, tables));
}

#[test]
fn a_target_column_traces_only_its_cone() {
    let unscoped = inputs().pipeline();
    let total = unscoped.traced_models().len();
    let mut scoped = inputs().pipeline();
    scoped.trace_upstream_of(|key| key == "acme.mart.sales_fx");
    let traced: BTreeSet<&String> = scoped.traced_models().iter().collect();
    assert!(scoped.is_trace_scoped());
    assert!(traced.len() < total, "{} of {total}", traced.len());
    // the target and what it reads, and not the tables built on other tables
    assert!(traced.iter().any(|k| *k == "acme.mart.sales_fx"));
    assert!(traced.iter().any(|k| *k == "acme.mart.sales"));
    assert!(!traced.iter().any(|k| *k == "acme.mart.orders_daily"));
    // every table is still in the graph, so a table's readers do not depend on the targets
    assert_eq!(scoped.table_reads(), unscoped.table_reads());
}

#[test]
fn a_list_of_job_ids_in_a_detail_is_capped() {
    let writers = 25;
    let history: String = (0..writers)
        .map(|i| {
            job(
                &format!("big_{i:02}"),
                "2026-11-10T06:10:00Z",
                "INSERT",
                "acme.mart.big",
                &format!("INSERT INTO acme.mart.big (id) SELECT id FROM acme.raw.src{i}"),
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let build = |options: LineageTableOptions| {
        LineageTableInputs::new()
            .with_job_history(parse_job_history_str(&history, "jobs.jsonl").unwrap())
            .with_roots(RootSet::from_patterns(["acme.raw.*"]))
            .with_options(options)
            .build()
    };
    let detail = |table: &LineageTable| table.table("acme.mart.big").unwrap().detail.clone();

    let default = detail(&build(LineageTableOptions::new()));
    assert_eq!(DEFAULT_DETAIL_JOB_IDS, 10);
    assert!(default.contains("big_00, big_01"), "{default}");
    assert!(default.contains("big_09 and 15 more)"), "{default}");
    assert!(!default.contains("big_10"), "{default}");

    let few = detail(&build(LineageTableOptions::new().with_detail_job_ids(3)));
    assert!(
        few.contains("(jobs big_00, big_01, big_02 and 22 more)"),
        "{few}"
    );

    let none = detail(&build(LineageTableOptions::new().with_detail_job_ids(0)));
    assert!(
        none.contains("(25 jobs)") && !none.contains("big_00"),
        "{none}"
    );

    let all = detail(&build(LineageTableOptions::new().with_detail_job_ids(25)));
    assert!(all.contains("big_24") && !all.contains("more"), "{all}");
}

fn same_step(inline: &ChainStep, shared: &SharedChainStep) -> bool {
    inline.table == shared.table
        && inline.column == shared.column
        && inline.field == shared.field
        && inline.job_id == shared.job_id
        && inline.step == shared.step
        && inline.statements == shared.statements
        && inline.lifecycle == shared.lifecycle
        && inline.status == shared.status
        && inline.transform == shared.transform
        && inline.expression == shared.expression
        && inline.reason == shared.reason
        && inline.sources == shared.sources
        && inline.filters_unknown == shared.filters_unknown
}

#[test]
fn shared_chains_hold_each_step_once_and_rebuild_the_inline_chains() {
    let inline = inputs().build();
    let shared = inputs()
        .with_options(
            LineageTableOptions::new()
                .with_roots(RootSet::from_patterns(["acme.raw.*"]))
                .with_window(HistoryWindow::new(
                    "2026-11-01T00:00:00Z",
                    "2026-12-01T00:00:00Z",
                ))
                .with_chains(ChainOutput::Shared),
        )
        .build();
    assert!(inline.chain_steps.is_empty());
    assert!(!shared.chain_steps.is_empty());
    assert!(shared
        .chain_steps
        .iter()
        .enumerate()
        .all(|(i, s)| s.id == i));
    // each distinct step is written once
    let keys: BTreeSet<_> = shared
        .chain_steps
        .iter()
        .map(|s| (&s.table, &s.column, &s.field, &s.job_id, s.step))
        .collect();
    assert_eq!(keys.len(), shared.chain_steps.len());
    assert_eq!(shared.columns.len(), inline.columns.len());
    for (flat, row) in inline.columns.iter().zip(&shared.columns) {
        assert!(row.chain.is_empty());
        assert_eq!(row.chain_refs.len(), flat.chain.len());
        for (step, reference) in flat.chain.iter().zip(&row.chain_refs) {
            assert_eq!(step.depth, reference.depth);
            assert!(same_step(step, &shared.chain_steps[reference.step]));
        }
        // nothing else about the row changes
        let mut stripped = row.clone();
        stripped.chain_refs.clear();
        let mut original = flat.clone();
        original.chain.clear();
        assert_eq!(stripped, original);
    }
    let size = |t: &LineageTable| serde_json::to_string(t).unwrap().len();
    assert!(
        size(&shared) < size(&inline),
        "{} {}",
        size(&shared),
        size(&inline)
    );
}

/// A hub table read by many jobs, and the table one of them builds.
fn hub_history(readers: usize) -> String {
    (0..readers)
        .map(|i| {
            job(
                &format!("read_{i:02}"),
                "2026-11-10T06:10:00Z",
                "CREATE_TABLE_AS_SELECT",
                &format!("acme.mart.r{i}"),
                &format!(
                    "CREATE OR REPLACE TABLE acme.mart.r{i} AS SELECT id, v + {i} AS v FROM acme.raw.hub"
                ),
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn compact_output_leaves_out_chains_and_cuts_the_readers_of_a_hub() {
    let build = |options: LineageTableOptions| {
        LineageTableInputs::new()
            .with_job_history(parse_job_history_str(&hub_history(15), "jobs.jsonl").unwrap())
            .with_roots(RootSet::from_patterns(["acme.raw.*"]))
            .with_options(options.with_targets(TableFilter::matching(["acme.mart.r1"])))
            .build()
    };
    let full = build(LineageTableOptions::new());
    let hub = full.table("acme.raw.hub").unwrap();
    assert_eq!((hub.readers.len(), hub.readers_total), (15, None));
    assert!(full.columns.iter().all(|r| r.table == "acme.mart.r1"));

    let compact = build(LineageTableOptions::new().with_compact(true));
    let hub = compact.table("acme.raw.hub").unwrap();
    assert_eq!(hub.readers.len(), 10);
    assert_eq!(hub.readers_total, Some(15));
    assert!(compact
        .columns
        .iter()
        .all(|r| r.chain.is_empty() && r.chain_refs.is_empty()));
    // the lineage itself is the same
    for (a, b) in full.columns.iter().zip(&compact.columns) {
        assert_eq!(
            (&a.sources, &a.ends, a.complete),
            (&b.sources, &b.ends, b.complete)
        );
    }
    // compact with shared chains keeps the chain
    let shared = build(
        LineageTableOptions::new()
            .with_compact(true)
            .with_chains(ChainOutput::Shared),
    );
    assert!(shared
        .columns
        .iter()
        .all(|r| !r.chain_refs.is_empty() || full.columns.iter().all(|f| f.chain.is_empty())));
    // omitting chains alone leaves the rest
    let omitted = build(LineageTableOptions::new().with_chains(ChainOutput::Omit));
    assert!(omitted.columns.iter().all(|r| r.chain.is_empty()));
    assert_eq!(omitted.table("acme.raw.hub").unwrap().readers.len(), 15);
}

#[test]
fn compact_json_lines_for_a_few_targets_stay_small() {
    let chains = 120;
    let build = |options: LineageTableOptions| {
        LineageTableInputs::new()
            .with_job_history(
                parse_job_history_str(&synthetic_history(chains), "jobs.jsonl").unwrap(),
            )
            .with_roots(RootSet::from_patterns(["p.raw.*"]))
            .with_options(options)
            .build()
    };
    let bytes = |table: &LineageTable| {
        let mut out = Vec::new();
        table.write_records(&mut out, None).unwrap();
        out.len()
    };
    let everything = build(LineageTableOptions::new());
    let few = build(
        LineageTableOptions::new()
            .with_targets(TableFilter::matching(["p.mart.m7"]))
            .with_compact(true),
    );
    assert!(
        bytes(&few) * 20 < bytes(&everything),
        "{} vs {}",
        bytes(&few),
        bytes(&everything)
    );
}

#[test]
fn json_lines_records_are_ordered_typed_and_deterministic() {
    let build = || {
        inputs()
            .with_options(
                LineageTableOptions::new()
                    .with_roots(RootSet::from_patterns(["acme.raw.*"]))
                    .with_chains(ChainOutput::Shared),
            )
            .build()
    };
    let table = build();
    let write = |table: &LineageTable| {
        let mut out = Vec::new();
        table
            .write_records(&mut out, Some(("test/v1", "0.0.0")))
            .unwrap();
        String::from_utf8(out).unwrap()
    };
    let text = write(&table);
    assert_eq!(text, write(&build()), "the same inputs give the same bytes");
    assert!(text.ends_with('\n'));

    assert!(text.starts_with(
        "{\"record\":\"header\",\"schema\":\"test/v1\",\"kumosql_version\":\"0.0.0\"}\n"
    ));
    let records: Vec<serde_json::Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let kinds: Vec<&str> = records
        .iter()
        .map(|r| r["record"].as_str().unwrap())
        .collect();
    assert_eq!(&kinds[..3], ["header", "inputs", "summary"]);
    let expected = 3 + table.tables.len() + table.columns.len() + table.chain_steps.len();
    assert_eq!(records.len(), expected);
    // tables, then columns, then chain steps
    let first = |kind: &str| kinds.iter().position(|k| *k == kind).unwrap();
    assert!(first("table") < first("column") && first("column") < first("chain_step"));
    // every record reads back as the row it was written from
    let columns: Vec<LineageColumnRow> = records
        .iter()
        .filter(|r| r["record"] == "column")
        .map(|r| serde_json::from_value(r.clone()).unwrap())
        .collect();
    assert_eq!(columns, table.columns);
    let tables: Vec<LineageTableRow> = records
        .iter()
        .filter(|r| r["record"] == "table")
        .map(|r| serde_json::from_value(r.clone()).unwrap())
        .collect();
    assert_eq!(tables, table.tables);
    let steps: Vec<SharedChainStep> = records
        .iter()
        .filter(|r| r["record"] == "chain_step")
        .map(|r| serde_json::from_value(r.clone()).unwrap())
        .collect();
    assert_eq!(steps, table.chain_steps);
    // a table with no shared chains has no chain_step records
    let flat = inputs().build();
    let mut out = Vec::new();
    flat.write_records(&mut out, None).unwrap();
    assert!(!String::from_utf8(out)
        .unwrap()
        .contains("\"record\":\"chain_step\""));
}

#[test]
fn the_same_export_in_three_forms_builds_the_same_table() {
    let lines = history();
    let rows: Vec<serde_json::Value> = lines
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let array = serde_json::Value::Array(rows.clone()).to_string();
    let columns = [
        "job_id",
        "creation_time",
        "start_time",
        "end_time",
        "project_id",
        "statement_type",
        "destination_table",
        "parent_job_id",
        "state",
        "error_result",
        "query",
    ];
    let mut writer = csv::Writer::from_writer(Vec::new());
    writer.write_record(columns).unwrap();
    for row in &rows {
        let cells: Vec<String> = columns
            .iter()
            .map(|c| match row.get(*c) {
                Some(serde_json::Value::String(s)) => s.clone(),
                Some(serde_json::Value::Null) | None => String::new(),
                Some(other) => other.to_string(),
            })
            .collect();
        writer.write_record(&cells).unwrap();
    }
    let csv_text = String::from_utf8(writer.into_inner().unwrap()).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let mut built = Vec::new();
    for (name, text) in [
        ("jobs.jsonl", lines),
        ("jobs.json", array),
        ("jobs.csv", csv_text),
    ] {
        let path = dir.path().join(name);
        std::fs::write(&path, text).unwrap();
        let table = LineageTableInputs::new()
            .read_job_history(&path)
            .unwrap()
            .with_roots(RootSet::from_patterns(["acme.raw.*"]))
            .build();
        built.push(table);
    }
    for other in &built[1..] {
        assert_eq!(other.columns, built[0].columns);
        assert_eq!(other.tables, built[0].tables);
        assert_eq!(other.summary, built[0].summary);
    }
    assert!(!built[0].columns.is_empty());
}
