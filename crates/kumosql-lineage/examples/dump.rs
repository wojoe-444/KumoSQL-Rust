//! Print the lineage of the script on standard input (catalog tables as `--table ds.t a,b`).
use std::io::Read;

fn main() {
    let mut sql = String::new();
    std::io::stdin().read_to_string(&mut sql).expect("stdin");
    let mut catalog = kumosql_lineage::Catalog::with_defaults(Some("p"), Some("ds"));
    let args: Vec<String> = std::env::args().collect();
    let mut k = 1;
    while k < args.len() {
        if args[k] == "--table" {
            let cols: Vec<String> = args[k + 2].split(',').map(str::to_string).collect();
            catalog = catalog.table(&args[k + 1], cols);
            k += 3;
        } else {
            k += 1;
        }
    }
    match kumosql_lineage::analyze(&sql, &catalog) {
        Ok(doc) => {
            for t in &doc.tables {
                println!("{} [{} {}]", t.table, t.kind, t.state);
                for c in &t.columns {
                    let s: Vec<String> = c
                        .sources
                        .iter()
                        .map(|s| {
                            let p: Vec<String> = s
                                .paths
                                .iter()
                                .filter(|p| !p.is_empty())
                                .map(|p| p.iter().map(|x| x.label()).collect::<Vec<_>>().join("+"))
                                .collect();
                            if p.is_empty() {
                                s.origin.to_string()
                            } else {
                                format!("{} via {}", s.origin, p.join(" | "))
                            }
                        })
                        .collect();
                    let cnd: Vec<String> =
                        c.conditions.iter().map(|s| s.origin.to_string()).collect();
                    println!("  {} <- {}", c.column, s.join(", "));
                    if !cnd.is_empty() {
                        println!("     if {}", cnd.join(", "));
                    }
                    println!("     hops {}", c.hops.len());
                }
            }
        }
        Err(e) => println!("ERROR {e}"),
    }
}
