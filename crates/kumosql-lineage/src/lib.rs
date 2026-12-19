//! Complete column lineage of BigQuery scripts.
//!
//! The engine interprets every statement of a script over abstract table state: each table is
//! a list of row groups (the rows one statement wrote, or the rows the table held before the
//! script), each column value records the nodes it is computed from (directly) and the nodes
//! that decide it (conditions). Control flow is followed over every path that can run; loops
//! iterate to a fixpoint; `CALL` inlines procedures; `EXECUTE IMMEDIATE` runs the SQL it
//! builds, evaluated statically when it is built from constants, or read from the executed
//! child jobs when it depends on data. The result is the exact union of the writes that can
//! reach each table's final state, traced to the original source columns.
//!
//! There is no partial result: when a record the analysis needs is missing (a table's
//! columns, a routine's definition, the child jobs of dynamic SQL, a file's columns) the
//! answer is a [`LineageError`] naming it, and no document.
//!
//! Everything runs locally on the caller's machine; nothing connects anywhere.

mod catalog;
mod doc;
mod expr;
mod fold;
pub mod generator;
mod interp;
mod model;
mod query;
mod rel;
mod state;
mod stmt;

pub use catalog::{Catalog, ChildJob, ColumnSchema, LineageError, Result};
pub use doc::{
    CanonicalColumn, CanonicalLineage, ColumnLineage, Hop, LineageDocument, Source, TableLineage,
};
pub use interp::StatementInfo;
pub use model::{Origin, PathStep, StatementRef};

use kumosql_sql::ast::Statement;

use crate::interp::{Interp, Stop};
use crate::state::State;

/// One script to interpret: its SQL, a name for reports, and the job that ran it (for linking
/// child jobs of dynamic SQL).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScriptInput {
    pub name: String,
    pub sql: String,
    pub job_id: Option<String>,
    /// The default project and dataset the script ran with, when they differ from the
    /// catalog's.
    pub default_project: Option<String>,
    pub default_dataset: Option<String>,
}

impl ScriptInput {
    pub fn new(name: impl Into<String>, sql: impl Into<String>) -> Self {
        ScriptInput {
            name: name.into(),
            sql: sql.into(),
            ..ScriptInput::default()
        }
    }

    pub fn job(mut self, job_id: impl Into<String>) -> Self {
        self.job_id = Some(job_id.into());
        self
    }

    pub fn defaults(mut self, project: Option<&str>, dataset: Option<&str>) -> Self {
        self.default_project = project.map(str::to_string);
        self.default_dataset = dataset.map(str::to_string);
        self
    }
}

/// The complete lineage of one script.
pub fn analyze(sql: &str, catalog: &Catalog) -> Result<LineageDocument> {
    analyze_scripts(&[ScriptInput::new("script", sql)], catalog)
}

/// The complete lineage of scripts run one after another, each in its own session (temporary
/// tables, variables and temporary functions do not carry over; tables, views and persistent
/// routines do).
pub fn analyze_scripts(scripts: &[ScriptInput], catalog: &Catalog) -> Result<LineageDocument> {
    let mut interp = Interp::new(catalog);
    let mut st = State::start();
    // the statements of routines the catalog defines, for telling static child jobs apart
    let mut own: Vec<Statement> = Vec::new();
    for ddl in catalog.routines.values() {
        if let Some(stmts) = interp::parse_any(ddl) {
            flatten(&stmts, &mut own);
        }
    }
    let mut parsed = Vec::new();
    for s in scripts {
        let script = kumosql_sql::parse_script(&s.sql).map_err(|e| LineageError::Parse {
            what: s.name.clone(),
            message: e.to_string(),
        })?;
        flatten(&script.statements, &mut own);
        let lines: Vec<usize> = script
            .spans
            .iter()
            .map(|sp| s.sql[..sp.start.min(s.sql.len())].matches('\n').count() + 1)
            .collect();
        parsed.push((script.statements, lines));
    }
    let sites = own
        .iter()
        .filter(|s| {
            matches!(s, Statement::ExecuteImmediate { sql, .. }
                if !matches!(sql, kumosql_sql::ast::Expr::Literal(_)))
        })
        .count();
    *interp.own_statements.borrow_mut() = own;
    interp.dynamic_sites.set(sites);
    for (s, (stmts, lines)) in scripts.iter().zip(parsed) {
        interp.source = s.name.clone();
        interp.job_id = s.job_id.clone();
        let base = interp.defaults.borrow()[0].clone();
        let defaults = (
            s.default_project.clone().or(base.0),
            s.default_dataset.clone().or(base.1),
        );
        interp.defaults.borrow_mut().push(defaults);
        // a new session
        st.slots.retain(|k, _| !k.starts_with("_session."));
        st.vars = vec![Default::default()];
        st.functions.retain(|k, _| k.contains('.'));
        st.ctrl.clear();
        let result = interp.run_script(&stmts, &lines, st);
        interp.defaults.borrow_mut().pop();
        st = result.map_err(|e| to_error(&interp, e))?;
    }
    interp.document(&st).map_err(|e| to_error(&interp, e))
}

fn to_error(interp: &Interp, e: Stop) -> LineageError {
    match e {
        Stop::Input(e) => e,
        Stop::Fail { message, .. } => LineageError::InvalidScript {
            statement: interp.where_(),
            message,
        },
    }
}

/// Every statement, nested ones included.
fn flatten(stmts: &[Statement], out: &mut Vec<Statement>) {
    for s in stmts {
        out.push(s.clone());
        match s {
            Statement::BeginEnd {
                body, exception, ..
            } => {
                flatten(body, out);
                if let Some(e) = exception {
                    flatten(e, out);
                }
            }
            Statement::If {
                branches,
                else_branch,
            }
            | Statement::Case {
                branches,
                else_branch,
                ..
            } => {
                for b in branches {
                    flatten(&b.body, out);
                }
                if let Some(e) = else_branch {
                    flatten(e, out);
                }
            }
            Statement::Loop { body, .. }
            | Statement::While { body, .. }
            | Statement::Repeat { body, .. }
            | Statement::ForIn { body, .. } => flatten(body, out),
            Statement::CreateProcedure(p) => {
                flatten(&p.body, out);
                if let Some(e) = &p.exception {
                    flatten(e, out);
                }
            }
            _ => {}
        }
    }
}
