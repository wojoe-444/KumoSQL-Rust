//! A tagged script executor: the execution oracle for column lineage.
//!
//! It runs a BigQuery script concretely over small in-memory tables whose every cell carries
//! *tags*: the original sources its value was computed from (`d`, direct) and the values that
//! decided it (`i`, indirect: filters, join keys, chosen branches, control flow). Source cells
//! start tagged with their own column (`p.ds.t.c`), source rows with `rows(p.ds.t)`, literals
//! with `constant(<sql>)`. After the script completes, the tags that reached each column of each
//! table are what a lineage engine must claim (no tag outside its claim) and, over many
//! datasets, everything it claims must be reached by some dataset.
//!
//! The tag rules are the lineage specification shared with `kumosql-lineage`:
//!
//! * operators and functions: all arguments direct;
//! * `CASE`, `IF`, `COALESCE`, `IFNULL`: the chosen argument direct; the conditions tested (and
//!   arguments found NULL) indirect;
//! * aggregates: arguments direct, grouping keys indirect, `COUNT(*)` reads the rows;
//! * scalar subquery: the value of its row, with the row's conditions indirect;
//! * filters (`WHERE`, `ON`, `HAVING`) are row conditions, added to every cell when rows are
//!   written to a table;
//! * writes add the enclosing control conditions (`IF`, `WHILE`, `REPEAT` conditions, `FOR`
//!   rows, the text of `EXECUTE IMMEDIATE`);
//! * `UPDATE` / `MERGE` values kept because a row was not updated get the conditions that
//!   decided so; rows kept by `DELETE` get its condition as a row condition.
//!
//! The executor covers the SQL the lineage generators produce; anything else is
//! [`OracleError::Unsupported`], never a guess.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_sql::ast::*;
use kumosql_sql::printer::expr_to_sql;

pub type Tags = BTreeSet<String>;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum V {
    Null,
    Int(i64),
    Str(String),
    Bool(bool),
}

impl V {
    fn truthy(&self) -> bool {
        matches!(self, V::Bool(true))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cell {
    pub v: V,
    pub d: Tags,
    pub i: Tags,
}

impl Cell {
    pub fn plain(v: V) -> Cell {
        Cell {
            v,
            d: Tags::new(),
            i: Tags::new(),
        }
    }

    fn all(&self) -> Tags {
        self.d.union(&self.i).cloned().collect()
    }

    fn add_i(&mut self, t: &Tags) {
        self.i.extend(t.iter().cloned());
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub cells: Vec<Cell>,
    pub rd: Tags,
    pub ri: Tags,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OTable {
    pub cols: Vec<String>,
    pub defaults: Vec<Option<Expr>>,
    pub rows: Vec<Row>,
}

impl OTable {
    fn col(&self, name: &str) -> Option<usize> {
        self.cols.iter().position(|c| c.eq_ignore_ascii_case(name))
    }
}

/// A source table's data: column names and rows of values; tagged when loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceTable {
    pub key: String,
    pub cols: Vec<String>,
    pub rows: Vec<Vec<V>>,
}

impl SourceTable {
    fn tagged(&self) -> OTable {
        let key = self.key.to_lowercase();
        OTable {
            cols: self.cols.clone(),
            defaults: self.cols.iter().map(|_| None).collect(),
            rows: self
                .rows
                .iter()
                .map(|r| Row {
                    cells: r
                        .iter()
                        .zip(&self.cols)
                        .map(|(v, c)| Cell {
                            v: v.clone(),
                            d: Tags::from([format!("{key}.{}", c.to_lowercase())]),
                            i: Tags::new(),
                        })
                        .collect(),
                    rd: Tags::from([format!("rows({key})")]),
                    ri: Tags::new(),
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OracleError {
    /// SQL outside what the executor runs.
    Unsupported(String),
}

/// What reached one column at the end: direct and indirect tags.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Reached {
    pub d: Tags,
    pub i: Tags,
}

/// The result of one run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The script completed: what reached each column of each table that exists at the end
    /// (`table key` -> column -> tags).
    Completed(BTreeMap<String, BTreeMap<String, Reached>>),
    /// An error no handler caught: the job fails.
    Failed(String),
}

#[derive(Clone)]
struct Proc {
    params: Vec<(String, ParamMode)>,
    body: Vec<Statement>,
}

#[derive(Clone)]
struct St {
    tables: BTreeMap<String, OTable>,
    vars: Vec<BTreeMap<String, Cell>>,
    procs: BTreeMap<String, Proc>,
    funcs: BTreeMap<String, (Vec<String>, Expr)>,
    pc: Tags,
    tx: Option<BTreeMap<String, OTable>>,
}

enum Ctl {
    Normal,
    Break(Option<String>),
    Continue(Option<String>),
    Return,
}

type E<T> = Result<T, Stop>;

#[derive(Debug)]
enum Stop {
    /// A runtime error (catchable).
    Err(String),
    Unsupported(String),
}

fn unsupported<T>(what: impl Into<String>) -> E<T> {
    Err(Stop::Unsupported(what.into()))
}

fn err<T>(what: impl Into<String>) -> E<T> {
    Err(Stop::Err(what.into()))
}

/// Run `sql` with default project `project` and dataset `dataset` over `sources`.
pub fn run(
    sql: &str,
    project: &str,
    dataset: &str,
    sources: &[SourceTable],
) -> Result<Outcome, OracleError> {
    let stmts =
        kumosql_sql::parse_statements(sql).map_err(|e| OracleError::Unsupported(e.to_string()))?;
    let mut ex = Exec {
        project: project.to_lowercase(),
        dataset: dataset.to_lowercase(),
        steps: 0,
    };
    let mut st = St {
        tables: sources
            .iter()
            .map(|s| (s.key.to_lowercase(), s.tagged()))
            .collect(),
        vars: vec![BTreeMap::new()],
        procs: BTreeMap::new(),
        funcs: BTreeMap::new(),
        pc: Tags::new(),
        tx: None,
    };
    let initial: BTreeSet<String> = st.tables.keys().cloned().collect();
    match ex.block(&stmts, &mut st) {
        Ok(Ctl::Return) | Ok(Ctl::Normal) => {}
        Ok(_) => return Err(OracleError::Unsupported("BREAK outside a loop".into())),
        Err(Stop::Err(m)) => return Ok(Outcome::Failed(m)),
        Err(Stop::Unsupported(m)) => return Err(OracleError::Unsupported(m)),
    }
    if let Some(snapshot) = st.tx.take() {
        st.tables = snapshot;
    }
    let mut out = BTreeMap::new();
    for (key, t) in &st.tables {
        if initial.contains(key) && sources.iter().any(|s| s.key.eq_ignore_ascii_case(key)) {
            // a source table the script left alone is not reported unless it wrote it
            let src = sources
                .iter()
                .find(|s| s.key.eq_ignore_ascii_case(key))
                .unwrap();
            if src.tagged() == *t {
                continue;
            }
        }
        let mut cols = BTreeMap::new();
        for (k, c) in t.cols.iter().enumerate() {
            let mut r = Reached::default();
            for row in &t.rows {
                r.d.extend(row.cells[k].d.iter().cloned());
                r.i.extend(row.cells[k].i.iter().cloned());
                r.i.extend(row.ri.iter().cloned());
            }
            cols.insert(c.to_lowercase(), r);
        }
        out.insert(key.clone(), cols);
    }
    Ok(Outcome::Completed(out))
}

/// One relation row during query evaluation.
#[derive(Debug, Clone)]
struct QRow {
    cells: Vec<Cell>,
    rd: Tags,
    ri: Tags,
}

#[derive(Debug, Clone)]
struct QCol {
    name: String,
    qual: Option<String>,
}

#[derive(Debug, Clone)]
struct Rel {
    cols: Vec<QCol>,
    rows: Vec<QRow>,
}

/// Name scopes: row frames, innermost last.
#[derive(Clone, Default)]
struct Env<'a> {
    frames: Vec<(&'a [QCol], QRow)>,
    locals: Vec<(String, Cell)>,
    /// Inside an aggregate's group: the rows and grouping key tags.
    group: Option<(&'a [QCol], Vec<QRow>, Tags)>,
}

struct Exec {
    project: String,
    dataset: String,
    steps: u64,
}

impl Exec {
    fn tick(&mut self) -> E<()> {
        self.steps += 1;
        if self.steps > 2_000_000 {
            return unsupported("runs too long");
        }
        Ok(())
    }

    fn key(&self, name: &ObjectName, st: &St) -> String {
        let parts: Vec<String> = name.parts().iter().map(|p| p.to_lowercase()).collect();
        match parts.len() {
            1 => {
                let temp = format!("_session.{}", parts[0]);
                if st.tables.contains_key(&temp) {
                    temp
                } else {
                    format!("{}.{}.{}", self.project, self.dataset, parts[0])
                }
            }
            2 if parts[0] == "_session" => format!("_session.{}", parts[1]),
            2 => format!("{}.{}.{}", self.project, parts[0], parts[1]),
            _ => parts.join("."),
        }
    }

    fn create_key(&self, name: &ObjectName, temp: bool) -> String {
        let parts: Vec<String> = name.parts().iter().map(|p| p.to_lowercase()).collect();
        if temp {
            return format!("_session.{}", parts.last().cloned().unwrap_or_default());
        }
        match parts.len() {
            1 => format!("{}.{}.{}", self.project, self.dataset, parts[0]),
            2 if parts[0] == "_session" => format!("_session.{}", parts[1]),
            2 => format!("{}.{}.{}", self.project, parts[0], parts[1]),
            _ => parts.join("."),
        }
    }

    // ------------------------------------------------------------------ statements

    fn block(&mut self, stmts: &[Statement], st: &mut St) -> E<Ctl> {
        for s in stmts {
            self.tick()?;
            match self.stmt(s, st)? {
                Ctl::Normal => {}
                other => return Ok(other),
            }
        }
        Ok(Ctl::Normal)
    }

    /// Run a statement atomically: on error the state is as before it.
    fn stmt(&mut self, s: &Statement, st: &mut St) -> E<Ctl> {
        match s {
            Statement::BeginEnd {
                label,
                body,
                exception,
            } => {
                let before = st.clone();
                st.vars.push(BTreeMap::new());
                let r = self.block(body, st);
                let depth = before.vars.len();
                match r {
                    Ok(Ctl::Break(Some(l)))
                        if label
                            .as_ref()
                            .is_some_and(|x| x.value.eq_ignore_ascii_case(&l)) =>
                    {
                        st.vars.truncate(depth);
                        Ok(Ctl::Normal)
                    }
                    Ok(c) => {
                        st.vars.truncate(depth);
                        Ok(c)
                    }
                    Err(Stop::Err(m)) => match exception {
                        Some(handler) => {
                            // the handler sees the state the failing statement left (it
                            // changed nothing)
                            st.vars.truncate(depth + 1);
                            let _ = m;
                            let r = self.block(handler, st);
                            st.vars.truncate(depth);
                            r
                        }
                        None => Err(Stop::Err(m)),
                    },
                    Err(e) => Err(e),
                }
            }
            Statement::If {
                branches,
                else_branch,
            } => self.if_stmt(None, branches, else_branch.as_deref(), st),
            Statement::Case {
                operand,
                branches,
                else_branch,
            } => self.if_stmt(operand.as_ref(), branches, else_branch.as_deref(), st),
            Statement::While {
                label,
                condition,
                body,
            } => {
                let entry = st.pc.clone();
                let mut acc = Tags::new();
                loop {
                    self.tick()?;
                    let c = self.eval(condition, &Env::default(), st)?;
                    acc.extend(c.all());
                    if !c.v.truthy() {
                        break;
                    }
                    st.pc = entry.union(&acc).cloned().collect();
                    match self.block(body, st)? {
                        Ctl::Normal => {}
                        Ctl::Break(l) if label_matches(&l, label) => break,
                        Ctl::Continue(l) if label_matches(&l, label) => {}
                        other => {
                            st.pc = entry;
                            return Ok(other);
                        }
                    }
                }
                st.pc = entry;
                Ok(Ctl::Normal)
            }
            Statement::Loop { label, body } => {
                let entry = st.pc.clone();
                loop {
                    self.tick()?;
                    match self.block(body, st)? {
                        Ctl::Normal => {}
                        Ctl::Break(l) if label_matches(&l, label) => break,
                        Ctl::Continue(l) if label_matches(&l, label) => {}
                        other => {
                            st.pc = entry;
                            return Ok(other);
                        }
                    }
                }
                st.pc = entry;
                Ok(Ctl::Normal)
            }
            Statement::Repeat { label, body, until } => {
                let entry = st.pc.clone();
                let mut acc = Tags::new();
                loop {
                    self.tick()?;
                    st.pc = entry.union(&acc).cloned().collect();
                    match self.block(body, st)? {
                        Ctl::Normal => {}
                        Ctl::Break(l) if label_matches(&l, label) => break,
                        Ctl::Continue(l) if label_matches(&l, label) => {}
                        other => {
                            st.pc = entry;
                            return Ok(other);
                        }
                    }
                    let c = self.eval(until, &Env::default(), st)?;
                    acc.extend(c.all());
                    if c.v.truthy() {
                        break;
                    }
                }
                st.pc = entry;
                Ok(Ctl::Normal)
            }
            Statement::ForIn {
                label,
                variable,
                query,
                body,
            } => {
                let rel = self.query(query, &Env::default(), st)?;
                let entry = st.pc.clone();
                let mut acc = Tags::new();
                for row in &rel.rows {
                    acc.extend(row.rd.iter().cloned());
                    acc.extend(row.ri.iter().cloned());
                    st.pc = entry.union(&acc).cloned().collect();
                    let mut fields = Cell::plain(V::Null);
                    let mut parts = Vec::new();
                    for (c, cell) in rel.cols.iter().zip(&row.cells) {
                        let mut cell = cell.clone();
                        cell.add_i(&row.ri);
                        fields.d.extend(cell.d.iter().cloned());
                        fields.i.extend(cell.i.iter().cloned());
                        parts.push((c.name.to_lowercase(), cell));
                    }
                    st.vars.push(BTreeMap::new());
                    let depth = st.vars.len();
                    st.vars[depth - 1].insert(variable.value.to_lowercase(), fields);
                    for (n, c) in parts {
                        st.vars[depth - 1]
                            .insert(format!("{}.{n}", variable.value.to_lowercase()), c);
                    }
                    let r = self.block(body, st);
                    st.vars.truncate(depth - 1);
                    match r? {
                        Ctl::Normal => {}
                        Ctl::Break(l) if label_matches(&l, label) => break,
                        Ctl::Continue(l) if label_matches(&l, label) => {}
                        other => {
                            st.pc = entry;
                            return Ok(other);
                        }
                    }
                }
                st.pc = entry;
                Ok(Ctl::Normal)
            }
            Statement::Control { kind, label } => {
                let l = label.as_ref().map(|x| x.value.to_lowercase());
                Ok(match kind {
                    ControlKind::Break | ControlKind::Leave => Ctl::Break(l),
                    ControlKind::Continue | ControlKind::Iterate => Ctl::Continue(l),
                })
            }
            Statement::Return => Ok(Ctl::Return),
            Statement::Raise { .. } => err("RAISE"),
            Statement::Call { procedure, args } => {
                let key = self.routine_key(procedure);
                let Some(p) = st.procs.get(&key).cloned() else {
                    return unsupported(format!("procedure {key}"));
                };
                let mut scope = BTreeMap::new();
                for (k, (name, mode)) in p.params.iter().enumerate() {
                    let v = match (args.get(k), mode) {
                        (Some(a), ParamMode::In | ParamMode::InOut) => {
                            self.eval(a, &Env::default(), st)?
                        }
                        _ => Cell {
                            v: V::Null,
                            d: Tags::from(["constant(NULL)".to_string()]),
                            i: Tags::new(),
                        },
                    };
                    scope.insert(name.to_lowercase(), v);
                }
                let saved = std::mem::replace(&mut st.vars, vec![scope]);
                let r = self.block(&p.body, st);
                let callee = std::mem::replace(&mut st.vars, saved);
                match r {
                    Ok(Ctl::Normal) | Ok(Ctl::Return) => {}
                    Ok(_) => return unsupported("BREAK out of a procedure"),
                    Err(e) => return Err(e),
                }
                for (k, (name, mode)) in p.params.iter().enumerate() {
                    if *mode == ParamMode::In {
                        continue;
                    }
                    if let (Some(Expr::Identifier(var)), Some(v)) =
                        (args.get(k), callee[0].get(&name.to_lowercase()))
                    {
                        let mut v = v.clone();
                        v.add_i(&st.pc.clone());
                        self.set_var(st, &var.value, v)?;
                    }
                }
                Ok(Ctl::Normal)
            }
            Statement::ExecuteImmediate { sql, into, using } => {
                if !into.is_empty() || !using.is_empty() {
                    return unsupported("EXECUTE IMMEDIATE INTO/USING");
                }
                let text = self.eval(sql, &Env::default(), st)?;
                let V::Str(code) = &text.v else {
                    return err("EXECUTE IMMEDIATE of NULL");
                };
                let stmts = kumosql_sql::parse_statements(code)
                    .map_err(|e| Stop::Unsupported(e.to_string()))?;
                let entry = st.pc.clone();
                st.pc.extend(text.all());
                let r = self.block(&stmts, st);
                st.pc = entry;
                r
            }
            _ => {
                // simple statements are atomic
                let mut next = st.clone();
                self.simple(s, &mut next)?;
                *st = next;
                Ok(Ctl::Normal)
            }
        }
    }

    fn routine_key(&self, name: &ObjectName) -> String {
        let parts: Vec<String> = name.parts().iter().map(|p| p.to_lowercase()).collect();
        match parts.len() {
            1 => parts[0].clone(),
            2 => format!("{}.{}.{}", self.project, parts[0], parts[1]),
            _ => parts.join("."),
        }
    }

    fn if_stmt(
        &mut self,
        operand: Option<&Expr>,
        branches: &[ConditionalBlock],
        else_branch: Option<&[Statement]>,
        st: &mut St,
    ) -> E<Ctl> {
        let entry = st.pc.clone();
        let mut tested = Tags::new();
        let op = match operand {
            Some(o) => Some(self.eval(o, &Env::default(), st)?),
            None => None,
        };
        let mut taken: Option<&[Statement]> = None;
        for b in branches {
            let c = self.eval(&b.condition, &Env::default(), st)?;
            let truth = match &op {
                Some(o) => {
                    tested.extend(o.all());
                    o.v != V::Null && c.v != V::Null && o.v == c.v
                }
                None => c.v.truthy(),
            };
            tested.extend(c.all());
            if truth {
                taken = Some(&b.body);
                break;
            }
        }
        let jumps = branches.iter().any(|b| may_jump(&b.body)) || else_branch.is_some_and(may_jump);
        let body = match taken {
            Some(b) => Some(b),
            None => match else_branch {
                Some(e) => Some(e),
                None if operand.is_some() || branches.is_empty() => {
                    if operand.is_some() {
                        return err("CASE with no branch taken");
                    }
                    None
                }
                None => None,
            },
        };
        st.pc = entry.union(&tested).cloned().collect();
        let r = match body {
            Some(b) => self.block(b, st)?,
            None => Ctl::Normal,
        };
        st.pc = if jumps {
            entry.union(&tested).cloned().collect()
        } else {
            entry
        };
        Ok(r)
    }

    fn set_var(&self, st: &mut St, name: &str, v: Cell) -> E<()> {
        let key = name.to_lowercase();
        for scope in st.vars.iter_mut().rev() {
            if let Some(slot) = scope.get_mut(&key) {
                *slot = v;
                return Ok(());
            }
        }
        unsupported(format!("undeclared variable {name}"))
    }

    fn table<'s>(&self, st: &'s St, key: &str) -> E<&'s OTable> {
        st.tables
            .get(key)
            .ok_or_else(|| Stop::Err(format!("table {key} not found")))
    }

    fn default_cell(&mut self, t: &OTable, k: usize, st: &St) -> E<Cell> {
        match &t.defaults[k] {
            Some(e) => {
                let e = e.clone();
                self.eval(&e, &Env::default(), st)
            }
            None => Ok(Cell {
                v: V::Null,
                d: Tags::from(["constant(NULL)".to_string()]),
                i: Tags::new(),
            }),
        }
    }

    fn simple(&mut self, s: &Statement, st: &mut St) -> E<()> {
        let pc = st.pc.clone();
        match s {
            Statement::Query(q) => {
                self.query(q, &Env::default(), st)?;
            }
            Statement::Declare { names, default, .. } => {
                let mut v = match default {
                    Some(e) => self.eval(e, &Env::default(), st)?,
                    None => Cell {
                        v: V::Null,
                        d: Tags::from(["constant(NULL)".to_string()]),
                        i: Tags::new(),
                    },
                };
                v.add_i(&pc);
                for n in names {
                    st.vars
                        .last_mut()
                        .unwrap()
                        .insert(n.value.to_lowercase(), v.clone());
                }
            }
            Statement::Set { targets, value } => {
                if targets.len() != 1 {
                    return unsupported("SET of several variables");
                }
                let mut v = self.eval(value, &Env::default(), st)?;
                v.add_i(&pc);
                match &targets[0] {
                    Expr::Identifier(id) => self.set_var(st, &id.value, v)?,
                    _ => return unsupported("SET target"),
                }
            }
            Statement::CreateProcedure(p) => {
                let key = self.routine_key(&p.name);
                st.procs.insert(
                    key,
                    Proc {
                        params: p
                            .params
                            .iter()
                            .map(|x| (x.name.value.clone(), x.mode.unwrap_or(ParamMode::In)))
                            .collect(),
                        body: p.body.clone(),
                    },
                );
            }
            Statement::CreateFunction(f) => match &f.body {
                FunctionBody::Expr(e) => {
                    let parts = f.name.parts();
                    st.funcs.insert(
                        parts.last().unwrap().to_lowercase(),
                        (
                            f.params
                                .iter()
                                .map(|p| p.name.value.to_lowercase())
                                .collect(),
                            e.clone(),
                        ),
                    );
                }
                _ => return unsupported("non-SQL function"),
            },
            Statement::Transaction(k) => match k {
                TransactionKind::Begin => {
                    if st.tx.is_some() {
                        return err("nested transaction");
                    }
                    st.tx = Some(st.tables.clone());
                }
                TransactionKind::Commit => {
                    if st.tx.take().is_none() {
                        return err("no transaction");
                    }
                }
                TransactionKind::Rollback => match st.tx.take() {
                    Some(t) => st.tables = t,
                    None => return err("no transaction"),
                },
            },
            Statement::Assert { condition, .. } => {
                let c = self.eval(condition, &Env::default(), st)?;
                if !c.v.truthy() {
                    return err("assertion failed");
                }
            }
            Statement::CreateTable(ct) => {
                let key = self.create_key(&ct.name, ct.temporary);
                let exists = st.tables.contains_key(&key);
                if exists && ct.if_not_exists && !ct.or_replace {
                    return Ok(());
                }
                if exists && !ct.or_replace {
                    return err(format!("{key} exists"));
                }
                let t = if let Some(q) = &ct.query {
                    let rel = self.query(q, &Env::default(), st)?;
                    let cols: Vec<String> = if ct.columns.is_empty() {
                        rel.cols.iter().map(|c| c.name.clone()).collect()
                    } else {
                        ct.columns.iter().map(|c| c.name.value.clone()).collect()
                    };
                    let defaults = if ct.columns.is_empty() {
                        cols.iter().map(|_| None).collect()
                    } else {
                        ct.columns.iter().map(|c| c.default.clone()).collect()
                    };
                    let rows = rel.rows.iter().map(|r| materialize(r, &pc)).collect();
                    OTable {
                        cols,
                        defaults,
                        rows,
                    }
                } else if let Some(copy) = &ct.copy {
                    let src = self.key(&copy.source, st);
                    let s = self.table(st, &src)?.clone();
                    match copy.kind {
                        CopyKind::Like => OTable {
                            cols: s.cols.clone(),
                            defaults: s.defaults.clone(),
                            rows: Vec::new(),
                        },
                        _ => OTable {
                            cols: s.cols.clone(),
                            defaults: s.defaults.clone(),
                            rows: s
                                .rows
                                .iter()
                                .map(|r| {
                                    materialize(
                                        &QRow {
                                            cells: r.cells.clone(),
                                            rd: r.rd.clone(),
                                            ri: r.ri.clone(),
                                        },
                                        &pc,
                                    )
                                })
                                .collect(),
                        },
                    }
                } else {
                    OTable {
                        cols: ct.columns.iter().map(|c| c.name.value.clone()).collect(),
                        defaults: ct.columns.iter().map(|c| c.default.clone()).collect(),
                        rows: Vec::new(),
                    }
                };
                st.tables.insert(key, t);
            }
            Statement::Insert(ins) => {
                let key = self.key(&ins.table, st);
                let t = self.table(st, &key)?.clone();
                let targets: Vec<usize> = if ins.columns.is_empty() {
                    (0..t.cols.len()).collect()
                } else {
                    ins.columns
                        .iter()
                        .map(|c| {
                            t.col(&c.value)
                                .ok_or_else(|| Stop::Err(format!("no column {}", c.value)))
                        })
                        .collect::<E<_>>()?
                };
                let rows: Vec<QRow> = match &ins.source {
                    InsertSource::Query(q) => self.query(q, &Env::default(), st)?.rows,
                    InsertSource::Values(vs) => {
                        let mut out = Vec::new();
                        for r in vs {
                            let mut cells = Vec::new();
                            for (e, &k) in r.iter().zip(&targets) {
                                cells.push(match e {
                                    Expr::Default => self.default_cell(&t, k, st)?,
                                    _ => self.eval(e, &Env::default(), st)?,
                                });
                            }
                            out.push(QRow {
                                cells,
                                rd: Tags::from(["constant(ROW)".to_string()]),
                                ri: Tags::new(),
                            });
                        }
                        out
                    }
                };
                let mut t2 = t.clone();
                for r in rows {
                    if r.cells.len() != targets.len() {
                        return err("wrong number of values");
                    }
                    let mut cells = Vec::new();
                    for k in 0..t.cols.len() {
                        let mut c = match targets.iter().position(|&x| x == k) {
                            Some(p) => r.cells[p].clone(),
                            None => self.default_cell(&t, k, st)?,
                        };
                        c.add_i(&r.ri);
                        c.add_i(&pc);
                        cells.push(c);
                    }
                    t2.rows.push(Row {
                        cells,
                        rd: r.rd.clone(),
                        ri: r.ri.union(&pc).cloned().collect(),
                    });
                }
                st.tables.insert(key, t2);
            }
            Statement::Update(u) => {
                let key = self.key(&u.table, st);
                let t = self.table(st, &key)?.clone();
                let alias = u
                    .alias
                    .as_ref()
                    .map(|a| a.value.to_lowercase())
                    .unwrap_or_else(|| u.table.parts().last().unwrap().to_lowercase());
                let tcols: Vec<QCol> = t
                    .cols
                    .iter()
                    .map(|c| QCol {
                        name: c.clone(),
                        qual: Some(alias.clone()),
                    })
                    .collect();
                let from = if u.from.is_empty() {
                    None
                } else {
                    Some(self.from(&u.from, &Env::default(), st)?)
                };
                let targets: Vec<usize> = u
                    .assignments
                    .iter()
                    .map(|a| {
                        if a.target.len() != 1 {
                            return unsupported("field assignment");
                        }
                        t.col(&a.target[0].value)
                            .ok_or_else(|| Stop::Err("no column".into()))
                    })
                    .collect::<E<_>>()?;
                let mut t2 = t.clone();
                for (ri, row) in t.rows.iter().enumerate() {
                    let trow = QRow {
                        cells: row.cells.clone(),
                        rd: Tags::new(),
                        ri: Tags::new(),
                    };
                    let mut decided = Tags::new();
                    let mut matched: Vec<(Env, Tags)> = Vec::new();
                    let candidates: Vec<(QRow, Option<&Rel>)> = match &from {
                        None => vec![(trow.clone(), None)],
                        Some(f) => f.rows.iter().map(|fr| (fr.clone(), Some(f))).collect(),
                    };
                    for (cand, f) in &candidates {
                        let mut env = Env::default();
                        env.frames.push((&tcols, trow.clone()));
                        let rowcond = match f {
                            Some(f) => {
                                env.frames.push((&f.cols, cand.clone()));
                                cand.ri.clone()
                            }
                            None => Tags::new(),
                        };
                        let (ok, tags) = match &u.selection {
                            Some(w) => {
                                let c = self.eval(w, &env, st)?;
                                (c.v.truthy(), c.all())
                            }
                            None => (true, Tags::new()),
                        };
                        decided.extend(tags.iter().cloned());
                        decided.extend(rowcond.iter().cloned());
                        if ok {
                            let mut cond = tags;
                            cond.extend(rowcond);
                            matched.push((env, cond));
                        }
                    }
                    if matched.len() > 1 {
                        return err("UPDATE matched a row several times");
                    }
                    if let Some((env, cond)) = matched.pop() {
                        let mut new_cells = Vec::new();
                        for (a, &k) in u.assignments.iter().zip(&targets) {
                            let mut v = match &a.value {
                                Expr::Default => self.default_cell(&t, k, st)?,
                                e => self.eval(e, &env, st)?,
                            };
                            v.add_i(&cond);
                            v.add_i(&pc);
                            new_cells.push((k, v));
                        }
                        for (k, v) in new_cells {
                            t2.rows[ri].cells[k] = v;
                        }
                    } else {
                        for &k in &targets {
                            t2.rows[ri].cells[k].add_i(&decided);
                        }
                    }
                }
                st.tables.insert(key, t2);
            }
            Statement::Delete(d) => {
                let key = self.key(&d.table, st);
                let t = self.table(st, &key)?.clone();
                let alias = d
                    .alias
                    .as_ref()
                    .map(|a| a.value.to_lowercase())
                    .unwrap_or_else(|| d.table.parts().last().unwrap().to_lowercase());
                let tcols: Vec<QCol> = t
                    .cols
                    .iter()
                    .map(|c| QCol {
                        name: c.clone(),
                        qual: Some(alias.clone()),
                    })
                    .collect();
                let mut kept = Vec::new();
                for row in &t.rows {
                    let (del, tags) = match &d.selection {
                        Some(w) => {
                            let mut env = Env::default();
                            env.frames.push((
                                &tcols,
                                QRow {
                                    cells: row.cells.clone(),
                                    rd: Tags::new(),
                                    ri: Tags::new(),
                                },
                            ));
                            let c = self.eval(w, &env, st)?;
                            (c.v.truthy(), c.all())
                        }
                        None => (true, Tags::new()),
                    };
                    if !del {
                        let mut r = row.clone();
                        if d.selection.is_some() {
                            r.ri.extend(tags);
                        }
                        kept.push(r);
                    }
                }
                let mut t2 = t;
                t2.rows = kept;
                st.tables.insert(key, t2);
            }
            Statement::Truncate { name } => {
                let key = self.key(name, st);
                let mut t = self.table(st, &key)?.clone();
                t.rows.clear();
                st.tables.insert(key, t);
            }
            Statement::Drop(d) => {
                let key = self.key(&d.name, st);
                match d.object_type {
                    ObjectType::Table | ObjectType::View | ObjectType::MaterializedView => {
                        if st.tables.remove(&key).is_none() && !d.if_exists {
                            return err(format!("{key} does not exist"));
                        }
                    }
                    ObjectType::Procedure => {
                        st.procs.remove(&self.routine_key(&d.name));
                    }
                    _ => return unsupported("DROP of this kind"),
                }
            }
            Statement::AlterTable(a) => {
                let key = self.key(&a.name, st);
                let Some(mut t) = st.tables.get(&key).cloned() else {
                    if a.if_exists {
                        return Ok(());
                    }
                    return err("no table");
                };
                let mut new_key = key.clone();
                for action in &a.actions {
                    match action {
                        AlterAction::AddColumn {
                            if_not_exists,
                            column,
                        } => {
                            if t.col(&column.name.value).is_some() {
                                if *if_not_exists {
                                    continue;
                                }
                                return err("column exists");
                            }
                            t.cols.push(column.name.value.clone());
                            t.defaults.push(column.default.clone());
                            for r in t.rows.iter_mut() {
                                r.cells.push(Cell {
                                    v: V::Null,
                                    d: Tags::from(["constant(NULL)".to_string()]),
                                    i: Tags::new(),
                                });
                            }
                        }
                        AlterAction::DropColumn { if_exists, name } => {
                            let Some(k) = t.col(&name.value) else {
                                if *if_exists {
                                    continue;
                                }
                                return err("no column");
                            };
                            t.cols.remove(k);
                            t.defaults.remove(k);
                            for r in t.rows.iter_mut() {
                                r.cells.remove(k);
                            }
                        }
                        AlterAction::RenameColumn { from, to, .. } => {
                            let Some(k) = t.col(&from.value) else {
                                return err("no column");
                            };
                            t.cols[k] = to.value.clone();
                        }
                        AlterAction::RenameTo(n) => {
                            let parts: Vec<&str> = key.split('.').collect();
                            new_key = format!(
                                "{}.{}",
                                parts[..parts.len() - 1].join("."),
                                n.parts().last().unwrap().to_lowercase()
                            );
                        }
                        AlterAction::AlterColumn { name, action, .. } => {
                            let Some(k) = t.col(&name.value) else {
                                return err("no column");
                            };
                            match action {
                                AlterColumnAction::SetDefault(e) => t.defaults[k] = Some(e.clone()),
                                AlterColumnAction::DropDefault => t.defaults[k] = None,
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }
                st.tables.remove(&key);
                st.tables.insert(new_key, t);
            }
            Statement::Merge(m) => self.merge(m, st)?,
            other => return unsupported(format!("statement {other:?}")),
        }
        Ok(())
    }

    fn merge(&mut self, m: &Merge, st: &mut St) -> E<()> {
        let pc = st.pc.clone();
        let key = self.key(&m.target, st);
        let t = self.table(st, &key)?.clone();
        let alias = m
            .target_alias
            .as_ref()
            .map(|a| a.value.to_lowercase())
            .unwrap_or_else(|| m.target.parts().last().unwrap().to_lowercase());
        let tcols: Vec<QCol> = t
            .cols
            .iter()
            .map(|c| QCol {
                name: c.clone(),
                qual: Some(alias.clone()),
            })
            .collect();
        let src = self.factor(&m.source, &Env::default(), st)?;
        let trow = |r: &Row| QRow {
            cells: r.cells.clone(),
            rd: Tags::new(),
            ri: Tags::new(),
        };
        // ON for every pair
        let mut on: Vec<Vec<Cell>> = Vec::new();
        for r in &t.rows {
            let mut per = Vec::new();
            for s in &src.rows {
                let mut env = Env::default();
                env.frames.push((&tcols, trow(r)));
                env.frames.push((&src.cols, s.clone()));
                per.push(self.eval(&m.on, &env, st)?);
            }
            on.push(per);
        }
        let mut new_rows: Vec<Row> = Vec::new();
        let updated_cols: BTreeSet<usize> = m
            .clauses
            .iter()
            .filter_map(|c| match &c.action {
                MergeAction::Update(a) => Some(a),
                _ => None,
            })
            .flatten()
            .filter_map(|a| t.col(&a.target[0].value))
            .collect();
        let has_delete = m
            .clauses
            .iter()
            .any(|c| matches!(c.action, MergeAction::Delete));
        for (ti, r) in t.rows.iter().enumerate() {
            let matches: Vec<usize> = (0..src.rows.len())
                .filter(|&si| on[ti][si].v.truthy())
                .collect();
            let mut decided = Tags::new();
            for (si, s) in src.rows.iter().enumerate() {
                decided.extend(on[ti][si].all());
                decided.extend(s.ri.iter().cloned());
            }
            let mut row = r.clone();
            let mut changed: BTreeSet<usize> = BTreeSet::new();
            let mut deleted = false;
            let mut clause_tags = Tags::new();
            if matches.len() > 1 && m.clauses.iter().any(|c| c.kind == MergeMatch::Matched) {
                return err("MERGE matched a target row several times");
            }
            let (kind, si) = match matches.first() {
                Some(&si) => (MergeMatch::Matched, Some(si)),
                None => (MergeMatch::NotMatchedBySource, None),
            };
            let mut env = Env::default();
            env.frames.push((&tcols, trow(r)));
            if let Some(si) = si {
                env.frames.push((&src.cols, src.rows[si].clone()));
            }
            let mut prev = Tags::new();
            for c in &m.clauses {
                if c.kind != kind {
                    continue;
                }
                let (ok, ctags) = match &c.condition {
                    Some(x) => {
                        let v = self.eval(x, &env, st)?;
                        (v.v.truthy(), v.all())
                    }
                    None => (true, Tags::new()),
                };
                if matches!(c.action, MergeAction::Delete) {
                    // a DELETE clause tested: what decided the row stays
                    clause_tags.extend(prev.iter().cloned());
                    clause_tags.extend(ctags.iter().cloned());
                }
                if !ok {
                    prev.extend(ctags);
                    continue;
                }
                let mut cond = prev.clone();
                cond.extend(ctags);
                match si {
                    Some(si) => {
                        cond.extend(on[ti][si].all());
                        cond.extend(src.rows[si].ri.iter().cloned());
                    }
                    None => cond.extend(decided.iter().cloned()),
                }
                match &c.action {
                    MergeAction::Update(assign) => {
                        let mut vals = Vec::new();
                        for a in assign {
                            let k = t
                                .col(&a.target[0].value)
                                .ok_or_else(|| Stop::Err("no column".into()))?;
                            let mut v = match &a.value {
                                Expr::Default => self.default_cell(&t, k, st)?,
                                x => self.eval(x, &env, st)?,
                            };
                            v.add_i(&cond);
                            v.add_i(&pc);
                            vals.push((k, v));
                        }
                        for (k, v) in vals {
                            row.cells[k] = v;
                            changed.insert(k);
                        }
                    }
                    MergeAction::Delete => deleted = true,
                    MergeAction::Insert { .. } => return unsupported("INSERT in a matched clause"),
                }
                break;
            }
            if deleted {
                continue;
            }
            for &k in &updated_cols {
                if !changed.contains(&k) {
                    row.cells[k].add_i(&decided);
                }
            }
            if has_delete {
                row.ri.extend(decided.iter().cloned());
                row.ri.extend(clause_tags.iter().cloned());
            }
            new_rows.push(row);
        }
        // source rows no target row matches
        for (si, s) in src.rows.iter().enumerate() {
            if (0..t.rows.len()).any(|ti| on[ti][si].v.truthy()) {
                continue;
            }
            let mut decided = s.ri.clone();
            for (per, row) in on.iter().zip(&t.rows) {
                decided.extend(per[si].all());
                decided.extend(row.ri.iter().cloned());
            }
            let mut env = Env::default();
            env.frames.push((&src.cols, s.clone()));
            let mut prev = Tags::new();
            for c in &m.clauses {
                if c.kind != MergeMatch::NotMatchedByTarget {
                    continue;
                }
                let (ok, ctags) = match &c.condition {
                    Some(x) => {
                        let v = self.eval(x, &env, st)?;
                        (v.v.truthy(), v.all())
                    }
                    None => (true, Tags::new()),
                };
                if !ok {
                    prev.extend(ctags);
                    continue;
                }
                let mut cond = decided.clone();
                cond.extend(prev.iter().cloned());
                cond.extend(ctags);
                let MergeAction::Insert {
                    columns,
                    values,
                    row,
                } = &c.action
                else {
                    return unsupported("non-INSERT not-matched clause");
                };
                let targets: Vec<usize> = if columns.is_empty() {
                    (0..t.cols.len()).collect()
                } else {
                    columns
                        .iter()
                        .map(|c| t.col(&c.value).ok_or_else(|| Stop::Err("no column".into())))
                        .collect::<E<_>>()?
                };
                let vals: Vec<Cell> = if *row && values.is_empty() {
                    s.cells.clone()
                } else {
                    let mut out = Vec::new();
                    for (x, &k) in values.iter().zip(&targets) {
                        out.push(match x {
                            Expr::Default => self.default_cell(&t, k, st)?,
                            _ => self.eval(x, &env, st)?,
                        });
                    }
                    out
                };
                let mut cells = Vec::new();
                for k in 0..t.cols.len() {
                    let mut v = match targets.iter().position(|&x| x == k) {
                        Some(p) => vals[p].clone(),
                        None => self.default_cell(&t, k, st)?,
                    };
                    v.add_i(&cond);
                    v.add_i(&pc);
                    cells.push(v);
                }
                new_rows.push(Row {
                    cells,
                    rd: s.rd.clone(),
                    ri: cond.union(&pc).cloned().collect(),
                });
                break;
            }
        }
        let mut t2 = t;
        t2.rows = new_rows;
        st.tables.insert(key, t2);
        Ok(())
    }

    // ------------------------------------------------------------------ queries

    fn query(&mut self, q: &Query, env: &Env, st: &St) -> E<Rel> {
        if q.with.is_some() || !q.pipes.is_empty() || !q.order_by.is_empty() || q.limit.is_some() {
            return unsupported("WITH / ORDER BY / LIMIT / pipes");
        }
        self.set_expr(&q.body, env, st)
    }

    fn set_expr(&mut self, b: &SetExpr, env: &Env, st: &St) -> E<Rel> {
        match b {
            SetExpr::Select(s) => self.select(s, env, st),
            SetExpr::Query(q) => self.query(q, env, st),
            SetExpr::SetOperation {
                op: SetOperator::Union,
                quantifier: SetQuantifier::All,
                mode: None,
                corresponding: None,
                left,
                right,
            } => {
                let l = self.set_expr(left, env, st)?;
                let r = self.set_expr(right, env, st)?;
                if l.cols.len() != r.cols.len() {
                    return err("UNION column count");
                }
                let mut out = l;
                out.rows.extend(r.rows);
                Ok(out)
            }
            _ => unsupported("set operation"),
        }
    }

    fn factor(&mut self, f: &TableFactor, env: &Env, st: &St) -> E<Rel> {
        match f {
            TableFactor::Table {
                name,
                alias,
                system_time: None,
                sample: None,
            } => {
                let key = self.key(name, st);
                let t = self.table(st, &key)?;
                let q = alias
                    .as_ref()
                    .map(|a| a.value.to_lowercase())
                    .unwrap_or_else(|| name.parts().last().unwrap().to_lowercase());
                Ok(Rel {
                    cols: t
                        .cols
                        .iter()
                        .map(|c| QCol {
                            name: c.clone(),
                            qual: Some(q.clone()),
                        })
                        .collect(),
                    rows: t
                        .rows
                        .iter()
                        .map(|r| QRow {
                            cells: r.cells.clone(),
                            rd: r.rd.clone(),
                            ri: r.ri.clone(),
                        })
                        .collect(),
                })
            }
            TableFactor::Derived {
                subquery,
                alias,
                sample: None,
            } => {
                let mut r = self.query(subquery, env, st)?;
                let q = alias.as_ref().map(|a| a.value.to_lowercase());
                for c in r.cols.iter_mut() {
                    c.qual = q.clone();
                }
                Ok(r)
            }
            _ => unsupported("FROM item"),
        }
    }

    fn from(&mut self, items: &[TableWithJoins], env: &Env, st: &St) -> E<Rel> {
        let mut acc: Option<Rel> = None;
        for twj in items {
            let mut rel = self.factor(&twj.relation, env, st)?;
            for j in &twj.joins {
                let right = self.factor(&j.relation, env, st)?;
                rel = self.join(rel, right, j, env, st)?;
            }
            acc = Some(match acc {
                None => rel,
                Some(l) => cross(l, rel),
            });
        }
        acc.ok_or_else(|| Stop::Unsupported("empty FROM".into()))
    }

    fn join(&mut self, l: Rel, r: Rel, j: &Join, env: &Env, st: &St) -> E<Rel> {
        if j.natural || !matches!(j.kind, JoinKind::Inner | JoinKind::Left | JoinKind::Cross) {
            return unsupported("join kind");
        }
        let mut cols = l.cols.clone();
        cols.extend(r.cols.iter().cloned());
        let mut rows = Vec::new();
        for lr in &l.rows {
            for rr in &r.rows {
                let mut cells = lr.cells.clone();
                cells.extend(rr.cells.iter().cloned());
                let mut row = QRow {
                    cells,
                    rd: lr.rd.union(&rr.rd).cloned().collect(),
                    ri: lr.ri.union(&rr.ri).cloned().collect(),
                };
                match &j.constraint {
                    JoinConstraint::On(on) => {
                        let mut e = env.clone();
                        e.frames.push((&cols, row.clone()));
                        let c = self.eval(on, &e, st)?;
                        if c.v.truthy() {
                            row.ri.extend(c.all());
                            rows.push(row);
                        }
                    }
                    JoinConstraint::None => rows.push(row),
                    JoinConstraint::Using(_) => return unsupported("USING"),
                }
            }
            if j.kind == JoinKind::Left {
                // padded when no right row matches
                let matched = rows.iter().any(|_| false);
                let _ = matched;
            }
        }
        if j.kind == JoinKind::Left {
            // recompute with padding: a left row with no match gets NULLs
            let mut out = Vec::new();
            for lr in &l.rows {
                let mut any = false;
                for rr in &r.rows {
                    let mut cells = lr.cells.clone();
                    cells.extend(rr.cells.iter().cloned());
                    let mut row = QRow {
                        cells,
                        rd: lr.rd.union(&rr.rd).cloned().collect(),
                        ri: lr.ri.union(&rr.ri).cloned().collect(),
                    };
                    if let JoinConstraint::On(on) = &j.constraint {
                        let mut e = env.clone();
                        e.frames.push((&cols, row.clone()));
                        let c = self.eval(on, &e, st)?;
                        if c.v.truthy() {
                            row.ri.extend(c.all());
                            out.push(row);
                            any = true;
                        }
                    }
                }
                if !any {
                    let mut cells = lr.cells.clone();
                    cells.extend(r.cols.iter().map(|_| Cell::plain(V::Null)));
                    out.push(QRow {
                        cells,
                        rd: lr.rd.clone(),
                        ri: lr.ri.clone(),
                    });
                }
            }
            rows = out;
        }
        Ok(Rel { cols, rows })
    }

    fn select(&mut self, s: &Select, env: &Env, st: &St) -> E<Rel> {
        if s.distinct || s.select_as.is_some() || s.qualify.is_some() || !s.window.is_empty() {
            return unsupported("DISTINCT / AS STRUCT / QUALIFY / WINDOW");
        }
        let input = if s.from.is_empty() {
            Rel {
                cols: Vec::new(),
                rows: vec![QRow {
                    cells: Vec::new(),
                    rd: Tags::from(["constant(ROW)".to_string()]),
                    ri: Tags::new(),
                }],
            }
        } else {
            self.from(&s.from, env, st)?
        };
        // WHERE
        let mut rows = Vec::new();
        for r in &input.rows {
            match &s.where_clause {
                Some(w) => {
                    let mut e = env.clone();
                    e.frames.push((&input.cols, r.clone()));
                    let c = self.eval(w, &e, st)?;
                    if c.v.truthy() {
                        let mut r = r.clone();
                        r.ri.extend(c.all());
                        rows.push(r);
                    }
                }
                None => rows.push(r.clone()),
            }
        }
        // output names
        let mut names = Vec::new();
        let mut exprs: Vec<Expr> = Vec::new();
        for (k, item) in s.projection.iter().enumerate() {
            match item {
                SelectItem::Expr { expr, alias } => {
                    names.push(
                        alias
                            .as_ref()
                            .map(|a| a.value.clone())
                            .or_else(|| expr.implicit_name())
                            .unwrap_or_else(|| format!("$col{}", k + 1)),
                    );
                    exprs.push(expr.clone());
                }
                SelectItem::Wildcard(o) if o.except.is_empty() && o.replace.is_empty() => {
                    for c in &input.cols {
                        names.push(c.name.clone());
                        exprs.push(Expr::CompoundIdentifier(
                            c.qual
                                .iter()
                                .map(|q| Ident::new(q.clone()))
                                .chain(std::iter::once(Ident::new(c.name.clone())))
                                .collect(),
                        ));
                    }
                }
                _ => return unsupported("select item"),
            }
        }
        let aggregated = s.group_by.is_some()
            || exprs.iter().any(has_aggregate)
            || s.having.as_ref().is_some_and(has_aggregate);
        let mut out_rows = Vec::new();
        if !aggregated {
            for r in &rows {
                let mut e = env.clone();
                e.frames.push((&input.cols, r.clone()));
                let mut cells = Vec::new();
                for x in &exprs {
                    cells.push(self.eval(x, &e, st)?);
                }
                out_rows.push(QRow {
                    cells,
                    rd: r.rd.clone(),
                    ri: r.ri.clone(),
                });
            }
        } else {
            let keys: Vec<Expr> = match &s.group_by {
                None => Vec::new(),
                Some(GroupBy::Items(items)) => {
                    let mut out = Vec::new();
                    for i in items {
                        match i {
                            GroupByItem::Expr(Expr::Literal(Literal::Int(n))) => {
                                let k: usize =
                                    n.parse().map_err(|_| Stop::Unsupported("ordinal".into()))?;
                                out.push(exprs[k - 1].clone());
                            }
                            GroupByItem::Expr(x) => out.push(x.clone()),
                            _ => return unsupported("grouping sets"),
                        }
                    }
                    out
                }
                Some(GroupBy::All) => return unsupported("GROUP BY ALL"),
            };
            let mut groups: Vec<(Vec<V>, Vec<QRow>, Tags)> = Vec::new();
            for r in &rows {
                let mut e = env.clone();
                e.frames.push((&input.cols, r.clone()));
                let mut kv = Vec::new();
                let mut kt = Tags::new();
                for k in &keys {
                    let c = self.eval(k, &e, st)?;
                    kt.extend(c.all());
                    kv.push(c.v);
                }
                match groups.iter_mut().find(|g| g.0 == kv) {
                    Some(g) => {
                        g.1.push(r.clone());
                        g.2.extend(kt);
                    }
                    None => groups.push((kv, vec![r.clone()], kt)),
                }
            }
            if keys.is_empty() && groups.is_empty() {
                groups.push((Vec::new(), Vec::new(), Tags::new()));
            }
            for (_, grows, kt) in groups {
                let mut e = env.clone();
                let first = grows.first().cloned().unwrap_or(QRow {
                    cells: input.cols.iter().map(|_| Cell::plain(V::Null)).collect(),
                    rd: Tags::new(),
                    ri: Tags::new(),
                });
                e.frames.push((&input.cols, first));
                e.group = Some((&input.cols, grows.clone(), kt));
                let mut cells = Vec::new();
                for x in &exprs {
                    cells.push(self.eval(x, &e, st)?);
                }
                let mut rd = Tags::new();
                let mut ri = Tags::new();
                for r in &grows {
                    rd.extend(r.rd.iter().cloned());
                    ri.extend(r.ri.iter().cloned());
                }
                if keys.is_empty() {
                    // an aggregate without GROUP BY returns its one row whatever its input
                    rd = Tags::from(["constant(ROW)".to_string()]);
                }
                let mut row = QRow { cells, rd, ri };
                if let Some(h) = &s.having {
                    let c = self.eval(h, &e, st)?;
                    if !c.v.truthy() {
                        continue;
                    }
                    row.ri.extend(c.all());
                }
                out_rows.push(row);
            }
        }
        Ok(Rel {
            cols: names
                .into_iter()
                .map(|n| QCol {
                    name: n,
                    qual: None,
                })
                .collect(),
            rows: out_rows,
        })
    }

    // ------------------------------------------------------------------ expressions

    fn lookup(&self, parts: &[String], env: &Env, st: &St) -> E<Cell> {
        let first = parts[0].to_lowercase();
        if parts.len() == 1 {
            if let Some((_, v)) = env.locals.iter().rev().find(|(k, _)| *k == first) {
                return Ok(v.clone());
            }
        }
        for (cols, row) in env.frames.iter().rev() {
            let hits: Vec<usize> = cols
                .iter()
                .enumerate()
                .filter(|(_, c)| match parts.len() {
                    1 => c.name.eq_ignore_ascii_case(&first),
                    2 => {
                        c.qual.as_deref() == Some(first.as_str())
                            && c.name.eq_ignore_ascii_case(&parts[1])
                    }
                    _ => false,
                })
                .map(|(k, _)| k)
                .collect();
            if hits.len() == 1 {
                return Ok(row.cells[hits[0]].clone());
            }
            if hits.len() > 1 {
                return err(format!("ambiguous {}", parts.join(".")));
            }
        }
        let name = parts.join(".").to_lowercase();
        for scope in st.vars.iter().rev() {
            if let Some(v) = scope.get(&name) {
                return Ok(v.clone());
            }
        }
        unsupported(format!("name {}", parts.join(".")))
    }

    fn eval(&mut self, e: &Expr, env: &Env, st: &St) -> E<Cell> {
        self.tick()?;
        match e {
            Expr::Nested(x) => self.eval(x, env, st),
            Expr::Literal(lit) => {
                let text = expr_to_sql(e);
                let v = match lit {
                    Literal::Null => V::Null,
                    Literal::Bool(b) => V::Bool(*b),
                    Literal::Int(n) => {
                        V::Int(n.parse().map_err(|_| Stop::Unsupported("int".into()))?)
                    }
                    Literal::String(s) => V::Str(s.value.clone()),
                    _ => return unsupported("literal"),
                };
                Ok(Cell {
                    v,
                    d: Tags::from([format!("constant({text})")]),
                    i: Tags::new(),
                })
            }
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                let parts: Vec<String> = e
                    .column_parts()
                    .unwrap_or_default()
                    .iter()
                    .map(|s| s.to_string())
                    .collect();
                self.lookup(&parts, env, st)
            }
            Expr::UnaryOp { op, expr } => {
                let a = self.eval(expr, env, st)?;
                let v = match (op, &a.v) {
                    (_, V::Null) => V::Null,
                    (UnaryOperator::Not, V::Bool(b)) => V::Bool(!b),
                    (UnaryOperator::Minus, V::Int(n)) => V::Int(
                        n.checked_neg()
                            .ok_or_else(|| Stop::Err("overflow".into()))?,
                    ),
                    (UnaryOperator::Plus, V::Int(n)) => V::Int(*n),
                    _ => return unsupported("unary"),
                };
                Ok(Cell { v, d: a.d, i: a.i })
            }
            Expr::BinaryOp { left, op, right } => {
                let a = self.eval(left, env, st)?;
                let b = self.eval(right, env, st)?;
                let v = binary(*op, &a.v, &b.v)?;
                Ok(Cell {
                    v,
                    d: a.d.union(&b.d).cloned().collect(),
                    i: a.i.union(&b.i).cloned().collect(),
                })
            }
            Expr::IsNull { expr, negated } => {
                let a = self.eval(expr, env, st)?;
                let null = a.v == V::Null;
                Ok(Cell {
                    v: V::Bool(null != *negated),
                    d: a.d,
                    i: a.i,
                })
            }
            Expr::InList {
                expr,
                list,
                negated,
            } => {
                let a = self.eval(expr, env, st)?;
                let mut d = a.d.clone();
                let mut i = a.i.clone();
                let mut found = false;
                let mut null = a.v == V::Null;
                for x in list {
                    let c = self.eval(x, env, st)?;
                    d.extend(c.d.iter().cloned());
                    i.extend(c.i.iter().cloned());
                    if c.v == V::Null {
                        null = true;
                    } else if c.v == a.v {
                        found = true;
                    }
                }
                let v = if a.v == V::Null {
                    V::Null
                } else if found {
                    V::Bool(!negated)
                } else if null {
                    V::Null
                } else {
                    V::Bool(*negated)
                };
                Ok(Cell { v, d, i })
            }
            Expr::Case {
                operand,
                branches,
                else_result,
            } => {
                let op = match operand {
                    Some(o) => Some(self.eval(o, env, st)?),
                    None => None,
                };
                let mut tested = Tags::new();
                if let Some(o) = &op {
                    tested.extend(o.all());
                }
                for b in branches {
                    let c = self.eval(&b.condition, env, st)?;
                    tested.extend(c.all());
                    let t = match &op {
                        Some(o) => o.v != V::Null && c.v != V::Null && o.v == c.v,
                        None => c.v.truthy(),
                    };
                    if t {
                        let mut r = self.eval(&b.result, env, st)?;
                        r.add_i(&tested);
                        return Ok(r);
                    }
                }
                let mut r = match else_result {
                    Some(x) => self.eval(x, env, st)?,
                    None => Cell::plain(V::Null),
                };
                r.add_i(&tested);
                Ok(r)
            }
            Expr::Cast {
                expr,
                data_type,
                safe,
                format: None,
                time_zone: None,
            } => {
                let a = self.eval(expr, env, st)?;
                let v = match (data_type, &a.v) {
                    (_, V::Null) => V::Null,
                    (DataType::String(_), V::Int(n)) => V::Str(n.to_string()),
                    (DataType::String(_), V::Str(s)) => V::Str(s.clone()),
                    (DataType::String(_), V::Bool(b)) => {
                        V::Str(if *b { "true".into() } else { "false".into() })
                    }
                    (DataType::Int64, V::Int(n)) => V::Int(*n),
                    (DataType::Int64, V::Str(s)) => match s.trim().parse::<i64>() {
                        Ok(n) => V::Int(n),
                        Err(_) if *safe => V::Null,
                        Err(_) => return err("bad cast"),
                    },
                    (DataType::Bool, V::Bool(b)) => V::Bool(*b),
                    _ => return unsupported("cast"),
                };
                Ok(Cell { v, d: a.d, i: a.i })
            }
            Expr::Subquery(q) => {
                let rel = self.query(q, env, st)?;
                if rel.cols.len() != 1 {
                    return unsupported("scalar subquery columns");
                }
                match rel.rows.len() {
                    0 => Ok(Cell::plain(V::Null)),
                    1 => {
                        let r = &rel.rows[0];
                        let mut c = r.cells[0].clone();
                        c.add_i(&r.ri);
                        Ok(c)
                    }
                    _ => err("scalar subquery returned several rows"),
                }
            }
            Expr::Function(f) => self.function(f, env, st),
            _ => unsupported(format!("expression {}", expr_to_sql(e))),
        }
    }

    fn function(&mut self, f: &Function, env: &Env, st: &St) -> E<Cell> {
        let name = f.upper_name();
        if f.over.is_some()
            || f.distinct
            || f.having.is_some()
            || !f.order_by.is_empty()
            || f.limit.is_some()
        {
            return unsupported("function modifiers");
        }
        let args: Vec<&Expr> = f
            .args
            .iter()
            .filter_map(|a| match a {
                FunctionArg::Expr(x) => Some(x),
                _ => None,
            })
            .collect();
        if matches!(name.as_str(), "SUM" | "COUNT" | "MAX" | "MIN") {
            let Some((cols, rows, keys)) = env.group.clone() else {
                return unsupported("aggregate outside a group");
            };
            let star = f.args.iter().any(|a| matches!(a, FunctionArg::Wildcard));
            let mut d = Tags::new();
            let mut i = Tags::new();
            let mut vals = Vec::new();
            for r in &rows {
                if star {
                    d.extend(r.rd.iter().cloned());
                    vals.push(V::Int(1));
                    continue;
                }
                let mut e = env.clone();
                e.group = None;
                e.frames.pop();
                e.frames.push((cols, r.clone()));
                let c = self.eval(args[0], &e, st)?;
                d.extend(c.d.iter().cloned());
                i.extend(c.i.iter().cloned());
                vals.push(c.v);
            }
            if !rows.is_empty() {
                i.extend(keys.iter().cloned());
            }
            let nn: Vec<&V> = vals.iter().filter(|v| **v != V::Null).collect();
            let v = match name.as_str() {
                "COUNT" => V::Int(nn.len() as i64),
                "SUM" => {
                    if nn.is_empty() {
                        V::Null
                    } else {
                        let mut s: i64 = 0;
                        for x in nn {
                            let V::Int(n) = x else {
                                return unsupported("SUM type");
                            };
                            s = s
                                .checked_add(*n)
                                .ok_or_else(|| Stop::Err("overflow".into()))?;
                        }
                        V::Int(s)
                    }
                }
                "MAX" => nn.iter().max().map(|v| (*v).clone()).unwrap_or(V::Null),
                _ => nn.iter().min().map(|v| (*v).clone()).unwrap_or(V::Null),
            };
            return Ok(Cell { v, d, i });
        }
        match name.as_str() {
            "COALESCE" | "IFNULL" => {
                let mut tested = Tags::new();
                let n = args.len();
                for (k, a) in args.iter().enumerate() {
                    let c = self.eval(a, env, st)?;
                    if c.v != V::Null || k + 1 == n {
                        let mut c = c;
                        c.add_i(&tested);
                        return Ok(c);
                    }
                    tested.extend(c.all());
                }
                Ok(Cell::plain(V::Null))
            }
            "IF" if args.len() == 3 => {
                let c = self.eval(args[0], env, st)?;
                let mut r = if c.v.truthy() {
                    self.eval(args[1], env, st)?
                } else {
                    self.eval(args[2], env, st)?
                };
                r.add_i(&c.all());
                Ok(r)
            }
            "CONCAT" | "FORMAT" | "UPPER" | "LOWER" | "ABS" => {
                let mut cs = Vec::new();
                for a in &args {
                    cs.push(self.eval(a, env, st)?);
                }
                let mut d = Tags::new();
                let mut i = Tags::new();
                for c in &cs {
                    d.extend(c.d.iter().cloned());
                    i.extend(c.i.iter().cloned());
                }
                let v = if cs.iter().any(|c| c.v == V::Null) && name != "FORMAT" {
                    V::Null
                } else {
                    match name.as_str() {
                        "CONCAT" => {
                            V::Str(cs.iter().map(|c| text(&c.v)).collect::<Vec<_>>().join(""))
                        }
                        "UPPER" => V::Str(text(&cs[0].v).to_uppercase()),
                        "LOWER" => V::Str(text(&cs[0].v).to_lowercase()),
                        "ABS" => match &cs[0].v {
                            V::Int(n) => V::Int(
                                n.checked_abs()
                                    .ok_or_else(|| Stop::Err("overflow".into()))?,
                            ),
                            _ => return unsupported("ABS type"),
                        },
                        _ => {
                            let V::Str(fmt) = &cs[0].v else {
                                return unsupported("FORMAT");
                            };
                            let mut out = String::new();
                            let mut k = 1;
                            let mut chars = fmt.chars().peekable();
                            while let Some(ch) = chars.next() {
                                if ch == '%' {
                                    match chars.next() {
                                        Some('s') | Some('d') => {
                                            out.push_str(
                                                &cs.get(k).map(|c| text(&c.v)).unwrap_or_default(),
                                            );
                                            k += 1;
                                        }
                                        Some('%') => out.push('%'),
                                        _ => return unsupported("FORMAT spec"),
                                    }
                                } else {
                                    out.push(ch);
                                }
                            }
                            V::Str(out)
                        }
                    }
                };
                Ok(Cell { v, d, i })
            }
            _ => {
                let key = f.name.parts().last().unwrap().to_lowercase();
                if let Some((params, body)) = st.funcs.get(&key).cloned() {
                    let mut e = Env::default();
                    for (p, a) in params.iter().zip(&args) {
                        let c = self.eval(a, env, st)?;
                        e.locals.push((p.clone(), c));
                    }
                    return self.eval(&body, &e, st);
                }
                unsupported(format!("function {name}"))
            }
        }
    }
}

fn text(v: &V) -> String {
    match v {
        V::Null => String::new(),
        V::Int(n) => n.to_string(),
        V::Str(s) => s.clone(),
        V::Bool(b) => b.to_string(),
    }
}

fn binary(op: BinaryOperator, a: &V, b: &V) -> E<V> {
    use BinaryOperator::*;
    if matches!(op, And | Or) {
        let ab = match a {
            V::Bool(x) => Some(*x),
            V::Null => None,
            _ => return unsupported("AND type"),
        };
        let bb = match b {
            V::Bool(x) => Some(*x),
            V::Null => None,
            _ => return unsupported("AND type"),
        };
        return Ok(match (op, ab, bb) {
            (And, Some(false), _) | (And, _, Some(false)) => V::Bool(false),
            (And, Some(true), Some(true)) => V::Bool(true),
            (Or, Some(true), _) | (Or, _, Some(true)) => V::Bool(true),
            (Or, Some(false), Some(false)) => V::Bool(false),
            _ => V::Null,
        });
    }
    if *a == V::Null || *b == V::Null {
        return Ok(V::Null);
    }
    Ok(match (op, a, b) {
        (Plus, V::Int(x), V::Int(y)) => V::Int(
            x.checked_add(*y)
                .ok_or_else(|| Stop::Err("overflow".into()))?,
        ),
        (Minus, V::Int(x), V::Int(y)) => V::Int(
            x.checked_sub(*y)
                .ok_or_else(|| Stop::Err("overflow".into()))?,
        ),
        (Multiply, V::Int(x), V::Int(y)) => V::Int(
            x.checked_mul(*y)
                .ok_or_else(|| Stop::Err("overflow".into()))?,
        ),
        (Concat, V::Str(x), V::Str(y)) => V::Str(format!("{x}{y}")),
        (Eq, x, y) => V::Bool(x == y),
        (NotEq, x, y) => V::Bool(x != y),
        (Lt, x, y) => V::Bool(x < y),
        (LtEq, x, y) => V::Bool(x <= y),
        (Gt, x, y) => V::Bool(x > y),
        (GtEq, x, y) => V::Bool(x >= y),
        _ => return unsupported("operator"),
    })
}

fn cross(l: Rel, r: Rel) -> Rel {
    let mut cols = l.cols.clone();
    cols.extend(r.cols.iter().cloned());
    let mut rows = Vec::new();
    for a in &l.rows {
        for b in &r.rows {
            let mut cells = a.cells.clone();
            cells.extend(b.cells.iter().cloned());
            rows.push(QRow {
                cells,
                rd: a.rd.union(&b.rd).cloned().collect(),
                ri: a.ri.union(&b.ri).cloned().collect(),
            });
        }
    }
    Rel { cols, rows }
}

fn materialize(r: &QRow, pc: &Tags) -> Row {
    Row {
        cells: r
            .cells
            .iter()
            .map(|c| {
                let mut c = c.clone();
                c.add_i(&r.ri);
                c.add_i(pc);
                c
            })
            .collect(),
        rd: r.rd.clone(),
        ri: r.ri.union(pc).cloned().collect(),
    }
}

fn has_aggregate(e: &Expr) -> bool {
    match e {
        Expr::Function(f)
            if matches!(f.upper_name().as_str(), "SUM" | "COUNT" | "MAX" | "MIN")
                && f.over.is_none() =>
        {
            true
        }
        Expr::Subquery(_) => false,
        other => other.children().into_iter().any(has_aggregate),
    }
}

fn label_matches(l: &Option<String>, label: &Option<Ident>) -> bool {
    match l {
        None => true,
        Some(l) => label
            .as_ref()
            .is_some_and(|x| x.value.eq_ignore_ascii_case(l)),
    }
}

/// Whether statements can leave the block they are in other than by falling through (the same
/// syntactic rule the lineage engine uses for control conditions after an `IF`).
pub fn may_jump(stmts: &[Statement]) -> bool {
    stmts.iter().any(|s| match s {
        Statement::Control { .. } | Statement::Return | Statement::Raise { .. } => true,
        Statement::BeginEnd {
            body, exception, ..
        } => may_jump(body) || exception.as_deref().is_some_and(may_jump),
        Statement::If {
            branches,
            else_branch,
        }
        | Statement::Case {
            branches,
            else_branch,
            ..
        } => {
            branches.iter().any(|b| may_jump(&b.body))
                || else_branch.as_deref().is_some_and(may_jump)
        }
        Statement::Loop { body, .. }
        | Statement::While { body, .. }
        | Statement::Repeat { body, .. }
        | Statement::ForIn { body, .. } => body.iter().any(|s| {
            matches!(s, Statement::Return | Statement::Raise { .. })
                || may_jump(std::slice::from_ref(s))
                    && !matches!(s, Statement::Control { label: None, .. })
        }),
        _ => false,
    })
}
