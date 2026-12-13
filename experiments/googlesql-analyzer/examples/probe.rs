//! Prints KumoSQL's lineage for one query over the synthetic catalog (triage aid).
use googlesql_analyzer_comparison::corpus::load_catalog;
use kumosql_pipeline::lineage::{trace_query, Catalog};
use kumosql_sql::ast::TableName;

struct C(Vec<(String, Vec<String>)>);
impl Catalog for C {
    fn resolve(&self, t: &TableName) -> Option<String> {
        self.0
            .iter()
            .find(|(n, _)| *n == t.name.to_lowercase())
            .map(|(n, _)| n.clone())
    }
    fn columns(&self, k: &str) -> Option<Vec<String>> {
        self.0.iter().find(|(n, _)| n == k).map(|(_, c)| c.clone())
    }
}

fn main() {
    let sql = std::env::args().nth(1).expect("sql");
    let cat = C(load_catalog()
        .tables
        .into_iter()
        .map(|t| (t.name, t.columns.into_iter().map(|(c, _)| c).collect()))
        .collect());
    let q = kumosql_sql::parse_query(&sql).expect("parse");
    let t = trace_query(&q, &cat, None).expect("trace");
    for c in &t.columns {
        println!(
            "column {} <- {:?} {:?}",
            c.name,
            c.sources
                .iter()
                .map(|r| r.dotted_table())
                .collect::<Vec<_>>(),
            c.unknown
        );
    }
    println!(
        "tables {:?}",
        t.tables
            .iter()
            .map(|r| (&r.key, r.resolved))
            .collect::<Vec<_>>()
    );
    println!(
        "conditions {:?}",
        t.conditions
            .iter()
            .map(|r| r.dotted_table())
            .collect::<Vec<_>>()
    );
    println!(
        "consumed {:?}",
        t.consumed
            .iter()
            .map(|r| r.dotted_table())
            .collect::<Vec<_>>()
    );
}

trait Dotted {
    fn dotted_table(&self) -> String;
}
impl Dotted for kumosql_pipeline::types::ColumnRef {
    fn dotted_table(&self) -> String {
        format!("{}.{}", self.table, self.dotted())
    }
}
