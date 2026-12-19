//! Print a generated script, its lineage and what the oracle reached, for one seed.
use std::collections::BTreeMap;

fn main() {
    let seed: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .expect("seed");
    let filter = std::env::args().nth(2);
    let sql = kumosql_lineage::generator::script(seed);
    println!("{sql}\n");
    let doc = match kumosql_lineage::analyze(&sql, &kumosql_lineage::generator::catalog()) {
        Ok(d) => d,
        Err(e) => {
            println!("ERROR {e}");
            return;
        }
    };
    let mut reached: BTreeMap<(String, String), (Vec<String>, Vec<String>)> = BTreeMap::new();
    let (mut ok, mut failed) = (0, 0);
    for d in 0..48u64 {
        let data = kumosql_lineage::generator::dataset(seed * 1000 + d);
        match kumosql_eval::oracle::run(&sql, "p", "ds", &data) {
            Ok(kumosql_eval::oracle::Outcome::Completed(t)) => {
                ok += 1;
                for (table, cols) in t {
                    for (c, r) in cols {
                        let e = reached.entry((table.clone(), c)).or_default();
                        for x in r.d {
                            if !e.0.contains(&x) {
                                e.0.push(x);
                            }
                        }
                        for x in r.i {
                            if !e.1.contains(&x) {
                                e.1.push(x);
                            }
                        }
                    }
                }
            }
            Ok(kumosql_eval::oracle::Outcome::Failed(_)) => failed += 1,
            Err(e) => println!("oracle: {e:?}"),
        }
    }
    println!("completed {ok}, failed {failed}");
    if let Err(e) = kumosql_lineage::generator::check_against_oracle(
        &sql,
        &doc,
        (0..std::env::var("MAXD")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1000u64))
            .map(|d| seed * 100_000 + d),
        48,
    ) {
        println!("MISMATCH {e}");
    }
    for t in &doc.tables {
        for c in &t.columns {
            let name = format!("{}.{}", t.table, c.column);
            if filter.as_ref().is_some_and(|f| !name.contains(f.as_str())) {
                continue;
            }
            let s: Vec<String> = c.sources.iter().map(|s| s.origin.to_string()).collect();
            let i: Vec<String> = c.conditions.iter().map(|s| s.origin.to_string()).collect();
            println!("{name} [{}]\n  claim  d {s:?}\n  claim  i {i:?}", t.state);
            if let Some((d, i)) = reached.get(&(t.table.clone(), c.column.to_lowercase())) {
                let mut d = d.clone();
                d.sort();
                let mut i = i.clone();
                i.sort();
                println!("  reach  d {d:?}\n  reach  i {i:?}");
            }
        }
    }
}
