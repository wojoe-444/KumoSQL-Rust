//! A job history with heavy repetition (every scheduled query run many times) is read as a stream
//! and folded as it arrives, so memory follows the distinct (destination, SQL) pairs and not the
//! number of jobs, and a small target set is traced without the rest of the warehouse.
//!
//! The 20,000-job case runs with the tests; `cargo test -p kumosql-pipeline --release --test
//! lineage_scale_memory -- --ignored --nocapture` runs 200,000 jobs (`KUMOSQL_SCALE_JOBS` and
//! `KUMOSQL_SCALE_DISTINCT` change the sizes) and prints the time and the peak heap use of each
//! step.

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use kumosql_pipeline::job_sql::read_job_history;
use kumosql_pipeline::lineage_table::{LineageTableInputs, LineageTableOptions};
use kumosql_pipeline::{RootSet, TableFilter};

/// The system allocator, counting the bytes in use and their peak.
struct Counting;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = System.alloc(layout);
        if !ptr.is_null() {
            let now = CURRENT.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
        CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let moved = System.realloc(ptr, layout, new_size);
        if !moved.is_null() {
            if new_size >= layout.size() {
                let now = CURRENT.fetch_add(new_size - layout.size(), Ordering::Relaxed)
                    + (new_size - layout.size());
                PEAK.fetch_max(now, Ordering::Relaxed);
            } else {
                CURRENT.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        moved
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Run `work` and return its result with the most bytes it held above what was held before.
fn peak_of<T>(work: impl FnOnce() -> T) -> (T, usize) {
    let before = CURRENT.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let out = work();
    (out, PEAK.load(Ordering::Relaxed).saturating_sub(before))
}

const MIB: usize = 1 << 20;

/// `jobs` rows over `distinct` scheduled queries, each query run `jobs / distinct` times with its
/// own job id, times and date literal. Every third table reads its predecessor, so the tables
/// form chains of up to three.
fn write_history(path: &std::path::Path, jobs: usize, distinct: usize) {
    let mut out = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    for n in 0..jobs {
        let table = n % distinct;
        let run = n / distinct;
        let day = 1 + run % 28;
        let source = if !table.is_multiple_of(3) {
            format!("p.mart.t{}", table - 1)
        } else {
            format!("p.raw.r{}", table % 50)
        };
        let query = format!(
            "CREATE OR REPLACE TABLE p.mart.t{table} AS SELECT id, v + {} AS v, '2026-11-{day:02}' AS d FROM {source} WHERE d <= '2026-11-{day:02}'",
            table % 7
        );
        writeln!(
            out,
            "{}",
            serde_json::json!({
                "job_id": format!("job_{table}_{run}"),
                "project_id": "p",
                "creation_time": format!("2026-11-{day:02}T06:00:00Z"),
                "start_time": format!("2026-11-{day:02}T06:00:00Z"),
                "end_time": format!("2026-11-{day:02}T06:{:02}:00Z", 1 + table % 50),
                "statement_type": "CREATE_TABLE_AS_SELECT",
                "destination_table": format!("p.mart.t{table}"),
                "query": query,
            })
        )
        .unwrap();
    }
    out.flush().unwrap();
}

fn size_from_env(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn scale(jobs: usize, distinct: usize, ingest_budget: usize) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("jobs.jsonl");
    write_history(&path, jobs, distinct);
    let file_bytes = std::fs::metadata(&path).unwrap().len() as usize;

    let started = Instant::now();
    let (set, ingest_peak) = peak_of(|| read_job_history(&path).unwrap());
    let ingest_time = started.elapsed();
    // memory follows the distinct writers, not the jobs
    assert_eq!(set.scripts.len(), distinct);
    assert_eq!(set.summary["rows"], jobs);
    assert_eq!(set.summary["runs_folded"], jobs - distinct);
    assert!(set.scripts.iter().all(|s| s.runs == jobs / distinct));
    // each writer keeps its latest run: by start time (the day), then end time, then job id
    let runs = jobs / distinct;
    for script in &set.scripts {
        let table: usize = script
            .destination
            .rsplit('t')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let latest = (0..runs)
            .max_by_key(|run| (1 + run % 28, format!("job_{table}_{run}")))
            .unwrap();
        assert_eq!(script.job_id, format!("job_{table}_{latest}"));
        let day = 1 + latest % 28;
        assert!(
            script.text.contains(&format!("'2026-11-{day:02}' AS d")),
            "{}",
            script.text
        );
    }

    let started = Instant::now();
    let ((table, cone), build_peak) = peak_of(|| {
        let table = LineageTableInputs::new()
            .with_job_history(set)
            .with_roots(RootSet::from_patterns(["p.raw.*"]))
            .with_options(
                LineageTableOptions::new()
                    .with_targets(TableFilter::matching(["p.mart.t5"]))
                    .with_compact(true),
            )
            .build();
        let mut records = Vec::new();
        table.write_records(&mut records, None).unwrap();
        (table, records.len())
    });
    let build_time = started.elapsed();
    eprintln!(
        "{jobs} jobs ({} MiB of JSON lines), {distinct} distinct writers:\n  \
         ingest {ingest_time:?}, peak heap {} MiB\n  \
         build for one target {build_time:?}, peak heap {} MiB, {} column rows, {} table rows, {cone} bytes of records",
        file_bytes / MIB,
        ingest_peak / MIB,
        build_peak / MIB,
        table.columns.len(),
        table.tables.len(),
    );
    // t5 reads t4 (which reads t3 (which reads r3)): three writers of the cone, three columns each
    assert_eq!(table.summary.column_rows, 3);
    assert!(table.tables.len() <= 8, "{}", table.tables.len());
    assert!(cone < 64 * 1024, "{cone} bytes of records for one target");
    assert!(
        ingest_peak < ingest_budget,
        "ingest held {} MiB (budget {} MiB) for {jobs} jobs",
        ingest_peak / MIB,
        ingest_budget / MIB
    );
}

#[test]
fn repeated_runs_fold_in_bounded_memory() {
    scale(20_000, 200, 8 * MIB);
}

#[test]
#[ignore = "200,000 jobs; run with --release --ignored --nocapture"]
fn two_hundred_thousand_jobs_fold_in_bounded_memory() {
    let jobs = size_from_env("KUMOSQL_SCALE_JOBS", 200_000);
    let distinct = size_from_env("KUMOSQL_SCALE_DISTINCT", 2_000);
    scale(jobs, distinct, 128 * MIB);
}
