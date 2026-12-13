use kumosql_cli::{checks, Generated};
use std::path::Path;

#[test]
fn generated_dependency_sql_distinguishes_duplicate_nulls_from_mixed_nulls() {
    use kumosql_prover::{
        evaluate_sql, Database, Table,
        Value::{Int, Null},
    };

    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/proofs/fd.json");
    let doc = checks(&manifest, None).unwrap();
    let Generated::Generated(query) = &doc.report.checks[0].violation_sql else {
        panic!("expected plain SQL for a functional dependency");
    };
    let mut db = Database::new();
    db.insert(
        "t",
        Table {
            columns: vec!["a".into(), "b".into()],
            rows: vec![
                vec![Int(1), Null],
                vec![Int(1), Null],
                vec![Int(2), Null],
                vec![Int(2), Int(7)],
            ],
        },
    );
    let violations = evaluate_sql(&query.sql, &db).unwrap();
    assert_eq!(violations.rows, vec![vec![Int(2), Int(2)]]);
}
