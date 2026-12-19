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

/// Check one script for soundness and reachability on `n` datasets.
fn assert_exact(sql: &str, seeds: std::ops::Range<u64>) {
    let doc = analyze(sql, &generator::catalog()).expect("lineage");
    generator::check_against_oracle(sql, &doc, seeds, 48).unwrap_or_else(|e| panic!("{e}\n{sql}"));
}

/// `UPDATE ... FROM` splits the rows by whether their key matches; a later `MERGE` on the same
/// key with `WHEN NOT MATCHED BY SOURCE THEN DELETE` then keeps one part and deletes the other
/// with certainty. Which rows remain is still decided by the key's values (seed 6177).
#[test]
fn merge_delete_after_key_split_keeps_the_match_as_a_row_condition() {
    let sql = "CREATE TABLE t1 AS SELECT a.x AS c1, a.k AS c3 FROM p.ds.a AS a;\n\
               UPDATE t1 AS o SET c3 = s.y FROM p.ds.b AS s WHERE o.c1 = s.k;\n\
               MERGE t1 AS o USING p.ds.b AS s ON o.c1 = s.k\n\
               WHEN NOT MATCHED BY SOURCE THEN DELETE;";
    assert_exact(sql, 0..1000);
    let sql = generator::script(6177);
    let doc = analyze(&sql, &generator::catalog()).expect("lineage");
    generator::check_soundness(&sql, &doc, 6_177_000..6_177_048)
        .unwrap_or_else(|e| panic!("{e}\n{sql}"));
}
