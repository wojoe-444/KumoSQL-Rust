//! Set operations that match columns by name trace each output column to the columns of the
//! same name in every branch, not to the columns at the same position.

use kumosql_lineage::{analyze, generator};

/// The columns of the table a script writes, and each column's sources as `table.column`.
fn written(sql: &str) -> Vec<(String, Vec<String>)> {
    let doc = analyze(sql, &generator::catalog()).expect("lineage");
    let table = doc.table("p.ds.out").expect("the written table");
    table
        .columns
        .iter()
        .map(|c| {
            let mut sources: Vec<String> = c
                .sources
                .iter()
                .map(|s| format!("{:?}", s.origin))
                .collect();
            sources.sort();
            (c.column.clone(), sources)
        })
        .collect()
}

fn reads(sources: &[String], table: &str, column: &str) -> bool {
    sources
        .iter()
        .any(|s| s.contains(&format!("p.ds.{table}")) && s.contains(&format!("\"{column}\"")))
}

#[test]
fn by_name_pairs_columns_by_name_not_by_position() {
    let columns = written(
        "CREATE TABLE p.ds.out AS \
         SELECT k, x FROM p.ds.a UNION ALL BY NAME SELECT y AS x, k FROM p.ds.b;",
    );
    let names: Vec<&str> = columns.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["k", "x"]);
    let k = &columns[0].1;
    let x = &columns[1].1;
    // k comes from a.k and b.k although it is the second column of the right branch
    assert!(reads(k, "a", "k") && reads(k, "b", "k"), "{k:?}");
    assert!(!reads(k, "b", "y"), "{k:?}");
    // x comes from a.x and b.y (aliased x)
    assert!(reads(x, "a", "x") && reads(x, "b", "y"), "{x:?}");
    assert!(!reads(x, "b", "k"), "{x:?}");
}

#[test]
fn full_inner_and_corresponding_modes_choose_the_output_columns() {
    let full = written(
        "CREATE TABLE p.ds.out AS \
         SELECT k, x FROM p.ds.a FULL OUTER UNION ALL BY NAME SELECT y, k FROM p.ds.b;",
    );
    let names: Vec<&str> = full.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["k", "x", "y"]);
    assert!(reads(&full[2].1, "b", "y") && !reads(&full[2].1, "a", "x"));
    for sql in [
        "CREATE TABLE p.ds.out AS \
         SELECT k, x FROM p.ds.a INNER UNION ALL BY NAME SELECT y, k FROM p.ds.b;",
        "CREATE TABLE p.ds.out AS \
         SELECT k, x FROM p.ds.a UNION ALL CORRESPONDING SELECT y, k FROM p.ds.b;",
    ] {
        let columns = written(sql);
        let names: Vec<&str> = columns.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["k"], "{sql}");
    }
}
