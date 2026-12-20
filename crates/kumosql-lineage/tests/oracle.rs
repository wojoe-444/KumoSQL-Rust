//! The execution oracle: generated scripts run on many tagged datasets. Every tag that reaches a
//! column must be among the column's claimed sources (direct) or conditions (indirect), and
//! every table and column a run leaves must be in the lineage.
//!
//! Normal dev/test runs execute a fast 64-script smoke slice (`opt-level = 0`).
//! Run the full 10,000-script sharded oracle with the optimized `oracle` profile:
//!
//! ```sh
//! cargo test --profile oracle -p kumosql-lineage --test oracle -- --ignored
//! cargo nextest run --cargo-profile oracle -p kumosql-lineage --test oracle --run-ignored ignored-only
//! ```

use kumosql_lineage::{analyze, generator};

fn sequences() -> u64 {
    std::env::var("KUMO_LINEAGE_SEQUENCES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10_000)
}

const SMOKE_SEQUENCES: u64 = 64;
const SHARDS: u64 = 8;

fn run_range(start: u64, n: u64, step: usize) {
    let datasets: u64 = 48;
    let catalog = generator::catalog();
    let mut failures = Vec::new();
    for seed in (start..n).step_by(step) {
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

fn run_shard(shard: u64) {
    run_range(shard, sequences(), SHARDS as usize);
}

#[test]
fn generated_scripts_smoke_against_the_oracle() {
    let n = std::env::var("KUMO_LINEAGE_SEQUENCES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(SMOKE_SEQUENCES)
        .min(SMOKE_SEQUENCES);
    run_range(0, n, 1);
}

#[test]
#[ignore = "10,000-script oracle: run with `cargo test --profile oracle -p kumosql-lineage --test oracle -- --ignored`"]
fn generated_scripts_are_sound_against_the_oracle_shard_0() {
    run_shard(0);
}

#[test]
#[ignore = "10,000-script oracle: run with `cargo test --profile oracle -p kumosql-lineage --test oracle -- --ignored`"]
fn generated_scripts_are_sound_against_the_oracle_shard_1() {
    run_shard(1);
}

#[test]
#[ignore = "10,000-script oracle: run with `cargo test --profile oracle -p kumosql-lineage --test oracle -- --ignored`"]
fn generated_scripts_are_sound_against_the_oracle_shard_2() {
    run_shard(2);
}

#[test]
#[ignore = "10,000-script oracle: run with `cargo test --profile oracle -p kumosql-lineage --test oracle -- --ignored`"]
fn generated_scripts_are_sound_against_the_oracle_shard_3() {
    run_shard(3);
}

#[test]
#[ignore = "10,000-script oracle: run with `cargo test --profile oracle -p kumosql-lineage --test oracle -- --ignored`"]
fn generated_scripts_are_sound_against_the_oracle_shard_4() {
    run_shard(4);
}

#[test]
#[ignore = "10,000-script oracle: run with `cargo test --profile oracle -p kumosql-lineage --test oracle -- --ignored`"]
fn generated_scripts_are_sound_against_the_oracle_shard_5() {
    run_shard(5);
}

#[test]
#[ignore = "10,000-script oracle: run with `cargo test --profile oracle -p kumosql-lineage --test oracle -- --ignored`"]
fn generated_scripts_are_sound_against_the_oracle_shard_6() {
    run_shard(6);
}

#[test]
#[ignore = "10,000-script oracle: run with `cargo test --profile oracle -p kumosql-lineage --test oracle -- --ignored`"]
fn generated_scripts_are_sound_against_the_oracle_shard_7() {
    run_shard(7);
}
