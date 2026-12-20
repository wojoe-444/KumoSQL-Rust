//! The analysis cache: a hit never changes a result, a change re-analyses only what it affects,
//! and an entry that cannot be trusted is a miss.

use std::collections::BTreeMap;
use std::path::Path;

use kumosql_pipeline::analysis_cache::{clear, AnalysisCache, AnalysisCacheStats, MARKER_FILE};
use kumosql_pipeline::loader::{load_from_files_with, LoadOptions};
use kumosql_pipeline::{Pipeline, ReportOptions};

const RAW: &str = "select 1 as order_id, 'north' as region, 10 as amount";
const STAGING: &str = "select order_id, region, amount from ${ref(\"raw_orders\")}";
const BY_REGION: &str =
    "select region, sum(amount) as total from ${ref(\"stg_orders\")} group by region";
const REPORT: &str = "select region, total from ${ref(\"orders_by_region\")} where total > 5";
const UNRELATED: &str = "select 1 as k, 2 as v";

fn project(models: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    files.insert(
        "workflow_settings.yaml".to_string(),
        "defaultProject: p\ndefaultDataset: d\n".to_string(),
    );
    for (name, body) in models {
        files.insert(
            format!("definitions/{name}.sqlx"),
            format!("config {{ type: \"table\" }}\n{body}"),
        );
    }
    files
}

fn standard() -> Vec<(&'static str, &'static str)> {
    vec![
        ("raw_orders", RAW),
        ("stg_orders", STAGING),
        ("orders_by_region", BY_REGION),
        ("region_report", REPORT),
        ("unrelated", UNRELATED),
    ]
}

fn load(models: &[(&str, &str)], cache: Option<&std::sync::Arc<AnalysisCache>>) -> Pipeline {
    let options = LoadOptions {
        cache: cache.cloned(),
        ..LoadOptions::default()
    };
    load_from_files_with(&project(models), &options).unwrap()
}

/// Everything a run reports, as text.
fn output(pipeline: &Pipeline) -> String {
    let report = pipeline.report(&ReportOptions::default());
    let lineage = format!("{:?}", pipeline.explain_lineage());
    format!("{report}\n{lineage}")
}

fn run(models: &[(&str, &str)], dir: &Path) -> (String, AnalysisCacheStats) {
    let cache = AnalysisCache::new(dir);
    let pipeline = load(models, Some(&cache));
    let text = output(&pipeline);
    (text, cache.stats())
}

fn entries(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&next) else {
            continue;
        };
        for entry in read.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "json")
                && path.file_name().is_some_and(|n| n != MARKER_FILE)
            {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

#[test]
fn a_cold_run_misses_and_a_warm_run_hits_with_identical_output() {
    let dir = tempfile::tempdir().unwrap();
    let plain = output(&load(&standard(), None));

    let (cold_text, cold) = run(&standard(), dir.path());
    assert_eq!(cold_text, plain, "the cold run differs from no cache");
    assert_eq!(cold.parse_hits, 0);
    assert!(cold.parse_misses >= 5, "{cold:?}");
    assert_eq!(cold.lineage_hits, 0);
    assert!(cold.lineage_misses >= 5, "{cold:?}");
    assert_eq!(cold.write_failures, 0);

    let (warm_text, warm) = run(&standard(), dir.path());
    assert_eq!(warm_text, plain, "the warm run differs from no cache");
    assert_eq!(warm.parse_misses, 0, "{warm:?}");
    assert_eq!(warm.lineage_misses, 0, "{warm:?}");
    assert_eq!(warm.parse_hits, cold.parse_misses);
    assert_eq!(warm.lineage_hits, cold.lineage_misses);
    assert_eq!(warm.lineage_invalidated, 0);
}

#[test]
fn a_changed_file_is_analysed_again_and_so_are_the_models_that_read_its_columns() {
    let dir = tempfile::tempdir().unwrap();
    let (_, cold) = run(&standard(), dir.path());

    // `raw_orders` gains a column: its own reading and trace change, and `stg_orders`, which
    // reads its columns, is traced again. Nothing further down is: `stg_orders` still has the
    // same columns, so what `orders_by_region` asks about it is answered the same.
    let changed = RAW.replace("10 as amount", "10 as amount, 'web' as channel");
    let mut models = standard();
    models[0] = ("raw_orders", &changed);
    let (text, stats) = run(&models, dir.path());
    assert_eq!(
        text,
        output(&load(&models, None)),
        "output with a warm cache"
    );

    assert_eq!(stats.parse_misses, 1, "{stats:?}");
    assert_eq!(stats.parse_hits, cold.parse_misses - 1, "{stats:?}");
    assert_eq!(stats.lineage_misses, 2, "{stats:?}");
    assert_eq!(stats.lineage_invalidated, 1, "{stats:?}");
    assert_eq!(stats.lineage_hits, cold.lineage_misses - 2, "{stats:?}");
}

#[test]
fn a_change_to_a_models_columns_reaches_the_models_that_read_them() {
    let dir = tempfile::tempdir().unwrap();
    run(&standard(), dir.path());

    // `stg_orders` stops selecting `amount`: `orders_by_region` reads it, so it is traced again,
    // and the result is what a run without a cache gives.
    let changed = "select order_id, region from ${ref(\"raw_orders\")}";
    let mut models = standard();
    models[1] = ("stg_orders", changed);
    let (text, stats) = run(&models, dir.path());
    assert_eq!(text, output(&load(&models, None)));
    assert_eq!(stats.parse_misses, 1, "{stats:?}");
    assert!(stats.lineage_invalidated >= 1, "{stats:?}");
    assert!(stats.lineage_misses >= 2, "{stats:?}");
    assert!(stats.lineage_hits >= 2, "{stats:?}");
}

#[test]
fn an_entry_that_cannot_be_trusted_is_a_miss() {
    let dir = tempfile::tempdir().unwrap();
    let plain = output(&load(&standard(), None));
    run(&standard(), dir.path());
    let files = entries(dir.path());
    assert!(files.len() >= 10, "{files:?}");

    // corrupt: some are not JSON at all, some are cut short
    for (index, file) in files.iter().enumerate() {
        if index % 2 == 0 {
            std::fs::write(file, b"not json").unwrap();
        } else {
            let text = std::fs::read(file).unwrap();
            std::fs::write(file, &text[..text.len() / 2]).unwrap();
        }
    }
    let (text, stats) = run(&standard(), dir.path());
    assert_eq!(text, plain);
    assert_eq!(stats.parse_hits + stats.lineage_hits, 0, "{stats:?}");

    // the entries were rewritten; now another version made them
    for file in entries(dir.path()) {
        let mut value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        value["kumosql_version"] = "0.0.1".into();
        std::fs::write(&file, serde_json::to_vec(&value).unwrap()).unwrap();
    }
    let (text, stats) = run(&standard(), dir.path());
    assert_eq!(text, plain);
    assert_eq!(stats.parse_hits + stats.lineage_hits, 0, "{stats:?}");

    // another format
    for file in entries(dir.path()) {
        let mut value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        value["format"] = 99.into();
        std::fs::write(&file, serde_json::to_vec(&value).unwrap()).unwrap();
    }
    let (text, stats) = run(&standard(), dir.path());
    assert_eq!(text, plain);
    assert_eq!(stats.parse_hits + stats.lineage_hits, 0, "{stats:?}");

    // and the run after that is warm again
    let (_, stats) = run(&standard(), dir.path());
    assert_eq!(stats.parse_misses + stats.lineage_misses, 0, "{stats:?}");
}

#[test]
fn a_cache_folder_that_cannot_be_written_never_changes_the_output() {
    let dir = tempfile::tempdir().unwrap();
    // a file where the folder should be
    let blocked = dir.path().join("blocked");
    std::fs::write(&blocked, b"a file").unwrap();
    let (text, stats) = run(&standard(), &blocked);
    assert_eq!(text, output(&load(&standard(), None)));
    assert!(stats.write_failures > 0, "{stats:?}");
}

#[test]
fn no_cache_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let before = entries(dir.path());
    let pipeline = load(&standard(), None);
    let _ = output(&pipeline);
    assert_eq!(entries(dir.path()), before);
    assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
}

#[test]
fn clear_removes_only_what_the_cache_wrote() {
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("cache");
    run(&standard(), &cache_dir);
    let written = entries(&cache_dir).len() as u64;
    assert!(written > 0);
    std::fs::write(cache_dir.join("notes.txt"), b"mine").unwrap();
    std::fs::write(dir.path().join("elsewhere.txt"), b"mine").unwrap();

    let cleared = clear(&cache_dir).unwrap();
    assert!(cleared.existed);
    assert_eq!(cleared.entries, written);
    assert!(entries(&cache_dir).is_empty());
    // the marker stays while something else is in the folder
    assert!(cache_dir.join(MARKER_FILE).exists());
    assert_eq!(std::fs::read(cache_dir.join("notes.txt")).unwrap(), b"mine");
    assert_eq!(
        std::fs::read(dir.path().join("elsewhere.txt")).unwrap(),
        b"mine"
    );

    // a second clear finds nothing, and a missing folder is not an error
    assert_eq!(clear(&cache_dir).unwrap().entries, 0);
    std::fs::remove_file(cache_dir.join("notes.txt")).unwrap();
    clear(&cache_dir).unwrap();
    assert!(!cache_dir.exists(), "an emptied cache folder is removed");
    assert!(!clear(&dir.path().join("none")).unwrap().existed);
}

#[test]
fn clear_refuses_a_folder_that_is_not_a_cache() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("report.json"), b"{}").unwrap();
    std::fs::create_dir_all(dir.path().join("parse/ab")).unwrap();
    std::fs::write(dir.path().join("parse/ab/x.json"), b"{}").unwrap();
    assert!(clear(dir.path()).is_err());
    assert!(dir.path().join("report.json").exists());
    assert!(dir.path().join("parse/ab/x.json").exists());
}

#[test]
fn an_emptied_cache_is_refilled_with_the_same_output() {
    let dir = tempfile::tempdir().unwrap();
    let (first, _) = run(&standard(), dir.path());
    clear(dir.path()).unwrap();
    let (second, stats) = run(&standard(), dir.path());
    assert_eq!(first, second);
    assert_eq!(stats.parse_hits + stats.lineage_hits, 0);
}

#[test]
fn a_project_with_literals_scripts_and_windows_reads_back_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let models: Vec<(&str, &str)> = vec![
        (
            "facts",
            "select 1.5e3 as f, 0.1 as g, 'x' as s, [1, 2, 3] as arr, struct(1 as a, 'b' as b) as st, date '2024-01-31' as d",
        ),
        (
            "flattened",
            "with t as (select f, g, arr from ${ref(\"facts\")}) select f + g as sum_fg, x from t, unnest(arr) as x",
        ),
        (
            "ranked",
            "select s, row_number() over (partition by s order by f desc) as rn, if(f > 1e10, null, f) as f2, st.a as a from ${ref(\"facts\")}",
        ),
        (
            "staged",
            "create temp table tmp as select s, f from ${ref(\"facts\")};\nselect s, sum(f) as total from tmp group by s",
        ),
        (
            "joined",
            "select r.s, f.sum_fg from ${ref(\"ranked\")} r left join ${ref(\"flattened\")} f on r.rn = 1 where r.f2 is not null",
        ),
    ];
    let plain = output(&load(&models, None));
    let (cold, _) = run(&models, dir.path());
    let (warm, stats) = run(&models, dir.path());
    assert_eq!(cold, plain);
    assert_eq!(warm, plain);
    assert_eq!(stats.parse_misses + stats.lineage_misses, 0, "{stats:?}");
    assert!(stats.parse_hits >= models.len() as u64, "{stats:?}");
}

#[test]
fn clear_removes_both_flat_and_legacy_sharded_entries() {
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("cache");
    run(&standard(), &cache_dir);
    let legacy = cache_dir.join("parse/ab");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join("legacy.json"), b"{}").unwrap();
    let before = entries(&cache_dir).len() as u64;
    assert!(before >= 11);

    let cleared = clear(&cache_dir).unwrap();
    assert_eq!(cleared.entries, before);
    assert!(!cache_dir.exists());
}
