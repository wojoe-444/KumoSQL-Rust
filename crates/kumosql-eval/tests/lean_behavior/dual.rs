use kumosql_eval::{evaluate, Database, EvalFailure, EvalOptions, EvalType, Table, Value};

pub fn db<const N: usize>(cols: [(&str, EvalType, Value); N]) -> Database {
    let (schema, row) = cols.into_iter().map(|(n, t, v)| ((n.into(), t), v)).unzip();
    Database::with_tables([("t", Table::new(schema, vec![row]))])
}

pub fn run(db: &Database, expr: &str) -> Result<Value, EvalFailure> {
    let read = |source: &str| {
        evaluate(
            &format!("SELECT {expr} FROM {source}"),
            db,
            &EvalOptions::default(),
        )
        .map(|mut result| {
            assert!(result.deterministic);
            assert_eq!(result.rows.len(), 1);
            assert_eq!(result.rows[0].len(), 1);
            result.rows.remove(0).remove(0)
        })
    };
    let sql = read("t");
    assert_eq!(sql, read(r#"${ref("t")}"#), "{expr}");
    sql
}

pub fn int(i: Option<i64>) -> String {
    i.map_or_else(|| "none".into(), |x| format!("(some ({x}))"))
}
