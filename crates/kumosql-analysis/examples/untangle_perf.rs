//! Time `untangle::score_pipeline` on a generated project with many models that share
//! sub-expressions and many diamonds that re-use the same filter pairs.
//!
//! ```text
//! cargo run --release -p kumosql-analysis --example untangle_perf -- [families] [diamonds]
//! ```
//!
//! Prints one line per run: the stage timings are the whole `score_pipeline` call, plus a digest
//! of the JSON report so a before/after comparison can confirm the output did not change.

use std::time::Instant;

use kumosql_analysis::untangle::{score_pipeline, UntangleConfig};
use kumosql_pipeline::Pipeline;

/// Filters a branch may apply; a small pool so the same pair meets again and again.
const FILTERS: [&str; 8] = [
    "status = 'paid'",
    "status IN ('paid', 'open')",
    "amount > 0",
    "amount > 10 AND status = 'paid'",
    "region = 'north'",
    "status = 'paid' AND amount > 0",
    "amount BETWEEN 0 AND 100",
    "status != 'void'",
];

/// A computation with a few nested sub-expressions; `family` varies its literals.
fn expression(family: usize) -> String {
    format!("COALESCE(NULLIF(TRIM(CONCAT(region, '-{family}')), ''), 'unknown_{family}')")
}

fn ladder(family: usize) -> String {
    format!(
        "CASE WHEN status = 'paid' THEN amount * {a} WHEN status = 'open' THEN amount * {b} ELSE 0 END",
        a = 1 + family % 7,
        b = 2 + family % 5
    )
}

fn main() {
    let mut args = std::env::args().skip(1);
    let families: usize = args.next().and_then(|a| a.parse().ok()).unwrap_or(600);
    let diamonds: usize = args.next().and_then(|a| a.parse().ok()).unwrap_or(600);

    let mut models: Vec<(String, String)> = Vec::new();
    // Every family sits in three stage models under its own column names, so each family's
    // sub-expressions share one site set and different families have different ones.
    let carriers = (families / 5).max(6);
    let mut columns: Vec<Vec<String>> =
        vec![vec!["id".to_string(), "status".to_string(), "amount".to_string()]; carriers];
    for f in 0..families {
        let mut picks: Vec<usize> = Vec::new();
        let mut step = 1;
        while picks.len() < 3 {
            let m = (f * 7 + step * 13 + f / carriers) % carriers;
            if !picks.contains(&m) {
                picks.push(m);
            }
            step += 1;
        }
        for m in picks {
            columns[m].push(format!("{} AS region_{f}", expression(f)));
            columns[m].push(format!("ROUND({} / 3, 2) AS scaled_{f}", ladder(f)));
        }
    }
    for (m, cols) in columns.iter().enumerate() {
        models.push((
            format!("stage_{m}"),
            format!("SELECT {} FROM raw_orders", cols.join(", ")),
        ));
    }
    for d in 0..diamonds {
        let root = format!("root_{d}");
        models.push((
            root.clone(),
            "SELECT id, status, amount, region FROM raw_orders".to_string(),
        ));
        let (fa, fb) = (
            FILTERS[d % FILTERS.len()],
            FILTERS[(d / FILTERS.len() + d + 1) % FILTERS.len()],
        );
        models.push((
            format!("branch_{d}_a"),
            format!("SELECT id, status, amount FROM {root} WHERE {fa}"),
        ));
        models.push((
            format!("branch_{d}_b"),
            format!("SELECT id, status, amount FROM {root} WHERE {fb}"),
        ));
        models.push((
            format!("joined_{d}"),
            format!(
                "SELECT id, status, amount FROM branch_{d}_a UNION ALL SELECT id, status, amount FROM branch_{d}_b"
            ),
        ));
    }
    let pipeline = Pipeline::from_queries(models, None);
    let config = UntangleConfig::default();

    let start = Instant::now();
    let report = score_pipeline(&pipeline, &config, None);
    let elapsed = start.elapsed();
    let json = serde_json::to_string(&report).expect("report serializes");
    let digest = json.bytes().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
    });
    println!(
        "models={} findings={} json_bytes={} digest={digest:016x} score_pipeline={:.3}s",
        pipeline.models.len(),
        report.findings.len(),
        json.len(),
        elapsed.as_secs_f64()
    );
}
