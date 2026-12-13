//! Opt-in timing at 10^3 to 10^6 generated rows (`--ignored`; run with `--release`, see the
//! README). The same two queries run on `kumosql-eval` and on each pinned DuckDB CLI through the
//! contained backend; their answers must match the checksums `datafusion/run.py --scale`
//! recorded. The table is `k = i mod 1000`, `v = (i * 7919) mod 10007 - 5003` for i in [0, n),
//! joined with `dim(k, w = k mod 7)` of 1000 rows.

use std::time::Instant;

use engine_trial::{
    duckdb_build, duckdb_clis, duckdb_version, median, record, root, timed, Cell, DuckEngine,
    Outcome,
};
use kumosql_eval::{evaluate, Database, EvalOptions, Table, Value};
use serde_json::{json, Value as Json};

const QUERIES: [(&str, &str); 2] = [
    (
        "aggregate",
        "SELECT k, COUNT(*) AS n, SUM(v) AS s FROM big GROUP BY k",
    ),
    (
        "join",
        "SELECT d.w, COUNT(*) AS n, SUM(b.v) AS s FROM big AS b JOIN dim AS d ON b.k = d.k GROUP BY d.w",
    ),
];
const SIZES: [i64; 4] = [1_000, 10_000, 100_000, 1_000_000];
/// The native evaluator stops here: beyond it a run takes longer than the bound we allow.
const NATIVE_MAX: i64 = 1_000_000;

fn checksum(rows: &[Vec<Cell>]) -> Json {
    let int = |c: &Cell| match c {
        Cell::Int(i) => *i as i128,
        Cell::Other(s) => s.parse().expect("an integer"),
        other => panic!("not an integer: {other:?}"),
    };
    let n: i128 = rows.iter().map(|r| int(&r[1])).sum();
    let s: i128 = rows.iter().map(|r| int(&r[2])).sum();
    json!({"rows": rows.len(), "n": n as i64, "s": s as i64})
}

fn recorded_checksum(n: i64, query: &str) -> Json {
    let path = root().join("results/scale-datafusion.json");
    let text = std::fs::read_to_string(path).expect("datafusion/run.py --scale");
    let v: Json = serde_json::from_str(&text).expect("JSON");
    v["runs"]
        .as_array()
        .expect("runs")
        .iter()
        .find(|r| r["rows"] == json!(n) && r["query"] == json!(query))
        .map(|r| r["checksum"].clone())
        .expect("a recorded run")
}

fn native_db(n: i64) -> Database {
    let big = (0..n)
        .map(|i| {
            vec![
                Value::Int64(i % 1000),
                Value::Int64((i * 7919) % 10007 - 5003),
            ]
        })
        .collect();
    let dim = (0..1000)
        .map(|k| vec![Value::Int64(k), Value::Int64(k % 7)])
        .collect();
    Database::with_tables([
        (
            "big",
            Table::with_types(&[("k", "INT64"), ("v", "INT64")], big).expect("big"),
        ),
        (
            "dim",
            Table::with_types(&[("k", "INT64"), ("w", "INT64")], dim).expect("dim"),
        ),
    ])
}

fn repeats(n: i64) -> usize {
    if n >= 100_000 {
        1
    } else {
        3
    }
}

#[test]
#[ignore = "timing; run with --release --ignored"]
fn scale() {
    let mut runs = Vec::new();
    let mut failures = Vec::new();
    for n in SIZES.into_iter().filter(|n| *n <= NATIVE_MAX) {
        let (db, load_ms) = timed(|| native_db(n));
        for (name, sql) in QUERIES {
            let mut times = Vec::new();
            let mut rows = Vec::new();
            for _ in 0..repeats(n) {
                let start = Instant::now();
                let r = evaluate(sql, &db, &EvalOptions::default()).expect("native run");
                times.push(start.elapsed().as_secs_f64() * 1000.0);
                rows = r
                    .rows
                    .iter()
                    .map(|r| r.iter().map(engine_trial::native_cell).collect())
                    .collect();
            }
            let sum = checksum(&rows);
            if sum != recorded_checksum(n, name) {
                failures.push(format!("native {n} {name}: {sum}"));
            }
            let ms = median(times);
            println!("native       {n:>9} {name:<9} {ms:>10.1} ms");
            runs.push(json!({"engine": "kumosql-eval", "rows": n, "query": name,
                "load_ms": (load_ms * 10.0).round() / 10.0, "median_ms": (ms * 100.0).round() / 100.0, "checksum": sum}));
        }
    }
    for cli in duckdb_clis() {
        let version = duckdb_version(&cli);
        // the contained backend has no session setting for threads; DuckDB uses its default
        for n in SIZES {
            let folder = tempfile::tempdir().expect("a scratch folder");
            let script = format!(
                "CREATE TABLE big AS SELECT i % 1000 AS k, (i * 7919) % 10007 - 5003 AS v FROM range({n}) AS r(i);\n\
                 CREATE TABLE dim AS SELECT i AS k, i % 7 AS w FROM range(1000) AS r(i);\n"
            );
            let (database, load_ms) = timed(|| duckdb_build(&cli, folder.path(), "scale", &script));
            let engine = DuckEngine::open(&cli, &database, 600.0);
            let file_bytes = std::fs::metadata(&database).map(|m| m.len()).unwrap_or(0);
            for (name, sql) in QUERIES {
                let mut times = Vec::new();
                let mut outcome = None;
                for _ in 0..3 {
                    let (o, ms) = timed(|| engine.run(sql));
                    times.push(ms);
                    outcome = Some(o);
                }
                let Some(Outcome::Rows { rows, .. }) = outcome else {
                    panic!("duckdb {n} {name}: {outcome:?}")
                };
                let sum = checksum(&rows);
                if sum != recorded_checksum(n, name) {
                    failures.push(format!("duckdb-{version} {n} {name}: {sum}"));
                }
                let ms = median(times);
                println!("duckdb-{version} {n:>9} {name:<9} {ms:>10.1} ms");
                runs.push(
                    json!({"engine": format!("duckdb-{version}"), "rows": n, "query": name,
                    "load_ms": (load_ms * 10.0).round() / 10.0, "database_bytes": file_bytes,
                    "median_ms": (ms * 100.0).round() / 100.0, "checksum": sum}),
                );
            }
        }
        // what one query costs before any work: two CLI processes (DESCRIBE, then the run)
        let folder = tempfile::tempdir().expect("a scratch folder");
        let database = duckdb_build(&cli, folder.path(), "empty", "CREATE TABLE e (x BIGINT);\n");
        let engine = DuckEngine::open(&cli, &database, 60.0);
        let times: Vec<f64> = (0..5)
            .map(|_| timed(|| engine.run("SELECT 1 AS x")).1)
            .collect();
        let ms = median(times);
        println!("duckdb-{version} per-query floor {ms:.1} ms");
        runs.push(json!({"engine": format!("duckdb-{version}"), "query": "SELECT 1", "median_ms": (ms * 100.0).round() / 100.0}));
    }
    record(
        "scale-rust.json",
        &json!({"profile": if cfg!(debug_assertions) { "debug" } else { "release" }, "queries": QUERIES, "runs": runs}),
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
