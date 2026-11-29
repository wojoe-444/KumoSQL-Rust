//! Single-relation filters run on stored rows, with the pure-Rust evaluator (SQL's three-valued
//! logic: a row passes only when the filter is TRUE).

use kumosql_eval::{evaluate, Database, EvalOptions, EvalType, Table, Value};
use kumosql_sql::ast::Expr;
use kumosql_sql::printer::expr_to_sql;

use super::{Scalar, TableStats};

/// Which of `rows` pass all `filters`, for a table with the given `columns` read as `alias`.
/// `None` when there is nothing to filter by or the evaluator cannot run a filter (an unknown
/// function, a type mismatch): what cannot be evaluated is never guessed.
pub(super) fn passing_in(
    columns: &[String],
    rows: &[Vec<Scalar>],
    alias: &str,
    filters: &[Expr],
) -> Option<Vec<bool>> {
    if filters.is_empty() {
        return None;
    }
    let types: Vec<(String, EvalType)> = columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let t = rows
                .iter()
                .find_map(|r| r.get(i).and_then(Scalar::eval_type))
                .unwrap_or(EvalType::String);
            (c.clone(), t)
        })
        .collect();
    let mut table_columns = types.clone();
    table_columns.push(("__kumo_row".into(), EvalType::Int64));
    let values: Vec<Vec<Value>> = rows
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let mut values: Vec<Value> = r
                .iter()
                .zip(types.iter())
                .map(|(s, (_, t))| match (s.to_value(), t) {
                    (Value::Int64(x), EvalType::Float64) => Value::Float64(x as f64),
                    (v, _) => v,
                })
                .collect();
            values.push(Value::Int64(i as i64));
            values
        })
        .collect();
    let mut db = Database::new();
    db.add("__kumo_sample", Table::new(table_columns, values));
    let condition = filters
        .iter()
        .map(|f| format!("({})", expr_to_sql(f)))
        .collect::<Vec<_>>()
        .join(" AND ");
    let sql =
        format!("SELECT __kumo_row, COALESCE({condition}, FALSE) FROM __kumo_sample AS {alias}");
    let result = evaluate(&sql, &db, &EvalOptions::default()).ok()?;
    let mut out = vec![false; rows.len()];
    for row in result.rows {
        if let (Value::Int64(i), Value::Bool(b)) = (&row[0], &row[1]) {
            out[*i as usize] = *b;
        }
    }
    Some(out)
}

/// Which stored rows of a table pass all `filters` (run on the pure-Rust evaluator).
pub fn passing_rows(ts: &TableStats, alias: &str, filters: &[Expr]) -> Option<Vec<bool>> {
    passing_in(&ts.columns, &ts.sample, alias, filters)
}
