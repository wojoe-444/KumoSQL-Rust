//! Check generated scripts `first..first+n` against the oracle (sources and reachability) and
//! print every failure: `survey <first> <n>`.

fn main() {
    let args: Vec<u64> = std::env::args()
        .skip(1)
        .filter_map(|a| a.parse().ok())
        .collect();
    let (first, n) = (
        args.first().copied().unwrap_or(0),
        args.get(1).copied().unwrap_or(1000),
    );
    let catalog = kumosql_lineage::generator::catalog();
    let mut failed = 0;
    for seed in first..first + n {
        let sql = kumosql_lineage::generator::script(seed);
        let result = kumosql_lineage::analyze(&sql, &catalog)
            .map_err(|e| format!("lineage error: {e}"))
            .and_then(|doc| {
                kumosql_lineage::generator::check_against_oracle(
                    &sql,
                    &doc,
                    (0..1000).map(|d| seed * 1000 + d),
                    48,
                )
            });
        if let Err(e) = result {
            failed += 1;
            println!("seed {seed}: {e}");
        }
    }
    println!("{failed} of {n} failed");
}
