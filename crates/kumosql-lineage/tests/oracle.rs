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

const SHARDS: u64 = 8;

fn run_shard(shard: u64) {
    let n = sequences();
    let datasets: u64 = 48;
    let catalog = generator::catalog();
    let mut failures = Vec::new();
    for seed in (shard..n).step_by(SHARDS as usize) {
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

#[test]
fn generated_scripts_are_sound_against_the_oracle_shard_0() {
    run_shard(0);
}

#[test]
fn generated_scripts_are_sound_against_the_oracle_shard_1() {
    run_shard(1);
}

#[test]
fn generated_scripts_are_sound_against_the_oracle_shard_2() {
    run_shard(2);
}

#[test]
fn generated_scripts_are_sound_against_the_oracle_shard_3() {
    run_shard(3);
}

#[test]
fn generated_scripts_are_sound_against_the_oracle_shard_4() {
    run_shard(4);
}

#[test]
fn generated_scripts_are_sound_against_the_oracle_shard_5() {
    run_shard(5);
}

#[test]
fn generated_scripts_are_sound_against_the_oracle_shard_6() {
    run_shard(6);
}

#[test]
fn generated_scripts_are_sound_against_the_oracle_shard_7() {
    run_shard(7);
}
