//! The interpreter's state: every table as a list of row groups, views as their definitions,
//! script variables, and the snapshot of an open transaction.
//!
//! A state describes every execution that can reach one program point. Joining two states
//! (after an `IF`, around a loop) keeps everything either can hold, so a table that one path
//! drops and another keeps is "possibly absent" and keeps its rows.

use std::collections::BTreeMap;
use std::rc::Rc;

use kumosql_sql::ast::{DataType, Expr, Query};

use crate::model::Val;

/// Rows of a table written by one statement (or the rows that existed before the script).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RowGroup {
    pub id: u64,
    /// The column values, by lower-cased column name.
    pub cols: BTreeMap<String, Val>,
    /// Where the rows themselves come from (`d`) and what decides they exist (`i`).
    pub rows: Val,
    /// For the rows a table held before the script when its columns are not known: the table
    /// whose columns any other name reads.
    pub open: Option<String>,
    /// Key facts `(column, table, table column)`: in every row the column is NULL or equals the
    /// table column in some row of that table (as the script found the table: the fact is
    /// used only while the script has not written the table).
    pub keys: std::collections::BTreeSet<(String, String, String)>,
    /// Anti-key facts `(column, table, table column)`: in every row the column is NULL or
    /// equals the table column in no row of that table (used only while the script has not
    /// written the table).
    pub anti: std::collections::BTreeSet<(String, String, String)>,
}

impl RowGroup {
    /// Forget the key facts about a column whose values change.
    pub fn forget_keys(&mut self, col: &str) {
        self.keys.retain(|k| k.0 != col);
        self.anti.retain(|k| k.0 != col);
    }

    pub fn col(&self, name: &str) -> Option<Val> {
        let key = name.to_lowercase();
        if let Some(v) = self.cols.get(&key) {
            return Some(v.clone());
        }
        self.open.as_ref().map(|t| {
            Val::origin(crate::model::Origin::Column {
                table: t.clone(),
                path: vec![key],
            })
        })
    }

    pub fn absorb(&mut self, other: &RowGroup) -> bool {
        let mut changed = false;
        for (k, v) in &other.cols {
            match self.cols.get_mut(k) {
                Some(mine) => changed |= mine.absorb(v),
                None => {
                    self.cols.insert(k.clone(), v.clone());
                    changed = true;
                }
            }
        }
        changed |= self.rows.absorb(&other.rows);
        let keys: std::collections::BTreeSet<(String, String, String)> =
            self.keys.intersection(&other.keys).cloned().collect();
        if keys != self.keys {
            self.keys = keys;
            changed = true;
        }
        let anti: std::collections::BTreeSet<(String, String, String)> =
            self.anti.intersection(&other.anti).cloned().collect();
        if anti != self.anti {
            self.anti = anti;
            changed = true;
        }
        changed
    }
}

/// A column of a table: its name as written and its `DEFAULT`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ColMeta {
    pub name: String,
    pub data_type: Option<DataType>,
    pub default: Option<Rc<Expr>>,
}

impl ColMeta {
    pub fn named(name: &str) -> ColMeta {
        ColMeta {
            name: name.to_string(),
            data_type: None,
            default: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TableKind {
    Table,
    Temp,
    External,
    Snapshot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TableObj {
    pub kind: TableKind,
    /// `None`: a table that existed before the script whose columns are not known.
    pub columns: Option<Vec<ColMeta>>,
    pub groups: Vec<RowGroup>,
    /// Every row group the table has held, for `FOR SYSTEM_TIME AS OF`.
    pub history: Vec<RowGroup>,
    /// The table existed before the script (its own rows are an [`crate::model::Origin`]).
    pub preexisting: bool,
    /// For an external table: the files it reads.
    pub uris: Option<String>,
}

impl TableObj {
    pub fn col_meta(&self, name: &str) -> Option<&ColMeta> {
        self.columns
            .as_ref()?
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(name))
    }

    pub fn has_column(&self, name: &str) -> bool {
        match &self.columns {
            Some(c) => c.iter().any(|m| m.name.eq_ignore_ascii_case(name)),
            None => true,
        }
    }

    /// Replace the rows; the old ones stay in the history.
    pub fn set_groups(&mut self, groups: Vec<RowGroup>) {
        self.groups = groups;
        self.record_history();
    }

    pub fn record_history(&mut self) {
        for g in &self.groups {
            match self.history.iter_mut().find(|h| h.id == g.id) {
                Some(h) => {
                    h.absorb(g);
                }
                None => self.history.push(g.clone()),
            }
        }
    }

    pub fn add_group(&mut self, group: RowGroup) {
        match self.groups.iter_mut().find(|g| g.id == group.id) {
            Some(g) => {
                g.absorb(&group);
            }
            None => self.groups.push(group),
        }
        self.record_history();
    }

    pub fn join(&mut self, other: &TableObj) {
        match (&mut self.columns, &other.columns) {
            (Some(mine), Some(theirs)) => {
                for c in theirs {
                    if !mine.iter().any(|m| m.name.eq_ignore_ascii_case(&c.name)) {
                        mine.push(c.clone());
                    }
                }
            }
            (mine @ None, Some(theirs)) => *mine = Some(theirs.clone()),
            _ => {}
        }
        for g in &other.groups {
            match self.groups.iter_mut().find(|m| m.id == g.id) {
                Some(m) => {
                    m.absorb(g);
                }
                None => self.groups.push(g.clone()),
            }
        }
        for g in &other.history {
            match self.history.iter_mut().find(|m| m.id == g.id) {
                Some(m) => {
                    m.absorb(g);
                }
                None => self.history.push(g.clone()),
            }
        }
        self.preexisting |= other.preexisting;
        if self.uris.is_none() {
            self.uris = other.uris.clone();
        }
    }
}

/// A view: its query, evaluated against the state of the tables it reads when it is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ViewObj {
    pub name: String,
    pub query: Rc<Query>,
    /// Column names given in `CREATE VIEW v (a, b)`.
    pub columns: Vec<String>,
    pub default_project: Option<String>,
    pub default_dataset: Option<String>,
}

/// What a name holds on the paths that reach a program point.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Slot {
    pub table: Option<TableObj>,
    pub views: Vec<ViewObj>,
    /// On some path the name holds nothing.
    pub absent: bool,
}

impl Slot {
    pub fn table(obj: TableObj) -> Slot {
        Slot {
            table: Some(obj),
            views: Vec::new(),
            absent: false,
        }
    }

    pub fn view(view: ViewObj) -> Slot {
        Slot {
            table: None,
            views: vec![view],
            absent: false,
        }
    }

    pub fn absent() -> Slot {
        Slot {
            table: None,
            views: Vec::new(),
            absent: true,
        }
    }

    pub fn exists(&self) -> bool {
        self.table.is_some() || !self.views.is_empty()
    }

    pub fn join(&mut self, other: &Slot) {
        match (&mut self.table, &other.table) {
            (Some(a), Some(b)) => a.join(b),
            (a @ None, Some(b)) => *a = Some(b.clone()),
            _ => {}
        }
        for v in &other.views {
            if !self.views.contains(v) {
                self.views.push(v.clone());
            }
        }
        self.absent |= other.absent;
    }
}

/// A user function the script defines (or the catalog gives).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FunctionDef {
    /// A SQL function: parameter names and body.
    Sql { params: Vec<String>, body: Rc<Expr> },
    /// A function whose body is not SQL (JavaScript, Python, remote): its value is computed
    /// from all of its arguments.
    Opaque,
    /// A SQL table function: parameter names (with whether each is a `TABLE` parameter) and
    /// query.
    Table {
        params: Vec<(String, bool)>,
        query: Rc<Query>,
    },
}

/// A procedure: parameters `(name, mode)` and body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProcDef {
    pub name: String,
    pub params: Vec<(String, kumosql_sql::ast::ParamMode)>,
    pub body: Rc<Vec<kumosql_sql::ast::Statement>>,
    pub exception: Option<Rc<Vec<kumosql_sql::ast::Statement>>>,
}

/// The state at one program point, over every path that reaches it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct State {
    /// Some execution reaches this point.
    pub live: bool,
    pub slots: BTreeMap<String, Slot>,
    /// Variable scopes, innermost last; names lower-cased.
    pub vars: Vec<BTreeMap<String, Val>>,
    pub functions: BTreeMap<String, Rc<FunctionDef>>,
    pub procedures: BTreeMap<String, Rc<ProcDef>>,
    /// The tables as they were when the open transaction began.
    pub tx: Option<BTreeMap<String, Slot>>,
    /// Control dependence: what decided that execution reached this point.
    pub ctrl: crate::model::Nodes,
    /// Variables holding `(SELECT COUNT(*) FROM t)` of a table the script has not changed.
    pub count_vars: BTreeMap<String, String>,
    /// Keys whose slot holds only what an emptiness assumption pruned: the script has not
    /// written them.
    pub assumed: std::collections::BTreeSet<String>,
}

impl State {
    /// The script has not written this key on this path.
    pub fn unchanged(&self, key: &str) -> bool {
        !self.slots.contains_key(key) || self.assumed.contains(key)
    }

    pub fn start() -> State {
        State {
            live: true,
            slots: BTreeMap::new(),
            vars: vec![BTreeMap::new()],
            functions: BTreeMap::new(),
            procedures: BTreeMap::new(),
            tx: None,
            ctrl: Default::default(),
            count_vars: BTreeMap::new(),
            assumed: Default::default(),
        }
    }

    /// A point no execution reaches.
    pub fn dead(like: &State) -> State {
        State {
            live: false,
            slots: BTreeMap::new(),
            vars: like.vars.iter().map(|_| BTreeMap::new()).collect(),
            functions: BTreeMap::new(),
            procedures: BTreeMap::new(),
            tx: None,
            ctrl: Default::default(),
            count_vars: BTreeMap::new(),
            assumed: Default::default(),
        }
    }

    pub fn join(&mut self, other: &State) {
        if !other.live {
            return;
        }
        if !self.live {
            *self = other.clone();
            return;
        }
        // the interpreter aligns both sides first (a name one side never touched holds what
        // exists outside the script), so a key missing here is only ever an aligned no-op
        for (k, s) in &other.slots {
            match self.slots.get_mut(k) {
                Some(mine) => mine.join(s),
                None => {
                    self.slots.insert(k.clone(), s.clone());
                }
            }
        }
        // scopes: join variables present on both sides by position
        let depth = self.vars.len().max(other.vars.len());
        self.vars.resize(depth, BTreeMap::new());
        for (i, scope) in other.vars.iter().enumerate() {
            for (k, v) in scope {
                match self.vars[i].get_mut(k) {
                    Some(mine) => {
                        mine.absorb(v);
                    }
                    None => {
                        self.vars[i].insert(k.clone(), v.clone());
                    }
                }
            }
        }
        for (k, f) in &other.functions {
            self.functions.entry(k.clone()).or_insert_with(|| f.clone());
        }
        for (k, p) in &other.procedures {
            self.procedures
                .entry(k.clone())
                .or_insert_with(|| p.clone());
        }
        match (&mut self.tx, &other.tx) {
            (Some(a), Some(b)) => {
                for (k, s) in b.iter() {
                    match a.get_mut(k) {
                        Some(m) => m.join(s),
                        None => {
                            a.insert(k.clone(), s.clone());
                        }
                    }
                }
            }
            (a @ None, Some(b)) => *a = Some(b.clone()),
            _ => {}
        }
        self.ctrl.extend(other.ctrl.iter().cloned());
        self.count_vars
            .retain(|k, v| other.count_vars.get(k) == Some(v));
    }

    pub fn var(&self, name: &str) -> Option<&Val> {
        let key = name.to_lowercase();
        self.vars.iter().rev().find_map(|s| s.get(&key))
    }

    pub fn var_mut(&mut self, name: &str) -> Option<&mut Val> {
        let key = name.to_lowercase();
        self.vars.iter_mut().rev().find_map(|s| s.get_mut(&key))
    }

    pub fn declare(&mut self, name: &str, val: Val) {
        let key = name.to_lowercase();
        if let Some(scope) = self.vars.last_mut() {
            scope.insert(key, val);
        }
    }
}
