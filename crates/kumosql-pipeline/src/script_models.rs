//! The statements of an inline BigQuery script read as the entries of a [`Pipeline`]
//! ([`Pipeline::from_sql`]): table DDL, one model per `CREATE TABLE ... AS` / `CREATE VIEW`, and
//! the other statements as unnamed queries.
//!
//! A model's SQL is its statement after what it needs from earlier in the script: every
//! `DECLARE` / `SET` before it and the temporary tables it reads (with the temporary tables those
//! read, and the `INSERT` / `MERGE` statements that fill them). A `CALL` of a known procedure with
//! simple arguments is read as the procedure body ([`crate::procedures`]), so the tables the
//! body creates become models; a `CALL` that is not inlined stays an unnamed query.
//!
//! [`Pipeline`]: crate::Pipeline
//! [`Pipeline::from_sql`]: crate::Pipeline::from_sql

use std::collections::{BTreeMap, BTreeSet};

use kumosql_sql::ast::{CreateTable, Statement};
use kumosql_sql::scripts::{analyse_script, split_script, MAX_PROCEDURE_DEPTH};

use crate::procedures::{call_parts, ProcedureSet};

pub(crate) enum Entry {
    Function(String),
    Ddl(Box<CreateTable>),
    Table(Box<CreateTable>, String),
    View(bool, String, String),
    Unnamed(String),
}

#[derive(Debug, Clone, Default)]
struct Temp {
    /// The statements that build it, in order (`CREATE TEMP TABLE`, then `INSERT`s or `MERGE`s).
    texts: Vec<String>,
    /// The other temporary tables those statements read.
    reads: BTreeSet<String>,
    /// When it was created, to keep the script's order.
    order: usize,
}

#[derive(Debug, Clone, Default)]
struct Context {
    declares: Vec<String>,
    temps: BTreeMap<String, Temp>,
    counter: usize,
}

impl Context {
    /// The temporary tables `text` reads, by lower-cased name.
    fn temp_reads(&self, text: &str) -> BTreeSet<String> {
        if self.temps.is_empty() {
            return BTreeSet::new();
        }
        let analysis = analyse_script(text);
        let mut reads = analysis.all_reads();
        reads.extend(analysis.side_reads.values().cloned());
        reads
            .iter()
            .filter(|t| t.project.is_none())
            .filter(|t| {
                t.dataset.is_none()
                    || t.dataset
                        .as_deref()
                        .is_some_and(|d| d.eq_ignore_ascii_case("_session"))
            })
            .map(|t| t.name.to_lowercase())
            .filter(|name| self.temps.contains_key(name))
            .collect()
    }

    /// The temporary tables `text` writes rows into (not the ones it creates).
    fn temp_writes(&self, text: &str) -> Vec<String> {
        if self.temps.is_empty() {
            return Vec::new();
        }
        analyse_script(text)
            .writes
            .iter()
            .filter(|w| w.table.project.is_none())
            .map(|w| w.table.name.to_lowercase())
            .filter(|name| self.temps.contains_key(name))
            .collect()
    }

    fn create_temp(&mut self, name: &str, text: &str) {
        let reads = self.temp_reads(text);
        self.counter += 1;
        self.temps.insert(
            name.to_lowercase(),
            Temp {
                texts: vec![text.to_string()],
                reads,
                order: self.counter,
            },
        );
    }

    /// `text` after the declarations and the temporary tables it needs, one statement each.
    fn with_context(&self, text: &str) -> String {
        let mut needed: BTreeSet<String> = self.temp_reads(text);
        let mut pending: Vec<String> = needed.iter().cloned().collect();
        while let Some(name) = pending.pop() {
            if let Some(temp) = self.temps.get(&name) {
                for read in &temp.reads {
                    if needed.insert(read.clone()) {
                        pending.push(read.clone());
                    }
                }
            }
        }
        let mut temps: Vec<&Temp> = needed.iter().filter_map(|n| self.temps.get(n)).collect();
        temps.sort_by_key(|t| t.order);
        let mut parts: Vec<String> = self.declares.clone();
        for temp in temps {
            parts.extend(temp.texts.iter().cloned());
        }
        if parts.is_empty() {
            return text.to_string();
        }
        parts.push(text.to_string());
        parts.join(";\n")
    }
}

/// The entries of `sql`, a script. `procedures` are the procedures defined elsewhere.
pub(crate) fn script_entries(sql: &str, procedures: &ProcedureSet) -> Vec<Entry> {
    let known = ProcedureSet::from_sql([sql]).with_fallback(procedures);
    let mut entries = Vec::new();
    read(
        sql,
        &known,
        &mut Context::default(),
        &mut Vec::new(),
        &mut entries,
    );
    entries
}

fn read(
    sql: &str,
    procedures: &ProcedureSet,
    outer: &mut Context,
    stack: &mut Vec<String>,
    entries: &mut Vec<Entry>,
) {
    // a procedure body is read with its own declarations and temporary tables
    let mut bodies: BTreeMap<String, Context> = BTreeMap::new();
    for stmt in split_script(sql) {
        let ctx = if stmt.in_procedure.is_empty() {
            &mut *outer
        } else {
            bodies.entry(stmt.in_procedure.to_lowercase()).or_default()
        };
        let text = stmt.text;
        if stmt.in_procedure.is_empty() && call_parts(&text).is_some() {
            if let Ok(inlined) = procedures.inline_call(&text, "", "") {
                let key = inlined.procedure.to_lowercase();
                if !stack.contains(&key) && stack.len() < MAX_PROCEDURE_DEPTH {
                    // the body sees the caller's temporary tables (and its variables, which the
                    // arguments may name); temporary tables it creates stay for the caller
                    let mut inner = Context {
                        declares: ctx.declares.clone(),
                        temps: ctx.temps.clone(),
                        counter: ctx.counter,
                    };
                    stack.push(key);
                    read(&inlined.script, procedures, &mut inner, stack, entries);
                    stack.pop();
                    ctx.temps = inner.temps;
                    ctx.counter = inner.counter;
                    continue;
                }
            }
        }
        match kumosql_sql::parse_statement(&text) {
            Ok(Statement::CreateTable(ct)) if ct.temporary => {
                let name = ct.name.table_name().name;
                ctx.create_temp(&name, &text);
            }
            Ok(Statement::CreateTable(ct)) if ct.query.is_none() && !ct.columns.is_empty() => {
                entries.push(Entry::Ddl(ct));
            }
            Ok(Statement::CreateTable(ct)) => {
                let sql = ctx.with_context(&text);
                entries.push(Entry::Table(ct, sql));
            }
            Ok(Statement::CreateFunction(_)) => entries.push(Entry::Function(text)),
            Ok(Statement::CreateView(cv)) => {
                let sql = ctx.with_context(&text);
                entries.push(Entry::View(cv.materialized, cv.name.dotted(), sql));
            }
            Ok(Statement::Declare { .. } | Statement::Set { .. }) => {
                ctx.declares.push(text);
            }
            Ok(
                Statement::CreateSchema(_)
                | Statement::Drop(_)
                | Statement::AlterTable(_)
                | Statement::CreateTableFunction(_)
                | Statement::CreateProcedure(_),
            ) => {}
            Ok(_) | Err(_) => {
                let sql = ctx.with_context(&text);
                // rows added to a temporary table are part of what it holds
                let written = ctx.temp_writes(&text);
                let reads = ctx.temp_reads(&text);
                for name in written {
                    if let Some(temp) = ctx.temps.get_mut(&name) {
                        temp.texts.push(text.clone());
                        temp.reads
                            .extend(reads.iter().filter(|r| **r != name).cloned());
                    }
                }
                entries.push(Entry::Unnamed(sql));
            }
        }
    }
}
