//! A pure-Rust GoogleSQL / BigQuery reference evaluator.
//!
//! [`evaluate`] runs a query (text, or a [`kumosql_sql::Query`] tree through [`evaluate_query`]) against in-memory
//! tables and returns the rows BigQuery returns, or one of three failures ([`EvalFailure`]):
//!
//! * `Unsupported`: a construct this evaluator does not implement or cannot be sure how BigQuery reads. It is never
//!   an approximation: declining is always preferred to a wrong answer.
//! * `AnalysisError`: BigQuery rejects the query before running it.
//! * `RuntimeError`: BigQuery fails while running it on this data (division by zero, INT64 overflow, an
//!   out-of-bounds `OFFSET`, a failed `CAST`, a scalar subquery returning several rows...).
//!
//! The query is analysed once, as BigQuery does: names are resolved and every expression gets a static type
//! (literal coercion, supertypes, NULL typing), then execution runs closures over the rows.
//!
//! For Dataform SQLX, see [`evaluate`] for how to supply synthetic tables and which
//! interpolations can be evaluated offline.
//!
//! ```
//! use kumosql_eval::{evaluate, Database, EvalOptions, EvalType, Table, Value};
//!
//! let mut db = Database::new();
//! db.add(
//!     "shop.orders",
//!     Table::new(
//!         vec![("id".into(), EvalType::Int64), ("amount".into(), EvalType::Float64)],
//!         vec![vec![Value::Int64(1), Value::Float64(2.5)], vec![Value::Int64(2), Value::Null]],
//!     ),
//! );
//! let result = evaluate("SELECT COUNT(*) AS n, COUNT(amount) AS priced FROM shop.orders", &db, &EvalOptions::default()).unwrap();
//! assert_eq!(result.rows, vec![vec![Value::Int64(2), Value::Int64(1)]]);
//! ```

mod aggregates;
mod ast_util;
pub mod database;
pub mod datetime;
mod engine;
pub mod error;
mod expr;
pub mod farmhash;
mod functions;
pub mod numeric;
mod runtime;
mod sqlx;
pub mod types;
pub mod value;
mod windows;

use indexmap::IndexMap;
use kumosql_sql::{Query, Statement};

pub use database::{results_bag_equal, results_equal, Database, EvalOptions, EvalResult, Table};
pub use error::EvalFailure;
pub use numeric::{BigNumeric, Numeric};
pub use types::EvalType;
pub use value::{format_double, group_key, Interval, Key, Value};

use crate::engine::Compiler;
use crate::error::{unsup, ARG_MARK};
use crate::runtime::{Ctx, Env};

/// Evaluate one GoogleSQL query or the query body of a Dataform SQLX file.
///
/// SQLX reads only caller-supplied [`Database`] tables. Literal `ref` and `resolve`
/// targets use [`Database::lookup`]. For `self()`, supply an explicit literal
/// `config.name` and register that table, qualified by schema and database if given.
/// There is no project lookup, file access, JavaScript execution or incremental run.
/// Blocks such as `js`, `pre_operations`, `post_operations` and `input` are skipped.
/// The caller supplies the state the query should read, including any effects of setup.
/// Computed targets, `when(...)` and interpolations outside whole table positions
/// return [`EvalFailure::Unsupported`], even inside SQL strings.
///
/// ```
/// use kumosql_eval::{evaluate, Database, EvalOptions, Table, Value};
///
/// let orders = Table::with_types(&[("id", "INT64")], vec![vec![Value::Int64(7)]]).unwrap();
/// let db = Database::with_tables([("shop.orders", orders)]);
/// let sqlx = r#"config { type: "view" }
/// js { const unused = 1; }
/// SELECT id FROM ${ref("shop", "orders")}"#;
/// let result = evaluate(sqlx, &db, &EvalOptions::default()).unwrap();
/// assert_eq!(result.rows, vec![vec![Value::Int64(7)]]);
/// ```
pub fn evaluate(
    sql: &str,
    db: &Database,
    options: &EvalOptions,
) -> Result<EvalResult, EvalFailure> {
    let statement = sqlx::parse_statement(sql, "query")?;
    evaluate_statement(&statement, db, options)
}

/// Evaluate a parsed statement (only queries are evaluated).
pub fn evaluate_statement(
    statement: &Statement,
    db: &Database,
    options: &EvalOptions,
) -> Result<EvalResult, EvalFailure> {
    match statement {
        Statement::Query(q) => evaluate_query(q, db, options),
        _ => Err(unsup("a statement that is not a query")),
    }
}

/// Evaluate a parsed query.
pub fn evaluate_query(
    query: &Query,
    db: &Database,
    options: &EvalOptions,
) -> Result<EvalResult, EvalFailure> {
    clean(run(query, db, options))
}

fn run(query: &Query, db: &Database, options: &EvalOptions) -> Result<EvalResult, EvalFailure> {
    let zone = datetime::zone(&options.time_zone)?;
    let params: IndexMap<String, (EvalType, value::Value)> = options
        .params
        .iter()
        .map(|(k, v)| (k.trim_start_matches('@').to_lowercase(), v.clone()))
        .collect();
    let compiler = Compiler::new(db, zone, &params);
    let scope = compiler.empty_scope(None);
    let plan = compiler.query(query, &scope)?;
    for (_, t) in &plan.columns {
        if t.foreign() {
            return Err(unsup(format!(
                "output column of a type this evaluator does not compute with: {t}"
            )));
        }
    }
    let ctx = Ctx::new(zone, options.now_micros, options.max_recursion);
    let env = Env {
        row: &[],
        outer: None,
        ctx: &ctx,
        ctes: None,
    };
    let rows = (plan.run)(&env)?;
    for row in &rows {
        for v in row {
            check_writable(v)?;
        }
    }
    let reasons = ctx.reasons.borrow().clone();
    Ok(EvalResult {
        columns: plan.columns,
        rows,
        ordered: plan.ordered,
        deterministic: !ctx.nondeterministic.get(),
        inexact: ctx.inexact.get(),
        value_table: plan.value_table,
        reasons,
    })
}

/// BigQuery cannot write an array holding a NULL element into a result.
fn check_writable(v: &value::Value) -> Result<(), EvalFailure> {
    match v {
        value::Value::Array(items) => {
            for x in items {
                if x.is_null() {
                    return Err(EvalFailure::RuntimeError(
                        "Array cannot have a null element; error in writing field".into(),
                    ));
                }
                check_writable(x)?;
            }
            Ok(())
        }
        value::Value::Struct(fields) => fields.iter().try_for_each(|(_, x)| check_writable(x)),
        _ => Ok(()),
    }
}

fn clean(result: Result<EvalResult, EvalFailure>) -> Result<EvalResult, EvalFailure> {
    result.map_err(|e| match e {
        EvalFailure::RuntimeError(m) => {
            let mut m = m.as_str();
            while let Some(rest) = m.strip_prefix(ARG_MARK) {
                m = rest;
            }
            EvalFailure::RuntimeError(m.to_string())
        }
        other => other,
    })
}
