//! The execution oracle: generated scripts run on many tagged datasets. Every tag that reaches a
//! column must be among the column's claimed sources (direct) or conditions (indirect), and
//! every table and column a run leaves must be in the lineage.

use kumosql_lineage::{analyze, generator};

fn sequences() -> u64 {
    std::env::var("KUMO_LINEAGE_SEQUENCES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10_000)
}

#[test]
fn generated_scripts_are_sound_against_the_oracle() {
    let n = sequences();
    let datasets: u64 = 48;
    let catalog = generator::catalog();
    let mut failures = Vec::new();
    for seed in 0..n {
        let sql = generator::script(seed);
        let result = analyze(&sql, &catalog)
            .map_err(|e| format!("lineage error: {e}"))
            .and_then(|doc| {
                generator::check_soundness(&sql, &doc, (0..datasets).map(|d| seed * 1000 + d))
            });
        if let Err(e) = result {
            failures.push(format!("seed {seed}: {e}\n{sql}"));
            if failures.len() >= 5 {
                break;
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
