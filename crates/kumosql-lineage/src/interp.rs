//! The interpreter: runs every statement of a script over abstract state.
//!
//! Control flow is followed exactly where the values that decide it are constants (loop
//! counters, flags, `IF` on a literal), and over every path where they depend on data: the
//! states of the paths are joined, loops iterate to a fixpoint. Statements that may raise an
//! error send their prior state to the enclosing exception handler (or to the end of the
//! script, whose tables keep what was written before the error).

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use kumosql_sql::ast::*;

use crate::catalog::{Catalog, LineageError, NormalizedCatalog};
use crate::expr::{Env, Tri};
use crate::model::{Dom, Node, Nodes, PathStep, StatementRef, Val, Write, WriteId};
use crate::state::{FunctionDef, ProcDef, Slot, State, TableObj};

/// Why evaluation of a statement stopped.
#[derive(Debug, Clone)]
pub(crate) enum Stop {
    /// The statement fails on this path (BigQuery raises an error).
    Fail { message: String, intentional: bool },
    /// The input is incomplete or invalid: no lineage at all.
    Input(LineageError),
}

impl From<LineageError> for Stop {
    fn from(e: LineageError) -> Self {
        Stop::Input(e)
    }
}

pub(crate) type R<T> = std::result::Result<T, Stop>;

/// A routine read from the catalog.
pub(crate) enum Routine {
    Function(Rc<FunctionDef>),
    Procedure(Rc<ProcDef>),
}

/// Where control goes besides falling through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Jump {
    Break(usize),
    Continue(usize),
    Return,
}

/// The outcome of running statements: the state after them, the state from which an error
/// propagates, and the states that jump (`BREAK`, `CONTINUE`, `RETURN`).
#[derive(Debug, Clone)]
pub(crate) struct Flow {
    pub normal: State,
    pub raised: State,
    pub jumps: Vec<(Jump, State)>,
}

/// A record of how one statement was read.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StatementInfo {
    pub statement: StatementRef,
    /// What it does to tables, variables or definitions.
    pub effect: String,
}

pub(crate) const MAX_UNROLL: usize = 10_000;
pub(crate) const MAX_CALL_DEPTH: usize = 50;
pub(crate) const MAX_GROUPS_PER_WRITE: usize = 64;

pub(crate) struct Interp {
    pub catalog: Catalog,
    pub cat: NormalizedCatalog,
    pub writes: RefCell<Vec<Write>>,
    write_index: HashMap<(String, String, String, u64, String), WriteId>,
    /// Default project and dataset in effect (views and routines push their own).
    pub defaults: RefCell<Vec<(Option<String>, Option<String>)>>,
    may_raise: Cell<bool>,
    pub view_depth: Cell<usize>,
    stmt: RefCell<StatementRef>,
    pub path: Vec<PathStep>,
    /// Call sites and dynamic SQL sites the current statement runs inside.
    pub ctx: Vec<String>,
    pub source: String,
    pub windows: RefCell<Vec<NamedWindow>>,
    pub statements: Vec<StatementInfo>,
    loops: Vec<(Option<String>, usize)>,
    next_loop: usize,
    /// Inside a loop iterated to a fixpoint: a statement's rows form one group.
    pub join_mode: usize,
    /// Inside the body of a `BEGIN ... EXCEPTION` block.
    in_handled: usize,
    /// The job that runs the script, for linking child jobs.
    pub job_id: Option<String>,
    /// Bound `EXECUTE IMMEDIATE ... USING` values.
    pub params: Vec<Vec<(String, Val)>>,
    /// Tables as they were when dropped, for the report.
    pub dropped: BTreeMap<String, TableObj>,
    /// Keys of every table or view the script wrote or created.
    pub touched: std::collections::BTreeSet<String>,
    parsed: RefCell<HashMap<String, Rc<Vec<Statement>>>>,
    call_depth: usize,
    steps: Cell<u64>,
    /// Every statement the script and the routines it can call contain, for telling the child
    /// jobs of static statements from those dynamic SQL ran.
    pub own_statements: RefCell<Vec<Statement>>,
    /// How many `EXECUTE IMMEDIATE` statements run SQL that is not a literal.
    pub dynamic_sites: Cell<usize>,
}

impl Interp {
    pub fn new(catalog: &Catalog) -> Interp {
        Interp {
            cat: catalog.normalized(),
            catalog: catalog.clone(),
            writes: RefCell::new(Vec::new()),
            write_index: HashMap::new(),
            defaults: RefCell::new(vec![(
                catalog.default_project.clone(),
                catalog.default_dataset.clone(),
            )]),
            may_raise: Cell::new(false),
            view_depth: Cell::new(0),
            stmt: RefCell::new(StatementRef {
                source: "script".to_string(),
                line: 0,
                location: String::new(),
                kind: String::new(),
            }),
            path: Vec::new(),
            ctx: Vec::new(),
            source: "script".to_string(),
            windows: RefCell::new(Vec::new()),
            statements: Vec::new(),
            loops: Vec::new(),
            next_loop: 0,
            join_mode: 0,
            in_handled: 0,
            job_id: None,
            params: Vec::new(),
            dropped: BTreeMap::new(),
            touched: Default::default(),
            parsed: RefCell::new(HashMap::new()),
            call_depth: 0,
            steps: Cell::new(0),
            own_statements: RefCell::new(Vec::new()),
            dynamic_sites: Cell::new(0),
        }
    }

    // ------------------------------------------------------------------ helpers

    pub(crate) fn note_may_raise(&self) {
        self.may_raise.set(true);
    }

    pub(crate) fn tick(&self) -> R<()> {
        self.steps.set(self.steps.get() + 1);
        Ok(())
    }

    /// A statement that cannot run as written.
    pub(crate) fn fail(&self, message: impl Into<String>) -> Stop {
        Stop::Fail {
            message: message.into(),
            intentional: false,
        }
    }

    /// Where the current statement is, for messages.
    pub(crate) fn where_(&self) -> String {
        let s = self.stmt.borrow();
        let mut out = s.source.clone();
        if s.line > 0 {
            out.push_str(&format!(" line {}", s.line));
        }
        if !s.location.is_empty() {
            out.push_str(&format!(" (statement {})", s.location));
        }
        out
    }

    pub(crate) fn current(&self) -> StatementRef {
        self.stmt.borrow().clone()
    }

    fn current_defaults(&self) -> (Option<String>, Option<String>) {
        self.defaults
            .borrow()
            .last()
            .cloned()
            .unwrap_or((None, None))
    }

    /// The key a table name refers to: a temporary table of the session first.
    pub(crate) fn key_of(&self, name: &ObjectName, st: &State) -> String {
        let t = name.table_name();
        if t.project.is_none()
            && t.dataset
                .as_deref()
                .is_none_or(|d| d.eq_ignore_ascii_case("_session"))
        {
            let temp = format!("_session.{}", t.name.to_lowercase());
            if st.slots.get(&temp).is_some_and(|s| s.exists()) || t.dataset.is_some() {
                return temp;
            }
        }
        let (p, d) = self.current_defaults();
        let c = Catalog::with_defaults(p.as_deref(), d.as_deref());
        c.key(&t)
    }

    /// What a table name holds now: the script's own slot, or what exists outside it.
    pub(crate) fn slot(&self, key: &str, st: &State) -> R<Slot> {
        if let Some(s) = st.slots.get(key) {
            return Ok(s.clone());
        }
        self.external_slot(key)
    }

    /// What a name holds before the script touches it.
    pub(crate) fn external_slot(&self, key: &str) -> R<Slot> {
        if key.starts_with("_session.") {
            return Ok(Slot::absent());
        }
        if let Some(cols) = self.cat.tables.get(key) {
            let mut metas = Vec::new();
            let mut group_cols = BTreeMap::new();
            for c in cols {
                let default = match &c.default {
                    Some(sql) => Some(Rc::new(kumosql_sql::parse_expr(sql).map_err(|e| {
                        Stop::Input(LineageError::Parse {
                            what: format!("the DEFAULT of {key}.{}", c.name),
                            message: e.to_string(),
                        })
                    })?)),
                    None => None,
                };
                let data_type = c
                    .data_type
                    .as_deref()
                    .and_then(|t| kumosql_sql::parse_data_type(t).ok());
                metas.push(crate::state::ColMeta {
                    name: c.name.clone(),
                    data_type,
                    default,
                });
                let mut v = Val::origin(crate::model::Origin::Column {
                    table: key.to_string(),
                    path: vec![c.name.to_lowercase()],
                });
                if matches!(
                    metas.last().and_then(|m| m.data_type.as_ref()),
                    Some(DataType::Int64)
                ) {
                    v.dom = crate::model::Dom::int(None, None, true);
                }
                group_cols.insert(c.name.to_lowercase(), v);
            }
            let group = crate::state::RowGroup {
                id: crate::rel::sig_of(("pre", key)),
                cols: group_cols,
                rows: Val::origin(crate::model::Origin::Rows {
                    table: key.to_string(),
                }),
                open: Some(key.to_string()),
                keys: Default::default(),
                anti: Default::default(),
            };
            let mut t = TableObj {
                kind: crate::state::TableKind::Table,
                columns: Some(metas),
                groups: vec![group],
                history: Vec::new(),
                preexisting: true,
                uris: None,
            };
            t.record_history();
            return Ok(Slot::table(t));
        }
        if let Some(sql) = self.cat.views.get(key) {
            let q = kumosql_sql::parse_query(sql).map_err(|e| {
                Stop::Input(LineageError::Parse {
                    what: format!("the definition of view {key}"),
                    message: e.to_string(),
                })
            })?;
            let parts: Vec<&str> = key.split('.').collect();
            let (p, d) = match parts.len() {
                3 => (Some(parts[0].to_string()), Some(parts[1].to_string())),
                2 => (self.current_defaults().0, Some(parts[0].to_string())),
                _ => self.current_defaults(),
            };
            return Ok(Slot::view(crate::state::ViewObj {
                name: key.to_string(),
                query: Rc::new(q),
                columns: Vec::new(),
                default_project: p,
                default_dataset: d,
            }));
        }
        // a table nothing describes: it exists (the script reads it), its columns are its own
        let group = crate::state::RowGroup {
            id: crate::rel::sig_of(("pre", key)),
            cols: BTreeMap::new(),
            rows: Val::origin(crate::model::Origin::Rows {
                table: key.to_string(),
            }),
            open: Some(key.to_string()),
            keys: Default::default(),
            anti: Default::default(),
        };
        let mut t = TableObj {
            kind: crate::state::TableKind::Table,
            columns: None,
            groups: vec![group],
            history: Vec::new(),
            preexisting: true,
            uris: None,
        };
        t.record_history();
        Ok(Slot::table(t))
    }

    /// Whether a name the catalog does not list may or may not exist before the script.
    pub(crate) fn externally_known(&self, key: &str) -> bool {
        self.cat.tables.contains_key(key) || self.cat.views.contains_key(key)
    }

    pub(crate) fn catalog_routine(&self, key: &str) -> R<Option<Routine>> {
        let Some(ddl) = self.cat.routines.get(key) else {
            return Ok(None);
        };
        let stmts = kumosql_sql::parse_statements(ddl).map_err(|e| {
            Stop::Input(LineageError::Parse {
                what: format!("the definition of routine {key}"),
                message: e.to_string(),
            })
        })?;
        for s in stmts {
            match s {
                Statement::CreateFunction(f) => {
                    return Ok(Some(Routine::Function(Rc::new(function_def(&f)))));
                }
                Statement::CreateTableFunction(f) => {
                    return Ok(Some(Routine::Function(Rc::new(table_function_def(&f)))));
                }
                Statement::CreateProcedure(p) => {
                    return Ok(Some(Routine::Procedure(Rc::new(proc_def(key, &p)))));
                }
                _ => {}
            }
        }
        Err(Stop::Input(LineageError::Parse {
            what: format!("the definition of routine {key}"),
            message: "it is not a CREATE FUNCTION, TABLE FUNCTION or PROCEDURE".to_string(),
        }))
    }

    /// Whether a query returns at most one row (an aggregate without `GROUP BY`, `LIMIT 1`).
    pub(crate) fn single_row(&self, q: &Query) -> bool {
        if let Some(l) = &q.limit {
            if matches!(&l.count, Expr::Literal(Literal::Int(n)) if n.trim() == "1" || n.trim() == "0")
            {
                return true;
            }
        }
        match &q.body {
            SetExpr::Select(s) => {
                s.from.is_empty()
                    || (s.group_by.is_none()
                        && s.projection.iter().all(|i| match i {
                            SelectItem::Expr { expr, .. } => {
                                crate::query::has_aggregate(expr)
                                    || matches!(expr, Expr::Literal(_))
                            }
                            _ => false,
                        })
                        && s.projection.iter().any(|i| match i {
                            SelectItem::Expr { expr, .. } => crate::query::has_aggregate(expr),
                            _ => false,
                        }))
            }
            SetExpr::Query(inner) => self.single_row(inner),
            _ => false,
        }
    }

    /// Whether a query returns at least one row whatever the data.
    pub(crate) fn at_least_one_row(&self, q: &Query) -> bool {
        if q.limit.is_some() || !q.pipes.is_empty() {
            return false;
        }
        match &q.body {
            SetExpr::Select(s) => {
                s.having.is_none()
                    && s.qualify.is_none()
                    && (s.from.is_empty() && s.where_clause.is_none()
                        || (s.group_by.is_none()
                            && s.projection.iter().any(|i| match i {
                                SelectItem::Expr { expr, .. } => crate::query::has_aggregate(expr),
                                _ => false,
                            })))
            }
            SetExpr::Query(inner) => self.at_least_one_row(inner),
            _ => false,
        }
    }

    /// An environment for a statement's expressions: bound `USING` parameters.
    pub(crate) fn base_env(&self) -> Env {
        Env {
            params: self.params.last().cloned().unwrap_or_default(),
            ..Env::default()
        }
    }

    // ------------------------------------------------------------------ joining states

    /// Make both states name the same keys (a key one side never touched holds what exists
    /// outside the script there).
    pub(crate) fn align_states(&self, a: &mut State, b: &mut State) -> R<()> {
        if !a.live || !b.live {
            return Ok(());
        }
        let keys: Vec<String> = a.slots.keys().chain(b.slots.keys()).cloned().collect();
        for k in keys {
            if !a.slots.contains_key(&k) {
                a.slots.insert(k.clone(), self.external_slot(&k)?);
            }
            if !b.slots.contains_key(&k) {
                b.slots.insert(k.clone(), self.external_slot(&k)?);
            }
        }
        if let (Some(ta), Some(tb)) = (a.tx.as_mut(), b.tx.as_mut()) {
            let keys: Vec<String> = ta.keys().chain(tb.keys()).cloned().collect();
            for k in keys {
                if !ta.contains_key(&k) {
                    ta.insert(k.clone(), self.external_slot(&k)?);
                }
                if !tb.contains_key(&k) {
                    tb.insert(k.clone(), self.external_slot(&k)?);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn join_into(&self, a: &mut State, b: &State) -> R<()> {
        if !b.live {
            return Ok(());
        }
        if !a.live {
            *a = b.clone();
            return Ok(());
        }
        let mut b = b.clone();
        let unchanged = |s: &State, k: &str| !s.slots.contains_key(k) || s.assumed.contains(k);
        let assumed: std::collections::BTreeSet<String> = a
            .assumed
            .iter()
            .chain(b.assumed.iter())
            .filter(|k| unchanged(a, k) && unchanged(&b, k))
            .cloned()
            .collect();
        self.align_states(a, &mut b)?;
        a.join(&b);
        a.assumed = assumed;
        Ok(())
    }

    // ------------------------------------------------------------------ writes

    /// Store `val` into `column` of `table` for rows `sig` of the current statement; returns the
    /// value the row group holds (a reference to the write).
    pub(crate) fn write(
        &mut self,
        table: &str,
        column: &str,
        sig: u64,
        part: &str,
        mut val: Val,
        st: &State,
    ) -> Val {
        val.add_i(&st.ctrl);
        let stmt = self.current();
        let key = (
            format!("{}|{}|{}", stmt.source, self.ctx.join(">"), stmt.location),
            table.to_string(),
            column.to_lowercase(),
            sig,
            part.to_string(),
        );
        let dom = val.dom.clone();
        let id = match self.write_index.get(&key) {
            Some(&id) => {
                self.writes.borrow_mut()[id].val.absorb(&val);
                let mut path = self.writes.borrow()[id].path.clone();
                for p in &self.path {
                    if !path.contains(p) {
                        path.push(p.clone());
                    }
                }
                self.writes.borrow_mut()[id].path = path;
                id
            }
            None => {
                let id = self.writes.borrow().len();
                self.writes.borrow_mut().push(Write {
                    table: table.to_string(),
                    column: column.to_string(),
                    statement: stmt,
                    part: part.to_string(),
                    path: self.path.clone(),
                    val,
                });
                self.write_index.insert(key, id);
                id
            }
        };
        Val {
            d: Nodes::from([Node::write(id)]),
            i: Nodes::new(),
            shape: crate::model::Shape::Opaque,
            dom: self.writes.borrow()[id].val.dom.clone().join(&dom),
        }
    }

    /// The group identity rows of the current statement get.
    pub(crate) fn group_id(&self, sig: u64, part: &str) -> u64 {
        let stmt = self.current();
        let base = format!(
            "{}|{}|{}|{}",
            stmt.source,
            self.ctx.join(">"),
            stmt.location,
            part
        );
        if self.join_mode > 0 {
            crate::rel::sig_of(base)
        } else {
            crate::rel::sig_of((base, sig))
        }
    }

    // ------------------------------------------------------------------ running scripts

    /// Run a parsed script from `st`; the state at its end (errors that escape included).
    pub(crate) fn run_script(
        &mut self,
        stmts: &[Statement],
        lines: &[usize],
        st: State,
    ) -> R<State> {
        let flow = self.exec_block_lines(stmts, lines, st, "")?;
        let mut end = flow.normal;
        for (j, s) in flow.jumps {
            if j == Jump::Return {
                self.join_into(&mut end, &s)?;
            }
        }
        // a transaction still open at the end (normally or by an error) is rolled back
        let rollback = |mut s: State| -> State {
            if let Some(snapshot) = s.tx.take() {
                s.slots = snapshot;
            }
            s
        };
        // the lineage is that of the executions that complete: an error no handler catches
        // fails the job, and BigQuery reports no result for it
        let fin = rollback(end);
        if !fin.live {
            return Err(Stop::Input(LineageError::InvalidScript {
                statement: self.where_(),
                message: "no execution of the script completes: every path ends in an error"
                    .to_string(),
            }));
        }
        Ok(fin)
    }

    fn exec_block_lines(
        &mut self,
        stmts: &[Statement],
        lines: &[usize],
        st: State,
        loc: &str,
    ) -> R<Flow> {
        let mut flow = Flow {
            normal: st.clone(),
            raised: State::dead(&st),
            jumps: Vec::new(),
        };
        for (k, s) in stmts.iter().enumerate() {
            if !flow.normal.live {
                break;
            }
            let location = if loc.is_empty() {
                format!("{}", k + 1)
            } else {
                format!("{loc}.{}", k + 1)
            };
            let line = lines
                .get(k)
                .copied()
                .unwrap_or_else(|| self.stmt.borrow().line);
            let normal = std::mem::replace(&mut flow.normal, State::dead(&st));
            let f = self.exec_stmt(s, normal, &location, line)?;
            flow.normal = f.normal;
            self.join_into(&mut flow.raised, &f.raised)?;
            flow.jumps.extend(f.jumps);
        }
        Ok(flow)
    }

    pub(crate) fn exec_block(&mut self, stmts: &[Statement], st: State, loc: &str) -> R<Flow> {
        let line = self.stmt.borrow().line;
        let lines: Vec<usize> = stmts.iter().map(|_| line).collect();
        self.exec_block_lines(stmts, &lines, st, loc)
    }

    fn set_statement(&self, s: &Statement, location: &str, line: usize) {
        *self.stmt.borrow_mut() = StatementRef {
            source: self.source.clone(),
            line,
            location: location.to_string(),
            kind: statement_kind(s),
        };
    }

    pub(crate) fn record(&mut self, effect: impl Into<String>) {
        let info = StatementInfo {
            statement: self.current(),
            effect: effect.into(),
        };
        if !self.statements.contains(&info) {
            self.statements.push(info);
        }
    }

    fn exec_stmt(&mut self, s: &Statement, st: State, location: &str, line: usize) -> R<Flow> {
        self.set_statement(s, location, line);
        match s {
            Statement::BeginEnd {
                label,
                body,
                exception,
            } => self.exec_begin(label.as_ref(), body, exception.as_deref(), st, location),
            Statement::If {
                branches,
                else_branch,
            } => self.exec_if(None, branches, else_branch.as_deref(), st, location, "if"),
            Statement::Case {
                operand,
                branches,
                else_branch,
            } => self.exec_if(
                operand.as_ref(),
                branches,
                else_branch.as_deref(),
                st,
                location,
                "case",
            ),
            Statement::Loop { label, body } => {
                self.exec_loop(label.as_ref(), LoopKind::Loop, body, st, location)
            }
            Statement::While {
                label,
                condition,
                body,
            } => self.exec_loop(
                label.as_ref(),
                LoopKind::While(condition),
                body,
                st,
                location,
            ),
            Statement::Repeat { label, body, until } => {
                self.exec_loop(label.as_ref(), LoopKind::Repeat(until), body, st, location)
            }
            Statement::ForIn {
                label,
                variable,
                query,
                body,
            } => self.exec_for(label.as_ref(), variable, query, body, st, location),
            Statement::Control { kind, label } => {
                self.record("control flow");
                let id = self.loop_target(label.as_ref())?;
                let jump = match kind {
                    ControlKind::Break | ControlKind::Leave => Jump::Break(id),
                    ControlKind::Continue | ControlKind::Iterate => Jump::Continue(id),
                };
                Ok(Flow {
                    normal: State::dead(&st),
                    raised: State::dead(&st),
                    jumps: vec![(jump, st)],
                })
            }
            Statement::Return => {
                self.record("returns");
                Ok(Flow {
                    normal: State::dead(&st),
                    raised: State::dead(&st),
                    jumps: vec![(Jump::Return, st)],
                })
            }
            Statement::Call { procedure, args } => self.exec_call(procedure, args, st, location),
            Statement::ExecuteImmediate { sql, into, using } => {
                self.exec_dynamic(sql, into, using, st, location, line)
            }
            _ => self.exec_simple(s, st),
        }
    }

    /// A statement without control flow of its own.
    fn exec_simple(&mut self, s: &Statement, st: State) -> R<Flow> {
        self.may_raise.set(false);
        self.windows.borrow_mut().clear();
        let before = st.clone();
        match self.apply(s, st) {
            Ok(after) => {
                let raised = if self.may_raise.get() {
                    before
                } else {
                    State::dead(&before)
                };
                Ok(Flow {
                    normal: after,
                    raised,
                    jumps: Vec::new(),
                })
            }
            Err(Stop::Fail {
                message,
                intentional,
            }) => {
                if !intentional && self.in_handled == 0 {
                    return Err(Stop::Input(LineageError::InvalidScript {
                        statement: self.where_(),
                        message,
                    }));
                }
                self.record(format!("raises an error: {message}"));
                Ok(Flow {
                    normal: State::dead(&before),
                    raised: before,
                    jumps: Vec::new(),
                })
            }
            Err(e) => Err(e),
        }
    }

    fn exec_begin(
        &mut self,
        label: Option<&Ident>,
        body: &[Statement],
        exception: Option<&[Statement]>,
        mut st: State,
        loc: &str,
    ) -> R<Flow> {
        self.record("block");
        let depth = st.vars.len();
        st.vars.push(BTreeMap::new());
        let id = self.push_loop(label);
        if exception.is_some() {
            self.in_handled += 1;
        }
        let body_flow = self.exec_block(body, st, &format!("{loc}.body"));
        if exception.is_some() {
            self.in_handled -= 1;
        }
        let mut f = body_flow?;
        self.pop_loop();
        // a LEAVE / BREAK of the block's label leaves the block
        let mut normal = f.normal;
        let mut rest = Vec::new();
        for (j, s) in f.jumps.drain(..) {
            if j == Jump::Break(id) {
                self.join_into(&mut normal, &s)?;
            } else {
                rest.push((j, s));
            }
        }
        let mut out = Flow {
            normal,
            raised: f.raised,
            jumps: rest,
        };
        if let Some(handler) = exception {
            if out.raised.live {
                let mut hs = std::mem::replace(&mut out.raised, State::dead(&out.normal));
                hs.vars.truncate(depth + 1);
                self.path.push(PathStep {
                    kind: "exception".to_string(),
                    branch: "handler".to_string(),
                    at: loc.to_string(),
                });
                let h = self.exec_block(handler, hs, &format!("{loc}.handler"));
                self.path.pop();
                let h = h?;
                self.join_into(&mut out.normal, &h.normal)?;
                out.raised = h.raised;
                out.jumps.extend(h.jumps);
            }
        }
        for s in std::iter::once(&mut out.normal)
            .chain(std::iter::once(&mut out.raised))
            .chain(out.jumps.iter_mut().map(|(_, s)| s))
        {
            s.vars.truncate(depth);
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn exec_if(
        &mut self,
        operand: Option<&Expr>,
        branches: &[ConditionalBlock],
        else_branch: Option<&[Statement]>,
        st: State,
        loc: &str,
        kind: &str,
    ) -> R<Flow> {
        self.record(format!("{kind} statement"));
        let entry_ctrl = st.ctrl.clone();
        let mut out = Flow {
            normal: State::dead(&st),
            raised: State::dead(&st),
            jumps: Vec::new(),
        };
        let env = self.base_env();
        let op = match operand {
            Some(o) => Some(self.cond_value(o, &env, &st, &mut out)?),
            None => None,
        };
        let mut remaining = st;
        let mut all_conds = Nodes::new();
        for (k, b) in branches.iter().enumerate() {
            if !remaining.live {
                break;
            }
            let fact = if operand.is_none() {
                self.count_fact(&b.condition, &remaining)
            } else {
                None
            };
            let (v, t) = match (&op, operand) {
                (Some(ov), Some(o)) => {
                    let c = self.cond_value(&b.condition, &env, &remaining, &mut out)?;
                    let eq = Expr::binary(o.clone(), BinaryOperator::Eq, b.condition.clone());
                    let mut v = Val::combine([ov, &c]);
                    v.dom = self.fold_node(&eq, &[ov, &c]).unwrap_or(Dom::Any);
                    let t = Tri::of(&v);
                    (v, t)
                }
                _ => {
                    let v = self.cond_value(&b.condition, &env, &remaining, &mut out)?;
                    let t = Tri::of(&v);
                    (v, t)
                }
            };
            let cond = v.all();
            all_conds.extend(cond.iter().cloned());
            if t != Tri::False {
                let mut bs = remaining.clone();
                if operand.is_none() {
                    refine_vars(&mut bs, &b.condition, true);
                }
                let mut cond_here = cond.clone();
                if let Some((table, cop, n)) = &fact {
                    if empty_when(*cop, *n, true) {
                        self.assume_empty(&mut bs, table)?;
                        // with the table empty the condition reads none of its rows
                        cond_here = self.cond_value(&b.condition, &env, &bs, &mut out)?.all();
                    }
                }
                bs.ctrl.extend(cond_here.iter().cloned());
                let branch = if k == 0 {
                    if kind == "if" {
                        "then".to_string()
                    } else {
                        "when 1".to_string()
                    }
                } else if kind == "if" {
                    format!("elseif {k}")
                } else {
                    format!("when {}", k + 1)
                };
                self.path.push(PathStep {
                    kind: kind.to_string(),
                    branch: branch.clone(),
                    at: loc.to_string(),
                });
                let f = self.exec_block(&b.body, bs, &format!("{loc}.{}", branch.replace(' ', "")));
                self.path.pop();
                let f = f?;
                self.merge_flow(&mut out, f)?;
            }
            if t == Tri::True {
                remaining = State::dead(&remaining);
                break;
            }
            if operand.is_none() {
                refine_vars(&mut remaining, &b.condition, false);
            }
            let mut cond_here = cond.clone();
            if let Some((table, cop, n)) = &fact {
                if empty_when(*cop, *n, false) {
                    self.assume_empty(&mut remaining, table)?;
                    cond_here = self
                        .cond_value(&b.condition, &env, &remaining, &mut out)?
                        .all();
                }
            }
            remaining.ctrl.extend(cond_here.iter().cloned());
        }
        if remaining.live {
            match else_branch {
                Some(body) => {
                    self.path.push(PathStep {
                        kind: kind.to_string(),
                        branch: "else".to_string(),
                        at: loc.to_string(),
                    });
                    let f = self.exec_block(body, remaining, &format!("{loc}.else"));
                    self.path.pop();
                    let f = f?;
                    self.merge_flow(&mut out, f)?;
                }
                None if kind == "case" => {
                    // a CASE statement with no branch taken and no ELSE raises an error
                    self.join_into(&mut out.raised, &remaining)?;
                }
                None => {
                    self.join_into(&mut out.normal, &remaining)?;
                }
            }
        }
        // a branch that can jump out (BREAK, CONTINUE, LEAVE, RETURN, RAISE) makes what follows
        // the IF depend on its conditions; otherwise every path rejoins here
        let jumps_out =
            branches.iter().any(|b| may_jump(&b.body)) || else_branch.is_some_and(may_jump);
        let mut after = entry_ctrl.clone();
        if jumps_out {
            after.extend(all_conds.iter().cloned());
        }
        out.normal.ctrl = after;
        for (_, s) in out.jumps.iter_mut() {
            s.ctrl = entry_ctrl.clone();
        }
        out.raised.ctrl = entry_ctrl;
        Ok(out)
    }

    /// Evaluate a control-flow condition; a condition that may raise sends its state to the
    /// handler.
    fn cond_value(&mut self, e: &Expr, env: &Env, st: &State, out: &mut Flow) -> R<Val> {
        self.may_raise.set(false);
        match self.eval(e, env, st) {
            Ok(v) => {
                if self.may_raise.get() {
                    self.join_into(&mut out.raised, st)?;
                }
                Ok(v)
            }
            Err(Stop::Fail {
                message,
                intentional,
            }) => {
                if !intentional && self.in_handled == 0 {
                    return Err(Stop::Input(LineageError::InvalidScript {
                        statement: self.where_(),
                        message,
                    }));
                }
                self.join_into(&mut out.raised, st)?;
                Ok(Val {
                    dom: Dom::constant("FALSE"),
                    ..Val::default()
                })
            }
            Err(e) => Err(e),
        }
    }

    fn merge_flow(&self, out: &mut Flow, f: Flow) -> R<()> {
        self.join_into(&mut out.normal, &f.normal)?;
        self.join_into(&mut out.raised, &f.raised)?;
        out.jumps.extend(f.jumps);
        Ok(())
    }

    fn push_loop(&mut self, label: Option<&Ident>) -> usize {
        let id = self.next_loop;
        self.next_loop += 1;
        self.loops.push((label.map(|l| l.value.to_lowercase()), id));
        id
    }

    fn pop_loop(&mut self) {
        self.loops.pop();
    }

    fn loop_target(&self, label: Option<&Ident>) -> R<usize> {
        match label {
            Some(l) => self
                .loops
                .iter()
                .rev()
                .find(|(n, _)| n.as_deref() == Some(&l.value.to_lowercase()))
                .map(|(_, id)| *id)
                .ok_or_else(|| self.fail(format!("no loop or block labelled {}", l.value))),
            None => self
                .loops
                .iter()
                .rev()
                .find(|(n, _)| n.as_deref() != Some("\u{0}block"))
                .map(|(_, id)| *id)
                .ok_or_else(|| self.fail("BREAK or CONTINUE outside a loop")),
        }
    }

    fn exec_loop(
        &mut self,
        label: Option<&Ident>,
        kind: LoopKind,
        body: &[Statement],
        st: State,
        loc: &str,
    ) -> R<Flow> {
        let (kname, record) = match kind {
            LoopKind::Loop => ("loop", "LOOP"),
            LoopKind::While(_) => ("while", "WHILE loop"),
            LoopKind::Repeat(_) => ("repeat", "REPEAT loop"),
        };
        self.record(record);
        let entry_ctrl = st.ctrl.clone();
        let id = self.push_loop(label);
        let mut out = Flow {
            normal: State::dead(&st),
            raised: State::dead(&st),
            jumps: Vec::new(),
        };
        let env = self.base_env();
        let mut head = st;
        let mut joined = false;
        let mut iterations = 0usize;
        let mut first = true;
        loop {
            iterations += 1;
            if iterations > MAX_UNROLL && !joined {
                joined = true;
                self.join_mode += 1;
            }
            if !head.live {
                break;
            }
            // WHILE tests before the body; REPEAT after it (not before the first pass)
            let mut body_state = head.clone();
            if let LoopKind::While(cond) = kind {
                let v = self.cond_value(cond, &env, &head, &mut out)?;
                let t = Tri::of(&v);
                let mut exit = head.clone();
                exit.ctrl.extend(v.all());
                if t != Tri::True {
                    self.join_into(&mut out.normal, &exit)?;
                }
                if t == Tri::False {
                    break;
                }
                body_state.ctrl.extend(v.all());
            }
            self.path.push(PathStep {
                kind: kname.to_string(),
                branch: "body".to_string(),
                at: loc.to_string(),
            });
            let f = self.exec_block(body, body_state, &format!("{loc}.body"));
            self.path.pop();
            let f = f?;
            self.join_into(&mut out.raised, &f.raised)?;
            let mut next = f.normal;
            for (j, s) in f.jumps {
                match j {
                    Jump::Break(x) if x == id => self.join_into(&mut out.normal, &s)?,
                    Jump::Continue(x) if x == id => self.join_into(&mut next, &s)?,
                    other => out.jumps.push((other, s)),
                }
            }
            if let LoopKind::Repeat(until) = kind {
                if next.live {
                    let v = self.cond_value(until, &env, &next, &mut out)?;
                    let t = Tri::of(&v);
                    if t != Tri::False {
                        let mut exit = next.clone();
                        exit.ctrl = entry_ctrl.clone();
                        self.join_into(&mut out.normal, &exit)?;
                    }
                    if t == Tri::True {
                        break;
                    }
                    next.ctrl.extend(v.all());
                }
            }
            first = false;
            if !joined {
                // exact while every decision is known: follow the one path
                if self.decided(&next, &head) {
                    head = next;
                    continue;
                }
                joined = true;
                self.join_mode += 1;
            }
            let mut new_head = head.clone();
            self.join_into(&mut new_head, &next)?;
            if new_head == head {
                break;
            }
            head = new_head;
        }
        let _ = first;
        if joined {
            self.join_mode -= 1;
        }
        self.pop_loop();
        out.normal.ctrl = entry_ctrl.clone();
        out.raised.ctrl = entry_ctrl.clone();
        for (_, s) in out.jumps.iter_mut() {
            s.ctrl = entry_ctrl.clone();
        }
        Ok(out)
    }

    /// Whether the loop can keep following one exact path: its next state is a single path
    /// (no `IF` inside merged two different outcomes in a way that matters).
    fn decided(&self, next: &State, head: &State) -> bool {
        // a single path keeps every scalar variable to one constant, or unchanged
        let _ = head;
        next.live
            && next.vars.iter().all(|scope| {
                scope.values().all(|v| match &v.dom {
                    Dom::Consts(c) => c.len() <= 1,
                    _ => true,
                })
            })
    }

    fn exec_for(
        &mut self,
        label: Option<&Ident>,
        variable: &Ident,
        query: &Query,
        body: &[Statement],
        st: State,
        loc: &str,
    ) -> R<Flow> {
        self.record("FOR loop");
        let entry_ctrl = st.ctrl.clone();
        let mut out = Flow {
            normal: State::dead(&st),
            raised: State::dead(&st),
            jumps: Vec::new(),
        };
        self.may_raise.set(false);
        let env = self.base_env();
        let rel = match self.eval_query(query, &env, &st) {
            Ok(r) => r,
            Err(Stop::Fail {
                message,
                intentional,
            }) => {
                if !intentional && self.in_handled == 0 {
                    return Err(Stop::Input(LineageError::InvalidScript {
                        statement: self.where_(),
                        message,
                    }));
                }
                out.raised = st;
                return Ok(out);
            }
            Err(e) => return Err(e),
        };
        if self.may_raise.get() {
            self.join_into(&mut out.raised, &st)?;
        }
        let names = rel.schema.names();
        let id = self.push_loop(label);
        self.join_mode += 1;
        // zero iterations
        self.join_into(&mut out.normal, &st)?;
        let mut head = st;
        let mut rounds = 0;
        loop {
            rounds += 1;
            let mut next_all = State::dead(&head);
            for row in &rel.rows {
                let mut vals = row.vals.clone();
                for v in vals.iter_mut() {
                    v.add_i(&row.rows.i);
                }
                let rowval = crate::expr::struct_of(&names, &vals);
                let mut bs = head.clone();
                bs.vars.push(BTreeMap::new());
                bs.declare(&variable.value, rowval);
                bs.ctrl.extend(row.rows.all());
                self.path.push(PathStep {
                    kind: "for".to_string(),
                    branch: "body".to_string(),
                    at: loc.to_string(),
                });
                let f = self.exec_block(body, bs, &format!("{loc}.body"));
                self.path.pop();
                let mut f = f?;
                let depth = head.vars.len();
                f.normal.vars.truncate(depth);
                f.raised.vars.truncate(depth);
                self.join_into(&mut out.raised, &f.raised)?;
                let mut next = f.normal;
                for (j, mut s) in f.jumps {
                    s.vars.truncate(depth);
                    match j {
                        Jump::Break(x) if x == id => self.join_into(&mut out.normal, &s)?,
                        Jump::Continue(x) if x == id => self.join_into(&mut next, &s)?,
                        other => out.jumps.push((other, s)),
                    }
                }
                self.join_into(&mut next_all, &next)?;
            }
            self.join_into(&mut out.normal, &next_all)?;
            let mut new_head = head.clone();
            self.join_into(&mut new_head, &next_all)?;
            if new_head == head || rounds > MAX_UNROLL {
                break;
            }
            head = new_head;
        }
        self.join_mode -= 1;
        self.pop_loop();
        out.normal.ctrl = entry_ctrl.clone();
        out.raised.ctrl = entry_ctrl.clone();
        for (_, s) in out.jumps.iter_mut() {
            s.ctrl = entry_ctrl.clone();
        }
        Ok(out)
    }

    fn exec_call(
        &mut self,
        procedure: &ObjectName,
        args: &[Expr],
        st: State,
        loc: &str,
    ) -> R<Flow> {
        let key = self.routine_key(procedure, &st);
        let def = match st.procedures.get(&key).cloned() {
            Some(d) => d,
            None => match self.catalog_routine(&key)? {
                Some(Routine::Procedure(p)) => p,
                _ => {
                    if is_system_procedure(procedure) {
                        self.record(format!("calls system procedure {}", procedure.dotted()));
                        return self.exec_system_call(procedure, args, st);
                    }
                    return Err(Stop::Input(LineageError::MissingRoutine {
                        routine: key,
                        statement: self.where_(),
                    }));
                }
            },
        };
        self.record(format!("calls procedure {}", def.name));
        let mut out = Flow {
            normal: State::dead(&st),
            raised: State::dead(&st),
            jumps: Vec::new(),
        };
        if self.call_depth >= MAX_CALL_DEPTH {
            // BigQuery stops a call chain this deep with an error
            out.raised = st;
            return Ok(out);
        }
        // bind the arguments
        let env = self.base_env();
        let mut scope = BTreeMap::new();
        self.may_raise.set(false);
        let mut arg_vals = Vec::new();
        for (k, (pname, mode)) in def.params.iter().enumerate() {
            let v = match args.get(k) {
                Some(a) if *mode != ParamMode::Out => match self.eval(a, &env, &st) {
                    Ok(v) => v,
                    Err(Stop::Fail {
                        message,
                        intentional,
                    }) => {
                        if !intentional && self.in_handled == 0 {
                            return Err(Stop::Input(LineageError::InvalidScript {
                                statement: self.where_(),
                                message,
                            }));
                        }
                        out.raised = st;
                        return Ok(out);
                    }
                    Err(e) => return Err(e),
                },
                _ => Val::constant("NULL"),
            };
            arg_vals.push(v.clone());
            scope.insert(pname.to_lowercase(), v);
        }
        if self.may_raise.get() {
            self.join_into(&mut out.raised, &st)?;
        }
        let caller_vars = st.vars.clone();
        let mut inner = st;
        inner.vars = vec![scope];
        let saved_source = std::mem::replace(&mut self.source, format!("procedure {}", def.name));
        let saved_stmt = self.current();
        let saved_loops = std::mem::take(&mut self.loops);
        self.ctx.push(format!("{}:{}", saved_stmt.source, loc));
        self.path.push(PathStep {
            kind: "call".to_string(),
            branch: def.name.clone(),
            at: loc.to_string(),
        });
        self.call_depth += 1;
        let saved_handled = self.in_handled;
        if def.exception.is_some() {
            self.in_handled += 1;
        }
        let result = self.exec_block(&def.body, inner, "");
        self.in_handled = saved_handled;
        let result = match (result, &def.exception) {
            (Ok(mut f), Some(handler)) if f.raised.live => {
                let hs = std::mem::replace(&mut f.raised, State::dead(&f.normal));
                self.path.push(PathStep {
                    kind: "exception".to_string(),
                    branch: "handler".to_string(),
                    at: def.name.to_string(),
                });
                let h = self.exec_block(handler, hs, "handler");
                self.path.pop();
                h.and_then(|h| {
                    let mut f = f;
                    self.join_into(&mut f.normal, &h.normal)?;
                    f.raised = h.raised;
                    f.jumps.extend(h.jumps);
                    Ok(f)
                })
            }
            (r, _) => r,
        };
        self.call_depth -= 1;
        self.path.pop();
        self.ctx.pop();
        self.loops = saved_loops;
        self.source = saved_source;
        *self.stmt.borrow_mut() = saved_stmt;
        let f = result?;
        // the procedure ends normally or by RETURN
        let mut end = f.normal;
        for (j, s) in f.jumps {
            if j == Jump::Return {
                self.join_into(&mut end, &s)?;
            }
        }
        // OUT and INOUT parameters go back to the caller's variables
        let restore = |mut s: State, me: &Interp| -> State {
            let callee = s.vars.first().cloned().unwrap_or_default();
            s.vars = caller_vars.clone();
            for (k, (pname, mode)) in def.params.iter().enumerate() {
                if *mode == ParamMode::In {
                    continue;
                }
                if let (Some(Expr::Identifier(var)), Some(v)) =
                    (args.get(k), callee.get(&pname.to_lowercase()))
                {
                    let mut v = v.clone();
                    v.add_i(&s.ctrl);
                    if let Some(slot) = s.var_mut(&var.value) {
                        *slot = v;
                    }
                }
            }
            let _ = me;
            s
        };
        if end.live {
            out.normal = restore(end, self);
        }
        if f.raised.live {
            let r = restore(f.raised, self);
            self.join_into(&mut out.raised, &r)?;
        }
        let _ = arg_vals;
        Ok(out)
    }

    /// `CALL BQ.REFRESH_MATERIALIZED_VIEW(...)` and other system procedures.
    fn exec_system_call(&mut self, procedure: &ObjectName, args: &[Expr], st: State) -> R<Flow> {
        let _ = (procedure, args);
        // system procedures (`BQ.ABORT_SESSION`, `BQ.JOBS.CANCEL`,
        // `BQ.REFRESH_MATERIALIZED_VIEW`, `BQ.REFRESH_EXTERNAL_METADATA_CACHE`) write no column:
        // a materialized view always shows its base tables as they are
        Ok(Flow {
            normal: st.clone(),
            raised: st,
            jumps: Vec::new(),
        })
    }

    /// `(SELECT COUNT(*) FROM t)` of a table the script has not changed: the table.
    pub(crate) fn count_table(&self, e: &Expr, st: &State) -> Option<String> {
        let e = strip_nested(e);
        let Expr::Subquery(q) = e else { return None };
        if q.with.is_some() || !q.pipes.is_empty() || q.limit.is_some() || !q.order_by.is_empty() {
            return None;
        }
        let SetExpr::Select(s) = &q.body else {
            return None;
        };
        if s.where_clause.is_some()
            || s.group_by.is_some()
            || s.having.is_some()
            || s.qualify.is_some()
            || s.from.len() != 1
            || !s.from[0].joins.is_empty()
            || s.projection.len() != 1
        {
            return None;
        }
        let SelectItem::Expr {
            expr: Expr::Function(f),
            ..
        } = &s.projection[0]
        else {
            return None;
        };
        if f.upper_name() != "COUNT"
            || f.args.len() != 1
            || !matches!(f.args[0], FunctionArg::Wildcard)
            || f.over.is_some()
        {
            return None;
        }
        let TableFactor::Table {
            name,
            system_time: None,
            sample: None,
            ..
        } = &s.from[0].relation
        else {
            return None;
        };
        if name.dotted().ends_with('*') {
            return None;
        }
        let key = self.key_of(name, st);
        if !st.unchanged(&key) || key.starts_with("_session.") {
            return None;
        }
        Some(key)
    }

    /// A condition `count op n` on the rows of an unchanged table.
    fn count_fact(&self, e: &Expr, st: &State) -> Option<(String, BinaryOperator, i128)> {
        let Expr::BinaryOp { left, op, right } = strip_nested(e) else {
            return None;
        };
        let Expr::Literal(Literal::Int(n)) = strip_nested(right) else {
            return None;
        };
        let n: i128 = n.trim().parse().ok()?;
        let table = match strip_nested(left) {
            Expr::Identifier(id) => {
                let t = st.count_vars.get(&id.value.to_lowercase())?;
                if !st.unchanged(t) {
                    return None;
                }
                t.clone()
            }
            other => self.count_table(other, st)?,
        };
        Some((table, *op, n))
    }

    /// On this path the table has no rows: neither has anything built from its rows.
    pub(crate) fn assume_empty(&self, st: &mut State, table: &str) -> R<()> {
        let rows = Node::Origin(crate::model::Origin::Rows {
            table: table.to_string(),
        });
        let prune = |slots: &mut BTreeMap<String, Slot>| {
            for s in slots.values_mut() {
                if let Some(t) = &mut s.table {
                    t.groups.retain(|g| !g.rows.d.contains(&rows));
                }
            }
        };
        let mut ext = self.external_slot(table)?;
        if let Some(t) = &mut ext.table {
            t.groups.retain(|g| !g.rows.d.contains(&rows));
        }
        prune(&mut st.slots);
        if let Some(tx) = st.tx.as_mut() {
            prune(tx);
        }
        if !st.slots.contains_key(table) || st.assumed.contains(table) {
            st.assumed.insert(table.to_string());
        }
        // a variable holding the table's row count is 0 and reads no rows
        let counted: Vec<String> = st
            .count_vars
            .iter()
            .filter(|(_, t)| t.as_str() == table)
            .map(|(v, _)| v.clone())
            .collect();
        for name in counted {
            for scope in st.vars.iter_mut().rev() {
                if let Some(v) = scope.get_mut(&name) {
                    v.d.remove(&rows);
                    v.i.remove(&rows);
                    v.dom = crate::model::Dom::constant("0");
                    break;
                }
            }
        }
        st.slots.insert(table.to_string(), ext);
        Ok(())
    }

    pub(crate) fn routine_key(&self, name: &ObjectName, st: &State) -> String {
        let parts = name.parts();
        if parts.len() == 1 {
            let k = parts[0].to_lowercase();
            if st.procedures.contains_key(&k) || st.functions.contains_key(&k) {
                return k;
            }
        }
        let (p, d) = self.current_defaults();
        Catalog::with_defaults(p.as_deref(), d.as_deref()).key(&name.table_name())
    }

    // ------------------------------------------------------------------ dynamic SQL

    fn exec_dynamic(
        &mut self,
        sql: &Expr,
        into: &[Ident],
        using: &[ExprWithAlias],
        st: State,
        loc: &str,
        line: usize,
    ) -> R<Flow> {
        let mut out = Flow {
            normal: State::dead(&st),
            raised: State::dead(&st),
            jumps: Vec::new(),
        };
        let env = self.base_env();
        self.may_raise.set(false);
        let text_val = self.eval(sql, &env, &st).map_err(|e| match e {
            Stop::Fail { message, .. } => Stop::Input(LineageError::InvalidScript {
                statement: self.where_(),
                message,
            }),
            other => other,
        })?;
        let mut params: Vec<(String, Val)> = Vec::new();
        for (k, u) in using.iter().enumerate() {
            let v = self.eval(&u.expr, &env, &st)?;
            let name = match &u.alias {
                Some(a) => a.value.to_lowercase(),
                None => format!("__kumo_p{}", k + 1),
            };
            params.push((name, v));
        }
        if self.may_raise.get() {
            self.join_into(&mut out.raised, &st)?;
        }
        // the texts it can run: constants known now, or the SQL child jobs ran
        let texts: Vec<String> = match text_val.dom.consts() {
            Some(c) if !c.iter().any(|t| t == "NULL") => {
                let mut texts = Vec::new();
                for t in c {
                    match crate::fold::string_value(t) {
                        Some(s) => texts.push(s),
                        None => texts.clear(),
                    }
                }
                if texts.len() != c.len() {
                    self.child_job_texts(line)?
                } else {
                    texts
                }
            }
            _ => self.child_job_texts(line)?,
        };
        self.record(format!(
            "EXECUTE IMMEDIATE of {} statement text(s)",
            texts.len()
        ));
        let saved_source = self.source.clone();
        let saved_stmt = self.current();
        for (n, text) in texts.iter().enumerate() {
            let renamed = rename_positional(text);
            let stmts = self.parse_cached(
                &renamed,
                &format!("the SQL EXECUTE IMMEDIATE runs at {}", self.where_()),
            )?;
            let mut s = st.clone();
            s.ctrl.extend(text_val.all());
            self.params.push(params.clone());
            self.source = format!("dynamic sql at {}:{}", saved_source, loc);
            self.ctx.push(format!("{}:{}#{}", saved_source, loc, n));
            self.path.push(PathStep {
                kind: "execute_immediate".to_string(),
                branch: format!("text {}", n + 1),
                at: loc.to_string(),
            });
            let result = if into.is_empty() {
                self.exec_block(&stmts, s, "")
            } else {
                self.exec_into(&stmts, into, s)
            };
            self.path.pop();
            self.ctx.pop();
            self.params.pop();
            self.source = saved_source.clone();
            *self.stmt.borrow_mut() = saved_stmt.clone();
            let f = result?;
            self.join_into(&mut out.normal, &f.normal)?;
            self.join_into(&mut out.raised, &f.raised)?;
            out.jumps.extend(f.jumps);
        }
        out.normal.ctrl = st.ctrl.clone();
        Ok(out)
    }

    /// `EXECUTE IMMEDIATE '<query>' INTO a, b`: the query's row goes into the variables.
    fn exec_into(&mut self, stmts: &[Statement], into: &[Ident], st: State) -> R<Flow> {
        let q = match stmts {
            [Statement::Query(q)] => q.clone(),
            _ => {
                return Err(Stop::Input(LineageError::InvalidScript {
                    statement: self.where_(),
                    message: "EXECUTE IMMEDIATE ... INTO runs a statement that is not a query"
                        .to_string(),
                }))
            }
        };
        self.may_raise.set(false);
        let env = self.base_env();
        let rel = self.eval_query(&q, &env, &st)?;
        let mut s = st.clone();
        for (k, var) in into.iter().enumerate() {
            let mut v: Option<Val> = None;
            for r in &rel.rows {
                let mut x = r.vals.get(k).cloned().unwrap_or_default();
                x.add_i(&r.rows.i);
                v = Some(match v {
                    Some(p) => p.join(&x),
                    None => x,
                });
            }
            let mut v = v.unwrap_or_else(Val::empty_null);
            if !self.at_least_one_row(&q) {
                v.dom = v.dom.join(&Dom::constant("NULL"));
            }
            v.add_i(&s.ctrl);
            match s.var_mut(&var.value) {
                Some(slot) => *slot = v,
                None => {
                    return Err(self.fail(format!("variable {} is not declared", var.value)));
                }
            }
        }
        self.note_may_raise();
        Ok(Flow {
            normal: s,
            raised: st,
            jumps: Vec::new(),
        })
    }

    /// The SQL the child jobs of this script ran for the `EXECUTE IMMEDIATE` at `line`.
    fn child_job_texts(&self, line: usize) -> R<Vec<String>> {
        let parents: std::collections::BTreeSet<&str> = self
            .catalog
            .child_jobs
            .iter()
            .map(|c| c.parent_job_id.as_str())
            .collect();
        let only = if parents.len() == 1 {
            parents.iter().next().map(|p| p.to_string())
        } else {
            None
        };
        let Some(job) = self.job_id.clone().or(only) else {
            return Err(Stop::Input(LineageError::MissingChildJobs {
                parent_job: "(the job that ran this script: none was given)".to_string(),
                statement: self.where_(),
            }));
        };
        let job = &job;
        let children: Vec<&crate::catalog::ChildJob> = self
            .catalog
            .child_jobs
            .iter()
            .filter(|c| c.parent_job_id == *job)
            .collect();
        // by stack frame when exported
        let framed: Vec<String> = children
            .iter()
            .filter(|c| c.statement_line == Some(line))
            .map(|c| c.query.clone())
            .collect();
        if !framed.is_empty() {
            return Ok(framed);
        }
        // otherwise the children whose SQL is not one of the script's own statements
        let own = self.own_statements.borrow();
        let mut dynamic: Vec<String> = Vec::new();
        for c in children.iter().filter(|c| c.statement_line.is_none()) {
            let parsed = parse_any(&c.query);
            let is_static = match &parsed {
                Some(stmts) => stmts.len() == 1 && own.iter().any(|o| *o == stmts[0]),
                None => false,
            };
            if !is_static {
                dynamic.push(c.query.clone());
            }
        }
        if !dynamic.is_empty() && self.dynamic_sites.get() <= 1 {
            return Ok(dynamic);
        }
        Err(Stop::Input(LineageError::MissingChildJobs {
            parent_job: job.clone(),
            statement: self.where_(),
        }))
    }

    pub(crate) fn parse_cached(&self, text: &str, what: &str) -> R<Rc<Vec<Statement>>> {
        if let Some(p) = self.parsed.borrow().get(text) {
            return Ok(p.clone());
        }
        let stmts = kumosql_sql::parser::parse_statements_strict(text)
            .or_else(|_| kumosql_sql::parse_statements(text))
            .map_err(|e| {
                Stop::Input(LineageError::Parse {
                    what: what.to_string(),
                    message: e.to_string(),
                })
            })?;
        let rc = Rc::new(stmts);
        self.parsed
            .borrow_mut()
            .insert(text.to_string(), rc.clone());
        Ok(rc)
    }
}

#[derive(Clone, Copy)]
enum LoopKind<'a> {
    Loop,
    While(&'a Expr),
    Repeat(&'a Expr),
}

fn is_system_procedure(name: &ObjectName) -> bool {
    name.parts()
        .first()
        .is_some_and(|p| p.eq_ignore_ascii_case("BQ"))
}

/// Whether `count op n` being `holds` leaves only a count of 0.
pub(crate) fn empty_when(op: BinaryOperator, n: i128, holds: bool) -> bool {
    let test = |c: i128| -> bool {
        let r = match op {
            BinaryOperator::Gt => c > n,
            BinaryOperator::GtEq => c >= n,
            BinaryOperator::Lt => c < n,
            BinaryOperator::LtEq => c <= n,
            BinaryOperator::Eq => c == n,
            BinaryOperator::NotEq => c != n,
            _ => return true,
        };
        r == holds
    };
    if !matches!(
        op,
        BinaryOperator::Gt
            | BinaryOperator::GtEq
            | BinaryOperator::Lt
            | BinaryOperator::LtEq
            | BinaryOperator::Eq
            | BinaryOperator::NotEq
    ) {
        return false;
    }
    test(0) && (1..=n.max(0) + 2).all(|c| !test(c))
}

/// Whether statements can leave the block they are in other than by falling through.
pub(crate) fn may_jump(stmts: &[Statement]) -> bool {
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

pub(crate) fn strip_nested(e: &Expr) -> &Expr {
    match e {
        Expr::Nested(x) => strip_nested(x),
        other => other,
    }
}

pub(crate) fn parse_any(text: &str) -> Option<Vec<Statement>> {
    kumosql_sql::parser::parse_statements_strict(text)
        .or_else(|_| kumosql_sql::parse_statements(text))
        .ok()
}

/// `?` placeholders renamed `@__kumo_p1`, `@__kumo_p2`, ... in order.
fn rename_positional(text: &str) -> String {
    let tokens = match kumosql_sql::tokenize(text) {
        Ok(t) => t,
        Err(_) => return text.to_string(),
    };
    let mut out = String::new();
    let mut last = 0;
    let mut n = 0;
    for t in &tokens {
        let span = t.span;
        let piece = &text[span.start..span.end];
        if piece == "?" {
            n += 1;
            out.push_str(&text[last..span.start]);
            out.push_str(&format!("@__kumo_p{n}"));
            last = span.end;
        }
    }
    out.push_str(&text[last..]);
    out
}

pub(crate) fn statement_kind(s: &Statement) -> String {
    match s {
        Statement::Query(_) => "select".into(),
        Statement::CreateTable(ct) => {
            if let Some(copy) = &ct.copy {
                match copy.kind {
                    CopyKind::Like => "create_table_like".into(),
                    CopyKind::Copy => "create_table_copy".into(),
                    CopyKind::Clone => {
                        if ct.kind == TableKind::Snapshot {
                            "create_snapshot_table".into()
                        } else {
                            "create_table_clone".into()
                        }
                    }
                }
            } else if ct.kind == TableKind::External {
                "create_external_table".into()
            } else if ct.query.is_some() {
                "create_table_as".into()
            } else {
                "create_table".into()
            }
        }
        Statement::CreateView(v) => {
            if v.materialized {
                "create_materialized_view".into()
            } else {
                "create_view".into()
            }
        }
        Statement::CreateFunction(_) => "create_function".into(),
        Statement::CreateTableFunction(_) => "create_table_function".into(),
        Statement::CreateProcedure(_) => "create_procedure".into(),
        Statement::CreateSchema(_) => "create_schema".into(),
        Statement::Insert(_) => "insert".into(),
        Statement::Update(_) => "update".into(),
        Statement::Delete(_) => "delete".into(),
        Statement::Merge(_) => "merge".into(),
        Statement::Drop(_) => "drop".into(),
        Statement::AlterTable(_) => "alter_table".into(),
        Statement::Truncate { .. } => "truncate".into(),
        Statement::Declare { .. } => "declare".into(),
        Statement::Set { .. } => "set".into(),
        Statement::BeginEnd { .. } => "begin".into(),
        Statement::If { .. } => "if".into(),
        Statement::Case { .. } => "case".into(),
        Statement::Loop { .. } => "loop".into(),
        Statement::While { .. } => "while".into(),
        Statement::ForIn { .. } => "for".into(),
        Statement::Repeat { .. } => "repeat".into(),
        Statement::Control { .. } => "control".into(),
        Statement::Return => "return".into(),
        Statement::Raise { .. } => "raise".into(),
        Statement::Call { .. } => "call".into(),
        Statement::ExecuteImmediate { .. } => "execute_immediate".into(),
        Statement::Assert { .. } => "assert".into(),
        Statement::Transaction(_) => "transaction".into(),
        Statement::ExportData(_) => "export_data".into(),
        Statement::LoadData(_) => "load_data".into(),
        Statement::Raw(text) => {
            let first: Vec<String> = text
                .split_whitespace()
                .take(3)
                .map(|w| w.to_lowercase())
                .collect();
            first.join("_")
        }
    }
}

pub(crate) fn function_def(f: &CreateFunction) -> FunctionDef {
    match &f.body {
        FunctionBody::Expr(e) => FunctionDef::Sql {
            params: f.params.iter().map(|p| p.name.value.clone()).collect(),
            body: Rc::new(e.clone()),
        },
        _ => FunctionDef::Opaque,
    }
}

pub(crate) fn table_function_def(f: &CreateTableFunction) -> FunctionDef {
    FunctionDef::Table {
        params: f
            .params
            .iter()
            .map(|p| {
                (
                    p.name.value.clone(),
                    matches!(p.param_type, ParamType::Table(_) | ParamType::AnyTable),
                )
            })
            .collect(),
        query: Rc::new((*f.query).clone()),
    }
}

pub(crate) fn proc_def(key: &str, p: &CreateProcedure) -> ProcDef {
    ProcDef {
        name: key.to_string(),
        params: p
            .params
            .iter()
            .map(|x| (x.name.value.clone(), x.mode.unwrap_or(ParamMode::In)))
            .collect(),
        body: Rc::new(p.body.clone()),
        exception: p.exception.as_ref().map(|e| Rc::new(e.clone())),
    }
}

/// Narrow the script variables a branch condition compares, on that branch.
fn refine_vars(st: &mut State, cond: &Expr, positive: bool) {
    for (target, fact) in crate::expr::cond_facts(cond, positive) {
        let Expr::Identifier(id) = strip_nested(target) else {
            continue;
        };
        let name = id.value.to_lowercase();
        for scope in st.vars.iter_mut().rev() {
            if let Some(v) = scope.get_mut(&name) {
                v.dom = fact.apply(&v.dom);
                break;
            }
        }
    }
}
