//! What each statement without control flow of its own does to the state: DDL, DML, `MERGE`,
//! `ALTER TABLE`, `LOAD DATA`, variables, transactions.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use kumosql_sql::ast::*;

use crate::catalog::LineageError;
use crate::expr::{Env, Tri};
use crate::interp::{function_def, proc_def, strip_nested, table_function_def, Interp, Stop, R};
use crate::model::{Dom, Node, Nodes, Origin, Shape, Val};
use crate::rel::{ARow, Relation, Schema};
use crate::state::{ColMeta, RowGroup, Slot, State, TableKind as TKind, TableObj, ViewObj};

/// Whether a name holds a table or view before a statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Existence {
    Surely,
    Maybe,
    Not,
    /// Not described by any record and not touched by the script.
    Unknown,
}

impl Interp {
    pub(crate) fn apply(&mut self, s: &Statement, st: State) -> R<State> {
        match s {
            Statement::Query(q) => {
                self.record("query: writes no table");
                let env = self.base_env();
                self.eval_query(q, &env, &st)?;
                Ok(st)
            }
            Statement::CreateTable(ct) => self.exec_create_table(ct, st),
            Statement::CreateView(v) => self.exec_create_view(v, st),
            Statement::CreateFunction(f) => {
                let mut st = st;
                let key = self.function_key(&f.name, f.temporary);
                if f.if_not_exists && st.functions.contains_key(&key) {
                    self.record(format!("function {key} already exists"));
                    return Ok(st);
                }
                st.functions.insert(key.clone(), Rc::new(function_def(f)));
                self.record(format!("defines function {key}"));
                Ok(st)
            }
            Statement::CreateTableFunction(f) => {
                let mut st = st;
                let key = self.function_key(&f.name, f.temporary);
                if f.if_not_exists && st.functions.contains_key(&key) {
                    self.record(format!("table function {key} already exists"));
                    return Ok(st);
                }
                st.functions
                    .insert(key.clone(), Rc::new(table_function_def(f)));
                self.record(format!("defines table function {key}"));
                Ok(st)
            }
            Statement::CreateProcedure(p) => {
                let mut st = st;
                let key = self.function_key(&p.name, false);
                if p.if_not_exists && st.procedures.contains_key(&key) {
                    self.record(format!("procedure {key} already exists"));
                    return Ok(st);
                }
                st.procedures
                    .insert(key.clone(), Rc::new(proc_def(&key, p)));
                self.record(format!("defines procedure {key}"));
                Ok(st)
            }
            Statement::CreateSchema(c) => {
                self.record(format!("creates dataset {}", c.name.dotted()));
                Ok(st)
            }
            Statement::Insert(i) => self.exec_insert(i, st),
            Statement::Update(u) => self.exec_update(u, st),
            Statement::Delete(d) => self.exec_delete(d, st),
            Statement::Merge(m) => self.exec_merge(m, st),
            Statement::Drop(d) => self.exec_drop(d, st),
            Statement::AlterTable(a) => self.exec_alter(a, st),
            Statement::Truncate { name } => {
                let mut st = st;
                let (key, mut t) = self.target_table(name, &st)?;
                t.set_groups(Vec::new());
                self.record(format!("truncates {key}: its rows stop contributing"));
                self.store_table(&mut st, &key, t);
                Ok(st)
            }
            Statement::Declare {
                names,
                data_type: _,
                default,
            } => {
                let mut st = st;
                let mut v = match default {
                    Some(e) => {
                        let env = self.base_env();
                        self.eval(e, &env, &st)?
                    }
                    None => Val::constant("NULL"),
                };
                v.add_i(&st.ctrl);
                let counted = default.as_ref().and_then(|e| self.count_table(e, &st));
                for n in names {
                    st.declare(&n.value, v.clone());
                    match &counted {
                        Some(t) => {
                            st.count_vars.insert(n.value.to_lowercase(), t.clone());
                        }
                        None => {
                            st.count_vars.remove(&n.value.to_lowercase());
                        }
                    }
                }
                self.record(format!(
                    "declares {}",
                    names
                        .iter()
                        .map(|n| n.value.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
                Ok(st)
            }
            Statement::Set { targets, value } => self.exec_set(targets, value, st),
            Statement::Raise { message } => {
                let env = self.base_env();
                if let Some(m) = message {
                    self.eval(m, &env, &st)?;
                }
                Err(Stop::Fail {
                    message: "RAISE".to_string(),
                    intentional: true,
                })
            }
            Statement::Assert {
                condition,
                description,
            } => {
                let env = self.base_env();
                if let Some(d) = description {
                    self.eval(d, &env, &st)?;
                }
                let (_, t) = self.truth(condition, &env, &st)?;
                self.record("assertion");
                match t {
                    Tri::True => Ok(st),
                    Tri::False => Err(Stop::Fail {
                        message: "ASSERT is always false".to_string(),
                        intentional: true,
                    }),
                    Tri::Maybe => {
                        self.note_may_raise();
                        Ok(st)
                    }
                }
            }
            Statement::Transaction(kind) => {
                let mut st = st;
                match kind {
                    TransactionKind::Begin => {
                        if st.tx.is_some() {
                            return Err(self.fail("a transaction is already open"));
                        }
                        st.tx = Some(st.slots.clone());
                        self.record("begins a transaction");
                    }
                    TransactionKind::Commit => {
                        if st.tx.take().is_none() {
                            return Err(self.fail("COMMIT without an open transaction"));
                        }
                        self.record("commits the transaction");
                    }
                    TransactionKind::Rollback => match st.tx.take() {
                        Some(snapshot) => {
                            st.slots = snapshot;
                            self.record("rolls back the transaction: its writes stop contributing");
                        }
                        None => return Err(self.fail("ROLLBACK without an open transaction")),
                    },
                }
                Ok(st)
            }
            Statement::ExportData(e) => {
                let env = self.base_env();
                self.eval_query(&e.query, &env, &st)?;
                self.record("exports query results to files: writes no table");
                Ok(st)
            }
            Statement::LoadData(l) => self.exec_load(l, st),
            Statement::Raw(text) => self.exec_raw(text, st),
            // statements with control flow are run by the interpreter itself
            other => Err(Stop::Input(LineageError::InvalidScript {
                statement: self.where_(),
                message: format!(
                    "{} reached the simple-statement path",
                    crate::interp::statement_kind(other)
                ),
            })),
        }
    }

    // ------------------------------------------------------------------ names

    fn function_key(&self, name: &ObjectName, temporary: bool) -> String {
        let parts = name.parts();
        if temporary || parts.len() == 1 {
            return parts.last().cloned().unwrap_or_default().to_lowercase();
        }
        let (p, d) = self
            .defaults
            .borrow()
            .last()
            .cloned()
            .unwrap_or((None, None));
        crate::catalog::Catalog::with_defaults(p.as_deref(), d.as_deref()).key(&name.table_name())
    }

    fn existence(&self, key: &str, st: &State) -> Existence {
        match st.slots.get(key) {
            Some(s) if s.exists() && !s.absent => Existence::Surely,
            Some(s) if s.exists() => Existence::Maybe,
            Some(_) => Existence::Not,
            None if key.starts_with("_session.") => Existence::Not,
            None if self.externally_known(key) => Existence::Surely,
            None => Existence::Unknown,
        }
    }

    /// The table a DML statement writes, as it is now.
    fn target_table(&self, name: &ObjectName, st: &State) -> R<(String, TableObj)> {
        let key = self.key_of(name, st);
        let slot = self.slot(&key, st)?;
        if slot.absent || !slot.views.is_empty() {
            // on some path the name is not a table: the statement fails there
            self.note_may_raise();
        }
        match slot.table {
            Some(t) => {
                if t.kind == TKind::External {
                    return Err(
                        self.fail(format!("{key} is an external table: DML cannot change it"))
                    );
                }
                Ok((key, t))
            }
            None => Err(self.fail(format!("table {key} does not exist"))),
        }
    }

    fn store_table(&mut self, st: &mut State, key: &str, t: TableObj) {
        st.assumed.remove::<str>(key.as_ref());
        st.slots.insert(key.to_string(), Slot::table(t));
        self.touched.insert(key.to_string());
    }

    fn needs_columns(&self, key: &str, what: &str) -> Stop {
        Stop::Input(LineageError::MissingTableSchema {
            table: key.to_string(),
            needed_for: what.to_string(),
            statement: self.where_(),
        })
    }

    // ------------------------------------------------------------------ CREATE

    fn exec_create_table(&mut self, ct: &CreateTable, mut st: State) -> R<State> {
        let key = self.create_key_pub(&ct.name, ct.temporary);
        let existence = self.existence(&key, &st);
        if ct.or_replace && ct.if_not_exists {
            return Err(self.fail("OR REPLACE and IF NOT EXISTS together"));
        }
        if !ct.or_replace {
            match (existence, ct.if_not_exists) {
                (Existence::Surely, true) => {
                    self.record(format!("{key} already exists: unchanged"));
                    return Ok(st);
                }
                (Existence::Surely, false) => {
                    return Err(self.fail(format!("{key} already exists")));
                }
                (Existence::Maybe, false) => self.note_may_raise(),
                _ => {}
            }
        }
        let kind = if ct.temporary || key.starts_with("_session.") {
            TKind::Temp
        } else {
            match ct.kind {
                TableKind::External => TKind::External,
                TableKind::Snapshot => TKind::Snapshot,
                TableKind::Table => TKind::Table,
            }
        };
        let table = if kind == TKind::External {
            self.external_table(ct, &key)?
        } else if let Some(copy) = &ct.copy {
            self.copied_table(ct, copy, &key, kind, &st)?
        } else if let Some(q) = &ct.query {
            let env = self.base_env();
            let rel = self.eval_query(q, &env, &st)?;
            let names: Vec<String> = if ct.columns.is_empty() {
                rel.schema.names()
            } else {
                if ct.columns.len() != rel.schema.names().len() {
                    return Err(self.fail(format!(
                        "{key} lists {} columns but its query returns {}",
                        ct.columns.len(),
                        rel.schema.names().len()
                    )));
                }
                ct.columns.iter().map(|c| c.name.value.clone()).collect()
            };
            for (k, n) in names.iter().enumerate() {
                if n.is_empty() {
                    return Err(self.fail(format!("column {} of {key} has no name", k + 1)));
                }
                if names[..k].iter().any(|m| m.eq_ignore_ascii_case(n)) {
                    return Err(self.fail(format!("{key} has two columns named {n}")));
                }
            }
            let metas: Vec<ColMeta> = if ct.columns.is_empty() {
                names.iter().map(|n| ColMeta::named(n)).collect()
            } else {
                ct.columns.iter().map(col_meta).collect()
            };
            let mut t = TableObj {
                kind,
                columns: Some(metas),
                groups: Vec::new(),
                history: Vec::new(),
                preexisting: false,
                uris: None,
            };
            let visible = visible_indices(&rel.schema);
            let mapping: Vec<(String, usize)> =
                names.iter().cloned().zip(visible.iter().copied()).collect();
            let groups = self.rows_to_groups(&key, &mapping, &[], &rel.rows, "create", &st)?;
            t.set_groups(groups);
            t
        } else {
            if ct.columns.is_empty() {
                return Err(self.fail(format!("CREATE TABLE {key} gives no columns")));
            }
            let mut t = TableObj {
                kind,
                columns: Some(ct.columns.iter().map(col_meta).collect()),
                groups: Vec::new(),
                history: Vec::new(),
                preexisting: false,
                uris: None,
            };
            t.record_history();
            t
        };
        let mut slot = Slot::table(table);
        if !ct.or_replace
            && ct.if_not_exists
            && matches!(existence, Existence::Maybe | Existence::Unknown)
        {
            // created only on the paths where it did not exist
            let old = self.slot(&key, &st)?;
            slot.join(&Slot {
                absent: false,
                ..old
            });
        }
        let effect =
            if ct.or_replace && existence != Existence::Not && existence != Existence::Unknown {
                "replaces"
            } else {
                "creates"
            };
        self.record(format!("{effect} {key}"));
        st.assumed.remove::<str>(key.as_ref());
        st.slots.insert(key.clone(), slot);
        self.touched.insert(key);
        Ok(st)
    }

    pub(crate) fn create_key_pub(&self, name: &ObjectName, temporary: bool) -> String {
        let t = name.table_name();
        if temporary
            || (t.project.is_none()
                && t.dataset
                    .as_deref()
                    .is_some_and(|d| d.eq_ignore_ascii_case("_session")))
        {
            return format!("_session.{}", t.name.to_lowercase());
        }
        let (p, d) = self
            .defaults
            .borrow()
            .last()
            .cloned()
            .unwrap_or((None, None));
        crate::catalog::Catalog::with_defaults(p.as_deref(), d.as_deref()).key(&t)
    }

    fn external_table(&mut self, ct: &CreateTable, key: &str) -> R<TableObj> {
        let mut uris: Vec<String> = Vec::new();
        for o in &ct.options {
            if o.name.value.eq_ignore_ascii_case("uris") {
                collect_strings(&o.value, &mut uris);
            }
        }
        uris.sort();
        uris.dedup();
        let uri_text = uris.join(",");
        let names: Vec<ColMeta> = if !ct.columns.is_empty() {
            ct.columns.iter().map(col_meta).collect()
        } else {
            match self.file_columns(&uris) {
                Some(c) => c.into_iter().map(|n| ColMeta::named(&n)).collect(),
                None => {
                    return Err(Stop::Input(LineageError::MissingFileSchema {
                        uris: if uri_text.is_empty() {
                            key.to_string()
                        } else {
                            uri_text
                        },
                        statement: self.where_(),
                    }))
                }
            }
        };
        let group = RowGroup {
            id: crate::rel::sig_of(("files", key, &uri_text)),
            cols: names
                .iter()
                .map(|c| {
                    (
                        c.name.to_lowercase(),
                        Val::origin(Origin::File {
                            uris: uri_text.clone(),
                            path: vec![c.name.to_lowercase()],
                        }),
                    )
                })
                .collect(),
            rows: Val::origin(Origin::FileRows {
                uris: uri_text.clone(),
            }),
            open: None,
            keys: Default::default(),
            anti: Default::default(),
        };
        let mut t = TableObj {
            kind: TKind::External,
            columns: Some(names),
            groups: vec![group],
            history: Vec::new(),
            preexisting: false,
            uris: Some(uri_text),
        };
        t.record_history();
        Ok(t)
    }

    fn file_columns(&self, uris: &[String]) -> Option<Vec<String>> {
        let mut out: Option<Vec<String>> = None;
        for u in uris {
            let cols = self.cat.files.get(u.trim())?;
            let names: Vec<String> = cols.iter().map(|c| c.name.clone()).collect();
            match &mut out {
                None => out = Some(names),
                Some(o) => {
                    for n in names {
                        if !o.iter().any(|x| x.eq_ignore_ascii_case(&n)) {
                            o.push(n);
                        }
                    }
                }
            }
        }
        out
    }

    fn copied_table(
        &mut self,
        ct: &CreateTable,
        copy: &TableCopy,
        key: &str,
        kind: TKind,
        st: &State,
    ) -> R<TableObj> {
        let env = self.base_env();
        let src_key = self.key_of(&copy.source, st);
        let slot = self.slot(&src_key, st)?;
        let src_table = slot.table.clone();
        let rel = self.read_named(&copy.source, copy.system_time.as_ref(), &env, st)?;
        let visible = visible_indices(&rel.schema);
        if !rel.schema.open.is_empty() {
            // a table whose columns no record lists
            if copy.kind == CopyKind::Like {
                return Err(
                    self.needs_columns(&src_key, "CREATE TABLE ... LIKE copies its columns")
                );
            }
            let src = src_table.ok_or_else(|| self.fail(format!("{src_key} is not a table")))?;
            let mut t = TableObj {
                kind,
                columns: None,
                groups: if copy.system_time.is_some() {
                    src.history.clone()
                } else {
                    src.groups.clone()
                },
                history: Vec::new(),
                preexisting: false,
                uris: None,
            };
            t.record_history();
            return Ok(t);
        }
        let names: Vec<String> = visible
            .iter()
            .map(|&k| rel.schema.cols[k].name.clone())
            .collect();
        let metas: Vec<ColMeta> = if !ct.columns.is_empty() {
            ct.columns.iter().map(col_meta).collect()
        } else {
            names
                .iter()
                .map(|n| {
                    src_table
                        .as_ref()
                        .and_then(|t| t.col_meta(n).cloned())
                        .unwrap_or_else(|| ColMeta::named(n))
                })
                .collect()
        };
        let mut t = TableObj {
            kind,
            columns: Some(metas),
            groups: Vec::new(),
            history: Vec::new(),
            preexisting: false,
            uris: None,
        };
        if copy.kind != CopyKind::Like {
            let mapping: Vec<(String, usize)> =
                names.iter().cloned().zip(visible.iter().copied()).collect();
            let part = match copy.kind {
                CopyKind::Copy => "copy",
                _ => "clone",
            };
            let groups = self.rows_to_groups(key, &mapping, &[], &rel.rows, part, st)?;
            t.set_groups(groups);
        } else {
            t.record_history();
        }
        Ok(t)
    }

    fn exec_create_view(&mut self, v: &CreateView, mut st: State) -> R<State> {
        let key = self.create_key_pub(&v.name, false);
        let existence = self.existence(&key, &st);
        if !v.or_replace {
            match (existence, v.if_not_exists) {
                (Existence::Surely, true) => {
                    self.record(format!("{key} already exists: unchanged"));
                    return Ok(st);
                }
                (Existence::Surely, false) => {
                    return Err(self.fail(format!("{key} already exists")))
                }
                (Existence::Maybe, false) => self.note_may_raise(),
                _ => {}
            }
        }
        let (dp, dd) = self
            .defaults
            .borrow()
            .last()
            .cloned()
            .unwrap_or((None, None));
        let parts: Vec<&str> = key.split('.').collect();
        let project = if parts.len() == 3 {
            Some(parts[0].to_string())
        } else {
            dp
        };
        let view = ViewObj {
            name: key.clone(),
            query: Rc::new((*v.query).clone()),
            columns: v.columns.iter().map(|c| c.name.value.clone()).collect(),
            default_project: project,
            default_dataset: dd,
        };
        // the definition must be readable now (BigQuery checks it when it is created)
        let probe = Slot::view(view.clone());
        self.read_slot(&key, &probe, false, &st)?;
        let mut slot = probe;
        if !v.or_replace
            && v.if_not_exists
            && matches!(existence, Existence::Maybe | Existence::Unknown)
        {
            let old = self.slot(&key, &st)?;
            slot.join(&Slot {
                absent: false,
                ..old
            });
        }
        self.record(format!(
            "defines {}view {key}",
            if v.materialized { "materialized " } else { "" }
        ));
        st.assumed.remove::<str>(key.as_ref());
        st.slots.insert(key.clone(), slot);
        self.touched.insert(key);
        Ok(st)
    }

    // ------------------------------------------------------------------ rows into groups

    /// Turn relation rows into row groups of `key`: `mapping` gives, for each column written
    /// from the relation, its index; every other column of `defaults_from` gets its `DEFAULT`
    /// (or `NULL`).
    fn rows_to_groups(
        &mut self,
        key: &str,
        mapping: &[(String, usize)],
        others: &[ColMeta],
        rows: &[ARow],
        part: &str,
        st: &State,
    ) -> R<Vec<RowGroup>> {
        let merge = rows.len() > crate::interp::MAX_GROUPS_PER_WRITE;
        let mut groups: Vec<RowGroup> = Vec::new();
        let default_vals: Vec<(String, Val)> = others
            .iter()
            .map(|c| -> R<(String, Val)> { Ok((c.name.clone(), self.default_value(c, st)?)) })
            .collect::<R<_>>()?;
        for r in rows {
            let sig = if merge { 0 } else { r.sig };
            let mut cols = BTreeMap::new();
            for (name, k) in mapping {
                let mut v = r.vals[*k].clone();
                v.add_i(&r.rows.i);
                let node = self.write(key, name, sig, part, v, st);
                cols.insert(name.to_lowercase(), node);
            }
            for (name, v) in &default_vals {
                let mut v = v.clone();
                v.add_i(&r.rows.i);
                let node = self.write(key, name, sig, part, v, st);
                cols.insert(name.to_lowercase(), node);
            }
            let mut rowsv = Val {
                d: r.rows.d.clone(),
                i: r.rows.i.clone(),
                shape: Shape::Opaque,
                dom: Dom::Any,
            };
            rowsv.i.extend(st.ctrl.iter().cloned());
            let g = RowGroup {
                id: self.group_id(sig, part),
                cols,
                rows: rowsv,
                open: None,
                keys: Default::default(),
                anti: Default::default(),
            };
            match groups.iter_mut().find(|x| x.id == g.id) {
                Some(x) => {
                    x.absorb(&g);
                }
                None => groups.push(g),
            }
        }
        Ok(groups)
    }

    fn default_value(&self, c: &ColMeta, st: &State) -> R<Val> {
        match &c.default {
            Some(e) => {
                let env = Env {
                    no_vars: true,
                    ..Env::default()
                };
                self.eval(e, &env, st)
            }
            None => Ok(Val::constant("NULL")),
        }
    }

    // ------------------------------------------------------------------ INSERT

    fn exec_insert(&mut self, ins: &Insert, mut st: State) -> R<State> {
        let (key, mut t) = self.target_table(&ins.table, &st)?;
        let Some(all_cols) = t.columns.clone() else {
            return Err(self.needs_columns(&key, "an INSERT writes it (its columns and defaults)"));
        };
        let targets: Vec<ColMeta> = if ins.columns.is_empty() {
            all_cols.clone()
        } else {
            let mut out = Vec::new();
            for c in &ins.columns {
                let m = t
                    .col_meta(&c.value)
                    .cloned()
                    .ok_or_else(|| self.fail(format!("{key} has no column {}", c.value)))?;
                out.push(m);
            }
            out
        };
        let others: Vec<ColMeta> = all_cols
            .iter()
            .filter(|c| !targets.iter().any(|x| x.name.eq_ignore_ascii_case(&c.name)))
            .cloned()
            .collect();
        let env = self.base_env();
        let rel = match &ins.source {
            InsertSource::Query(q) => self.eval_query(q, &env, &st)?,
            InsertSource::Values(rows) => {
                let mut out = Vec::new();
                for (k, row) in rows.iter().enumerate() {
                    if row.len() != targets.len() {
                        return Err(self.fail(format!(
                            "INSERT into {key} gives {} values for {} columns",
                            row.len(),
                            targets.len()
                        )));
                    }
                    let mut vals = Vec::new();
                    for (e, c) in row.iter().zip(&targets) {
                        vals.push(match e {
                            Expr::Default => self.default_value(c, &st)?,
                            _ => self.eval(e, &env, &st)?,
                        });
                    }
                    out.push(ARow {
                        vals,
                        opens: Vec::new(),
                        rows: Val::origin(Origin::constant("ROW")),
                        sig: crate::rel::sig_of(("values", k)),
                    });
                }
                let names: Vec<String> = targets.iter().map(|c| c.name.clone()).collect();
                Relation::named(&names, out)
            }
        };
        let visible = visible_indices(&rel.schema);
        if visible.len() != targets.len() {
            return Err(self.fail(format!(
                "INSERT into {key} gives {} values for {} columns",
                visible.len(),
                targets.len()
            )));
        }
        let mapping: Vec<(String, usize)> = targets
            .iter()
            .map(|c| c.name.clone())
            .zip(visible.iter().copied())
            .collect();
        let groups = self.rows_to_groups(&key, &mapping, &others, &rel.rows, "insert", &st)?;
        for g in groups {
            t.add_group(g);
        }
        self.record(format!("inserts into {key}"));
        self.store_table(&mut st, &key, t);
        Ok(st)
    }

    // ------------------------------------------------------------------ UPDATE / DELETE

    fn target_relation(
        &self,
        key: &str,
        t: &TableObj,
        alias: Option<&Ident>,
        name: &ObjectName,
    ) -> R<Relation> {
        let rel = self.table_relation(key, t, false)?;
        let a = alias
            .map(|a| a.value.clone())
            .unwrap_or_else(|| name.parts().last().cloned().unwrap_or_default());
        Ok(rel.aliased(Some(&a)))
    }

    /// A base table read as it is (no time travel or sampling): its key and range variable.
    fn plain_table(&self, f: &TableFactor, st: &State) -> Option<(String, String)> {
        let TableFactor::Table {
            name,
            alias,
            system_time: None,
            sample: None,
        } = f
        else {
            return None;
        };
        if name.dotted().ends_with('*') {
            return None;
        }
        let key = self.key_of(name, st);
        let alias = alias
            .as_ref()
            .map(|a| a.value.to_lowercase())
            .unwrap_or_else(|| {
                name.parts()
                    .last()
                    .cloned()
                    .unwrap_or_default()
                    .to_lowercase()
            });
        Some((key, alias))
    }

    fn exec_update(&mut self, u: &Update, mut st: State) -> R<State> {
        let (key, mut t) = self.target_table(&u.table, &st)?;
        for a in &u.assignments {
            if !t.has_column(&a.target[0].value) {
                return Err(self.fail(format!("{key} has no column {}", a.target[0].value)));
            }
        }
        let env = self.base_env();
        let from = if u.from.is_empty() {
            None
        } else {
            self.note_may_raise(); // a row matching several FROM rows fails the UPDATE
            Some(self.eval_from(&u.from, &env, &st)?)
        };
        let rel = self.target_relation(&key, &t, u.alias.as_ref(), &u.table)?;
        let schema = rel.schema.clone();
        // `FROM source ... WHERE target.c = source.k`: the key the updated rows match on
        let talias = u
            .alias
            .as_ref()
            .map(|a| a.value.to_lowercase())
            .unwrap_or_else(|| {
                u.table
                    .parts()
                    .last()
                    .cloned()
                    .unwrap_or_default()
                    .to_lowercase()
            });
        let from_table = match u.from.as_slice() {
            [f] if f.joins.is_empty() => self.plain_table(&f.relation, &st),
            _ => None,
        };
        let assigned_cols: BTreeSet<String> = u
            .assignments
            .iter()
            .map(|a| a.target[0].value.to_lowercase())
            .collect();
        let (update_key, key_only) = match (&from_table, &u.selection) {
            (Some((table, salias)), Some(w)) => {
                let k = crate::query::conjuncts(w)
                    .into_iter()
                    .find_map(|c| key_equality(c, &talias, salias))
                    .map(|(tc, sc)| (tc, table.clone(), sc));
                let only = key_equality(w, &talias, salias).is_some();
                (k, only)
            }
            _ => (None, false),
        };
        let mut new_groups = Vec::new();
        for g in t.groups.clone() {
            let Some(row) = rel.rows.iter().find(|r| r.sig == g.id) else {
                new_groups.push(g);
                continue;
            };
            let mut row = row.clone();
            row.rows = Val::default();
            let mut envs: Vec<(Env, Nodes)> = Vec::new();
            match &from {
                None => envs.push((env.with_frame(schema.clone(), row.clone()), Nodes::new())),
                Some(f) => {
                    let base = env.with_frame(schema.clone(), row.clone());
                    for fr in &f.rows {
                        envs.push((
                            base.with_frame(f.schema.clone(), fr.clone()),
                            fr.rows.i.clone(),
                        ));
                    }
                }
            }
            let mut updated: BTreeMap<usize, Val> = BTreeMap::new();
            let mut decided = Nodes::new();
            let mut any = false;
            let mut certain = false;
            // a group whose key no FROM row has is never updated
            let key_never = key_only
                && update_key
                    .as_ref()
                    .is_some_and(|k| g.anti.contains(k) && st.unchanged(&k.1));
            for (e, rowcond) in &envs {
                let (wv, tri) = match &u.selection {
                    Some(w) => self.truth(w, e, &st)?,
                    None => (Val::default(), Tri::True),
                };
                decided.extend(wv.all());
                decided.extend(rowcond.iter().cloned());
                if tri == Tri::False || key_never {
                    continue;
                }
                any = true;
                if tri == Tri::True && from.is_none() {
                    certain = true;
                }
                let mut cond = wv.all();
                cond.extend(rowcond.iter().cloned());
                // the new values are computed on rows where WHERE holds
                let refined_env = match &u.selection {
                    Some(w) => self.refine(e, w, true, &st),
                    None => e.clone(),
                };
                let e = &refined_env;
                for (k, a) in u.assignments.iter().enumerate() {
                    let mut v = match &a.value {
                        Expr::Default => {
                            let meta = t
                                .col_meta(&a.target[0].value)
                                .cloned()
                                .unwrap_or_else(|| ColMeta::named(&a.target[0].value));
                            self.default_value(&meta, &st)?
                        }
                        e2 => self.eval(e2, e, &st)?,
                    };
                    v.add_i(&cond);
                    match updated.get_mut(&k) {
                        Some(x) => {
                            x.absorb(&v);
                        }
                        None => {
                            updated.insert(k, v);
                        }
                    }
                }
            }
            // every row of the group matches its key in the FROM table
            let key_sure = key_only && update_key.as_ref().is_some_and(|k| key_holds(&g, k, &st));
            if key_sure {
                certain = true;
            }
            if !any {
                // never updated: the values stay, decided by the condition
                let mut g2 = g.clone();
                for a in &u.assignments {
                    let col = a.target[0].value.to_lowercase();
                    let mut old = g.col(&col).unwrap_or_else(Val::empty_null);
                    old.add_i(&decided);
                    g2.cols.insert(col, old);
                }
                new_groups.push(g2);
                continue;
            }
            // the rows it updates, and (unless every row surely is) the rows it leaves
            let split = !certain && t.groups.len() + new_groups.len() < MAX_SPLIT_GROUPS;
            let mut g2 = g.clone();
            let mut g_old = g.clone();
            if split {
                g2.id = g.id ^ self.group_id(0, "updated rows");
            }
            for c in &assigned_cols {
                g2.forget_keys(c);
            }
            if let Some(k) = &update_key {
                if !assigned_cols.contains(&k.0) {
                    g2.keys.insert(k.clone());
                }
            }
            if key_only {
                // rows the key does not match in the FROM table have a NULL key
                if let Some(k) = &update_key {
                    if g.keys.contains(k) && st.unchanged(&k.1) {
                        if let Some(v) = g_old.cols.get_mut(&k.0) {
                            v.dom = crate::expr::Fact::Exact(Dom::constant("NULL")).apply(&v.dom);
                        }
                    }
                    // rows no FROM row matched have a key no row of the table has
                    if st.unchanged(&k.1) {
                        g_old.anti.insert(k.clone());
                    }
                }
            }
            for (k, a) in u.assignments.iter().enumerate() {
                let col = a.target[0].value.clone();
                let v = updated.remove(&k).unwrap_or_default();
                let old = g.col(&col).unwrap_or_else(Val::empty_null);
                let newv = self.assign_path(&key, &t, &old, &a.target, v)?;
                let node = self.write(
                    &key,
                    &col,
                    g.id,
                    &format!("set {}", path_text(&a.target)),
                    newv,
                    &st,
                );
                let mut kept = old;
                kept.add_i(&decided);
                let val = if certain || split {
                    node
                } else {
                    kept.clone().join(&node)
                };
                g2.cols.insert(col.to_lowercase(), val);
                g_old.cols.insert(col.to_lowercase(), kept);
            }
            if let (true, Some(w)) = (split, &u.selection) {
                // updated rows satisfy WHERE (with some FROM row); without FROM the rows left
                // do not
                let assigned: BTreeSet<String> = u
                    .assignments
                    .iter()
                    .map(|a| a.target[0].value.to_lowercase())
                    .collect();
                let at = if from.is_some() { 2 } else { 1 };
                let mut doms: Option<BTreeMap<String, crate::model::Dom>> = None;
                for (e, _) in &envs {
                    if self.truth(w, e, &st)?.1 == Tri::False {
                        continue;
                    }
                    let r = self.refine(e, w, true, &st);
                    let frame = &r.frames[r.frames.len() - at];
                    let mine: BTreeMap<String, crate::model::Dom> = frame
                        .schema
                        .cols
                        .iter()
                        .zip(&frame.row.vals)
                        .map(|(c, v)| (c.name.to_lowercase(), v.dom.clone()))
                        .collect();
                    doms = Some(match doms {
                        None => mine,
                        Some(mut d) => {
                            for (k, v) in d.iter_mut() {
                                if let Some(o) = mine.get(k) {
                                    *v = v.join(o);
                                }
                            }
                            d
                        }
                    });
                }
                for (n, d) in doms.unwrap_or_default() {
                    if assigned.contains(&n) {
                        continue;
                    }
                    if let Some(cv) = g2.cols.get_mut(&n) {
                        cv.dom = d;
                    }
                }
                if from.is_none() {
                    let r = self.refine(&envs[0].0, w, false, &st);
                    let frame = r.frames.last().expect("frame");
                    for (c, v) in frame.schema.cols.iter().zip(&frame.row.vals) {
                        if let Some(cv) = g_old.cols.get_mut(&c.name.to_lowercase()) {
                            cv.dom = v.dom.clone();
                        }
                    }
                }
            }
            push_group(&mut new_groups, g2);
            if split {
                push_group(&mut new_groups, g_old);
            }
        }
        t.set_groups(new_groups);
        self.record(format!("updates {key}"));
        self.store_table(&mut st, &key, t);
        Ok(st)
    }

    /// The new value of a column when `path` (column first) is assigned `v`.
    fn assign_path(&self, key: &str, t: &TableObj, old: &Val, path: &[Ident], v: Val) -> R<Val> {
        if path.len() == 1 {
            return Ok(v);
        }
        let names: Vec<String> = path.iter().map(|p| p.value.to_lowercase()).collect();
        self.assign_fields(key, t, old, &names, 1, v)
    }

    fn assign_fields(
        &self,
        key: &str,
        t: &TableObj,
        old: &Val,
        path: &[String],
        at: usize,
        v: Val,
    ) -> R<Val> {
        if at == path.len() {
            return Ok(v);
        }
        let fields: Vec<String> = match &old.shape {
            Shape::Struct(f) => f.iter().map(|(n, _)| n.clone()).collect(),
            _ => self.struct_fields(key, t, &path[..at]).ok_or_else(|| {
                self.needs_columns(key, &format!("to assign the field {}", path.join(".")))
            })?,
        };
        if !fields.iter().any(|f| f.eq_ignore_ascii_case(&path[at])) {
            return Err(self.fail(format!(
                "{} has no field {}",
                path[..at].join("."),
                path[at]
            )));
        }
        let mut parts = Vec::new();
        for f in &fields {
            let fv = old.field(f);
            if f.eq_ignore_ascii_case(&path[at]) {
                parts.push((
                    f.clone(),
                    self.assign_fields(key, t, &fv, path, at + 1, v.clone())?,
                ));
            } else {
                parts.push((f.clone(), fv));
            }
        }
        let mut out = crate::expr::struct_val(parts);
        out.i.extend(old.i.iter().cloned());
        Ok(out)
    }

    fn struct_fields(&self, key: &str, t: &TableObj, path: &[String]) -> Option<Vec<String>> {
        if let Some(meta) = t.col_meta(&path[0]) {
            if let Some(ty) = &meta.data_type {
                let mut ty = ty.clone();
                for p in &path[1..] {
                    ty = field_type(&ty, p)?;
                }
                return match ty {
                    DataType::Struct(f) => Some(field_names(&f)),
                    _ => None,
                };
            }
        }
        self.declared_fields(key, path)
    }

    fn exec_delete(&mut self, d: &Delete, mut st: State) -> R<State> {
        let (key, mut t) = self.target_table(&d.table, &st)?;
        let rel = self.target_relation(&key, &t, d.alias.as_ref(), &d.table)?;
        let schema = rel.schema.clone();
        let env = self.base_env();
        let mut kept = Vec::new();
        for g in t.groups.clone() {
            let Some(row) = rel.rows.iter().find(|r| r.sig == g.id) else {
                kept.push(g);
                continue;
            };
            let mut row = row.clone();
            row.rows = Val::default();
            let e = env.with_frame(schema.clone(), row);
            let (wv, tri) = match &d.selection {
                Some(w) => self.truth(w, &e, &st)?,
                None => (Val::default(), Tri::True),
            };
            if let (Some(w), Tri::Maybe) = (&d.selection, tri) {
                if t.groups.len() + kept.len() < MAX_SPLIT_GROUPS {
                    // the rows that stay, split on what the condition chooses on
                    let atoms = crate::query::condition_atoms(w);
                    let variants = self.split_row(e.clone(), &atoms, &st)?;
                    let many = variants.len() > 1;
                    for (k, ve) in variants.into_iter().enumerate() {
                        let (vv, vt) = self.truth(w, &ve, &st)?;
                        if vt == Tri::True {
                            continue;
                        }
                        let mut g2 = g.clone();
                        if many {
                            g2.id = g.id
                                ^ crate::rel::sig_of((
                                    "delete variant",
                                    self.group_id(0, "kept rows"),
                                    k,
                                ));
                        }
                        g2.rows.i.extend(vv.all());
                        let r = self.refine(&ve, w, false, &st);
                        let frame = r.frames.last().expect("frame");
                        for (c, v) in frame.schema.cols.iter().zip(&frame.row.vals) {
                            if let Some(cv) = g2.cols.get_mut(&c.name.to_lowercase()) {
                                cv.dom = v.dom.clone();
                            }
                        }
                        push_group(&mut kept, g2);
                    }
                    continue;
                }
            }
            match tri {
                Tri::True => {}
                Tri::False | Tri::Maybe => {
                    let mut g = g;
                    g.rows.i.extend(wv.all());
                    if let (Some(w), Tri::Maybe) = (&d.selection, tri) {
                        // the rows that stay are those the condition does not hold for
                        let r = self.refine(&e, w, false, &st);
                        let frame = r.frames.last().expect("frame");
                        for (c, v) in frame.schema.cols.iter().zip(&frame.row.vals) {
                            if let Some(cv) = g.cols.get_mut(&c.name.to_lowercase()) {
                                cv.dom = v.dom.clone();
                            }
                        }
                    }
                    kept.push(g);
                }
            }
        }
        t.set_groups(kept);
        self.record(format!(
            "deletes rows of {key}: the deleted rows stop contributing"
        ));
        self.store_table(&mut st, &key, t);
        Ok(st)
    }

    // ------------------------------------------------------------------ MERGE

    fn exec_merge(&mut self, m: &Merge, mut st: State) -> R<State> {
        let (key, mut t) = self.target_table(&m.target, &st)?;
        let env = self.base_env();
        let src = self.eval_factor_alone(&m.source, &env, &st)?;
        let rel = self.target_relation(&key, &t, m.target_alias.as_ref(), &m.target)?;
        let tschema = rel.schema.clone();
        let has_insert = m
            .clauses
            .iter()
            .any(|c| matches!(c.action, MergeAction::Insert { .. }));
        if has_insert && t.columns.is_none() {
            return Err(
                self.needs_columns(&key, "a MERGE inserts into it (its columns and defaults)")
            );
        }
        for c in &m.clauses {
            if let MergeAction::Update(assign) = &c.action {
                for a in assign {
                    if !t.has_column(&a.target[0].value) {
                        return Err(self.fail(format!("{key} has no column {}", a.target[0].value)));
                    }
                }
            }
        }
        if m.clauses.iter().any(|c| c.kind == MergeMatch::Matched) {
            // a target row matching several source rows fails the MERGE
            self.note_may_raise();
        }
        let groups = t.groups.clone();
        // ON for every (target group, source row)
        let mut on: Vec<Vec<(Val, Tri)>> = Vec::new();
        let mut trows: Vec<ARow> = Vec::new();
        for g in &groups {
            let mut row = rel
                .rows
                .iter()
                .find(|r| r.sig == g.id)
                .cloned()
                .ok_or_else(|| self.fail("target row group missing"))?;
            row.rows = Val::default();
            let mut per = Vec::new();
            for s in &src.rows {
                let e = env
                    .with_frame(tschema.clone(), row.clone())
                    .with_frame(src.schema.clone(), s.clone());
                per.push(self.truth(&m.on, &e, &st)?);
            }
            on.push(per);
            trows.push(row);
        }
        let certain_src: Vec<bool> = src.rows.iter().map(certain_row).collect();
        // `ON target.c = source.k` with a plain source table: the key it matches on
        let talias = m
            .target_alias
            .as_ref()
            .map(|a| a.value.to_lowercase())
            .unwrap_or_else(|| {
                m.target
                    .parts()
                    .last()
                    .cloned()
                    .unwrap_or_default()
                    .to_lowercase()
            });
        let merge_key: Option<(String, String, String)> = self
            .plain_table(&m.source, &st)
            .and_then(|(table, salias)| {
                key_equality(&m.on, &talias, &salias).map(|(tc, sc)| (tc, table, sc))
            });
        if let Some(k) = &merge_key {
            if st.unchanged(&k.1) {
                // a group whose key no source row has matches none
                for (gi, g) in groups.iter().enumerate() {
                    if g.anti.contains(k) {
                        for per in on[gi].iter_mut() {
                            per.1 = Tri::False;
                        }
                    }
                }
            }
        }
        let certain_tgt: Vec<bool> = groups.iter().map(certain_group).collect();

        let mut new_groups: Vec<RowGroup> = Vec::new();
        for (gi, g) in groups.iter().enumerate() {
            // updates and deletes this group may get, with their conditions
            let mut updates: BTreeMap<String, (Val, Vec<Ident>)> = BTreeMap::new();
            let mut delete_conds = Nodes::new();
            let mut maybe_deleted = false;
            let mut surely_changed = false;
            let mut decided = Nodes::new();
            let mut surely_deleted = false;
            // some path leaves the row as it is
            let mut untouched = false;
            // what the target row is known to satisfy in each clause that may change it
            let mut clause_doms: BTreeMap<String, BTreeMap<String, crate::model::Dom>> =
                BTreeMap::new();
            // WHEN MATCHED
            for (si, s) in src.rows.iter().enumerate() {
                let (ov, ot) = &on[gi][si];
                decided.extend(ov.all());
                decided.extend(s.rows.i.iter().cloned());
                if *ot == Tri::False {
                    continue;
                }
                let e = env
                    .with_frame(tschema.clone(), trows[gi].clone())
                    .with_frame(src.schema.clone(), s.clone());
                let mut prev = Nodes::new();
                let mut fired = false;
                for (ci, c) in m.clauses.iter().enumerate() {
                    if c.kind != MergeMatch::Matched {
                        continue;
                    }
                    let (cv, ct) = match &c.condition {
                        Some(x) => self.truth(x, &e, &st)?,
                        None => (Val::default(), Tri::True),
                    };
                    if ct == Tri::False {
                        continue;
                    }
                    let mut cond = ov.all();
                    cond.extend(prev.iter().cloned());
                    cond.extend(cv.all());
                    cond.extend(s.rows.i.iter().cloned());
                    // the clause's values are computed on rows where ON and its condition hold
                    let re = {
                        let mut r = self.refine(&e, &m.on, true, &st);
                        if let Some(x) = &c.condition {
                            r = self.refine(&r, x, true, &st);
                        }
                        r
                    };
                    {
                        let r = &re;
                        let frame = &r.frames[r.frames.len() - 2];
                        let acc = clause_doms
                            .entry(format!("when matched {}", ci + 1))
                            .or_default();
                        let first = acc.is_empty();
                        for (col, v) in frame.schema.cols.iter().zip(&frame.row.vals) {
                            let n = col.name.to_lowercase();
                            if first {
                                acc.insert(n, v.dom.clone());
                            } else if let Some(d) = acc.get_mut(&n) {
                                *d = d.join(&v.dom);
                            }
                        }
                    }
                    let sure =
                        *ot == Tri::True && ct == Tri::True && certain_src[si] && prev.is_empty();
                    match &c.action {
                        MergeAction::Update(assign) => {
                            for a in assign {
                                let mut v = match &a.value {
                                    Expr::Default => {
                                        let meta = t
                                            .col_meta(&a.target[0].value)
                                            .cloned()
                                            .unwrap_or_else(|| ColMeta::named(&a.target[0].value));
                                        self.default_value(&meta, &st)?
                                    }
                                    x => self.eval(x, &re, &st)?,
                                };
                                v.add_i(&cond);
                                let part =
                                    format!("when matched {} set {}", ci + 1, path_text(&a.target));
                                let k =
                                    format!("{}\u{0}{}", part, a.target[0].value.to_lowercase());
                                match updates.get_mut(&k) {
                                    Some((x, _)) => {
                                        x.absorb(&v);
                                    }
                                    None => {
                                        updates.insert(k, (v, a.target.clone()));
                                    }
                                }
                            }
                            if sure && assign_all_cover(assign) {
                                surely_changed = true;
                            }
                        }
                        MergeAction::Delete => {
                            maybe_deleted = true;
                            delete_conds.extend(cond.iter().cloned());
                            if sure {
                                surely_deleted = true;
                            }
                        }
                        MergeAction::Insert { .. } => {}
                    }
                    if ct == Tri::True {
                        fired = true;
                        break;
                    }
                    prev.extend(cv.all());
                }
                if !fired {
                    untouched = true;
                }
            }
            // WHEN NOT MATCHED BY SOURCE: no source row matches this target row
            let matched_surely = src
                .rows
                .iter()
                .enumerate()
                .any(|(si, _)| on[gi][si].1 == Tri::True && certain_src[si])
                || merge_key.as_ref().is_some_and(|k| key_holds(g, k, &st));
            if !matched_surely {
                let e = env.with_frame(tschema.clone(), trows[gi].clone());
                let mut prev = Nodes::new();
                let all_false = on[gi].iter().all(|(_, t)| *t == Tri::False);
                let mut fired = false;
                for (ci, c) in m.clauses.iter().enumerate() {
                    if c.kind != MergeMatch::NotMatchedBySource {
                        continue;
                    }
                    let (cv, ct) = match &c.condition {
                        Some(x) => self.truth(x, &e, &st)?,
                        None => (Val::default(), Tri::True),
                    };
                    if ct == Tri::False {
                        continue;
                    }
                    let mut cond = decided.clone();
                    cond.extend(prev.iter().cloned());
                    cond.extend(cv.all());
                    let sure = all_false && ct == Tri::True && prev.is_empty();
                    match &c.action {
                        MergeAction::Update(assign) => {
                            for a in assign {
                                let mut v = match &a.value {
                                    Expr::Default => {
                                        let meta = t
                                            .col_meta(&a.target[0].value)
                                            .cloned()
                                            .unwrap_or_else(|| ColMeta::named(&a.target[0].value));
                                        self.default_value(&meta, &st)?
                                    }
                                    x => self.eval(x, &e, &st)?,
                                };
                                v.add_i(&cond);
                                let part = format!(
                                    "when not matched by source {} set {}",
                                    ci + 1,
                                    path_text(&a.target)
                                );
                                let k =
                                    format!("{}\u{0}{}", part, a.target[0].value.to_lowercase());
                                match updates.get_mut(&k) {
                                    Some((x, _)) => {
                                        x.absorb(&v);
                                    }
                                    None => {
                                        updates.insert(k, (v, a.target.clone()));
                                    }
                                }
                            }
                            if sure && assign_all_cover(assign) {
                                surely_changed = true;
                            }
                        }
                        MergeAction::Delete => {
                            maybe_deleted = true;
                            delete_conds.extend(cond.iter().cloned());
                            if sure {
                                surely_deleted = true;
                            }
                        }
                        MergeAction::Insert { .. } => {
                            return Err(self.fail("INSERT in WHEN NOT MATCHED BY SOURCE"));
                        }
                    }
                    if ct == Tri::True {
                        fired = true;
                        break;
                    }
                    prev.extend(cv.all());
                }
                if !fired {
                    untouched = true;
                }
            }
            let matched_possible = on[gi].iter().any(|(_, t)| *t != Tri::False);
            let nmbs_possible = !matched_surely;
            if surely_deleted
                || ((!matched_possible || clauses_delete(&m.clauses, MergeMatch::Matched))
                    && (!nmbs_possible
                        || clauses_delete(&m.clauses, MergeMatch::NotMatchedBySource)))
            {
                continue;
            }
            let mut g2 = g.clone();
            if maybe_deleted {
                g2.rows.i.extend(delete_conds);
            }
            // with a DELETE clause, the match decides which rows remain, even where a key
            // fact makes the match certain (the fact came from comparing the same values)
            if m.clauses
                .iter()
                .any(|c| matches!(c.action, MergeAction::Delete))
            {
                g2.rows.i.extend(decided.iter().cloned());
            }
            // a column some clause sets keeps its value, decided by the match, where none does
            let all_set: BTreeSet<String> = m
                .clauses
                .iter()
                .filter_map(|c| match &c.action {
                    MergeAction::Update(a) => Some(a),
                    _ => None,
                })
                .flatten()
                .map(|a| a.target[0].value.to_lowercase())
                .collect();
            let split = !updates.is_empty() && t.groups.len() + new_groups.len() < MAX_SPLIT_GROUPS;
            if split {
                // one group per clause that updates the row, and one for rows no clause changes
                let mut by_clause: BTreeMap<String, Vec<(String, Val, Vec<Ident>)>> =
                    BTreeMap::new();
                for (k, (v, target)) in updates {
                    let part = k.split('\u{0}').next().unwrap_or("").to_string();
                    let clause = part.split(" set ").next().unwrap_or("").to_string();
                    by_clause.entry(clause).or_default().push((part, v, target));
                }
                for (clause, sets) in by_clause {
                    let mut gc = g2.clone();
                    gc.id = g.id ^ self.group_id(0, &clause);
                    for (_, _, target) in &sets {
                        gc.forget_keys(&target[0].value.to_lowercase());
                    }
                    if let (Some(k), true) = (&merge_key, clause.starts_with("when matched ")) {
                        if !sets
                            .iter()
                            .any(|(_, _, t)| t[0].value.eq_ignore_ascii_case(&k.0))
                        {
                            gc.keys.insert(k.clone());
                        }
                    }
                    if let Some(doms) = clause_doms.get(&clause) {
                        for (n, d) in doms {
                            if let Some(cv) = gc.cols.get_mut(n) {
                                cv.dom = d.clone();
                            }
                        }
                    }
                    for col in &all_set {
                        if !sets
                            .iter()
                            .any(|(_, _, t)| t[0].value.eq_ignore_ascii_case(col))
                        {
                            if let Some(v) = gc.cols.get_mut(col) {
                                v.add_i(&decided);
                            } else if let Some(mut v) = g.col(col) {
                                v.add_i(&decided);
                                gc.cols.insert(col.clone(), v);
                            }
                        }
                    }
                    let mut done: BTreeSet<String> = BTreeSet::new();
                    for (part, v, target) in sets {
                        let col = target[0].value.to_lowercase();
                        let old = g.col(&col).unwrap_or_else(Val::empty_null);
                        let newv = self.assign_path(&key, &t, &old, &target, v)?;
                        let node = self.write(&key, &col, g.id, &part, newv, &st);
                        let node = match gc.cols.get(&col) {
                            Some(p) if done.contains(&col) => p.join(&node),
                            _ => node,
                        };
                        done.insert(col.clone());
                        gc.cols.insert(col, node);
                    }
                    push_group(&mut new_groups, gc);
                }
                if untouched {
                    for col in all_set {
                        let mut kept = g.col(&col).unwrap_or_else(Val::empty_null);
                        kept.add_i(&decided);
                        g2.cols.insert(col, kept);
                    }
                    push_group(&mut new_groups, g2);
                }
                continue;
            }
            // each column: old value (when no clause changes it) joined with every new value
            let mut by_col: BTreeMap<String, Vec<(String, Val, Vec<Ident>)>> = BTreeMap::new();
            for (k, (v, target)) in updates {
                let part = k.split('\u{0}').next().unwrap_or("").to_string();
                by_col
                    .entry(target[0].value.to_lowercase())
                    .or_default()
                    .push((part, v, target));
            }
            for c in by_col.keys() {
                g2.forget_keys(c);
            }
            for col in &all_set {
                if !by_col.contains_key(col) {
                    if let Some(mut v) = g.col(col) {
                        v.add_i(&decided);
                        g2.cols.insert(col.clone(), v);
                    }
                }
            }
            for (col, vs) in by_col {
                let old = g.col(&col).unwrap_or_else(Val::empty_null);
                let mut acc: Option<Val> = None;
                // the old value stays only on a path where no clause sets the column
                let keep_old = (matched_possible
                    && !clauses_cover(&m.clauses, MergeMatch::Matched, &col))
                    || (nmbs_possible
                        && !clauses_cover(&m.clauses, MergeMatch::NotMatchedBySource, &col));
                let every_path_sets =
                    (surely_changed || !keep_old) && vs.iter().all(|(_, _, t)| t.len() == 1);
                for (part, v, target) in vs {
                    let newv = self.assign_path(&key, &t, &old, &target, v)?;
                    let node = self.write(&key, &col, g.id, &part, newv, &st);
                    acc = Some(match acc {
                        Some(a) => a.join(&node),
                        None => node,
                    });
                }
                let mut val = acc.unwrap_or_default();
                if !every_path_sets {
                    let mut kept = old;
                    kept.add_i(&decided);
                    val = kept.join(&val);
                }
                g2.cols.insert(col, val);
            }
            new_groups.push(g2);
        }
        // WHEN NOT MATCHED [BY TARGET]: source rows no target row matches
        let mut inserted: Vec<RowGroup> = Vec::new();
        for (si, s) in src.rows.iter().enumerate() {
            let matched_surely =
                (0..groups.len()).any(|gi| on[gi][si].1 == Tri::True && certain_tgt[gi]);
            if matched_surely {
                continue;
            }
            let mut decided: Nodes = s.rows.i.clone();
            for gi in 0..groups.len() {
                decided.extend(on[gi][si].0.all());
                decided.extend(groups[gi].rows.i.iter().cloned());
            }
            let e = env.with_frame(src.schema.clone(), s.clone());
            let mut prev = Nodes::new();
            for (ci, c) in m.clauses.iter().enumerate() {
                if c.kind != MergeMatch::NotMatchedByTarget {
                    continue;
                }
                let (cv, ct) = match &c.condition {
                    Some(x) => self.truth(x, &e, &st)?,
                    None => (Val::default(), Tri::True),
                };
                if ct == Tri::False {
                    continue;
                }
                let mut cond = decided.clone();
                cond.extend(prev.iter().cloned());
                cond.extend(cv.all());
                if let MergeAction::Insert {
                    columns,
                    values,
                    row,
                } = &c.action
                {
                    let all_cols = t.columns.clone().unwrap_or_default();
                    let targets: Vec<ColMeta> = if columns.is_empty() {
                        all_cols.clone()
                    } else {
                        let mut out = Vec::new();
                        for c in columns {
                            out.push(t.col_meta(&c.value).cloned().ok_or_else(|| {
                                self.fail(format!("{key} has no column {}", c.value))
                            })?);
                        }
                        out
                    };
                    let vals: Vec<Val> = if *row && values.is_empty() {
                        let vis = visible_indices(&src.schema);
                        if vis.len() != targets.len() {
                            return Err(self
                                .fail("INSERT ROW: the source has a different number of columns"));
                        }
                        vis.iter().map(|&k| s.vals[k].clone()).collect()
                    } else {
                        if values.len() != targets.len() {
                            return Err(self.fail("MERGE INSERT: wrong number of values"));
                        }
                        let mut out = Vec::new();
                        for (x, c) in values.iter().zip(&targets) {
                            out.push(match x {
                                Expr::Default => self.default_value(c, &st)?,
                                _ => self.eval(x, &e, &st)?,
                            });
                        }
                        out
                    };
                    let part = format!("when not matched {} insert", ci + 1);
                    let mut cols = BTreeMap::new();
                    for cm in &all_cols {
                        let mut v = match targets
                            .iter()
                            .position(|x| x.name.eq_ignore_ascii_case(&cm.name))
                        {
                            Some(k) => vals[k].clone(),
                            None => self.default_value(cm, &st)?,
                        };
                        v.add_i(&cond);
                        let node = self.write(&key, &cm.name, s.sig, &part, v, &st);
                        cols.insert(cm.name.to_lowercase(), node);
                    }
                    let mut rows = Val {
                        d: s.rows.d.clone(),
                        i: cond.clone(),
                        shape: Shape::Opaque,
                        dom: Dom::Any,
                    };
                    rows.i.extend(st.ctrl.iter().cloned());
                    let mut keys = BTreeSet::new();
                    if let Some((table, salias)) = self.plain_table(&m.source, &st) {
                        if !(*row && values.is_empty()) {
                            for (x, c) in values.iter().zip(&targets) {
                                if let Some(parts) = strip_nested(x).column_parts() {
                                    if parts.len() == 2 && parts[0].eq_ignore_ascii_case(&salias) {
                                        keys.insert((
                                            c.name.to_lowercase(),
                                            table.clone(),
                                            parts[1].to_lowercase(),
                                        ));
                                    }
                                }
                            }
                        }
                    }
                    let g = RowGroup {
                        id: self.group_id(s.sig, &part),
                        cols,
                        rows,
                        open: None,
                        keys,
                        anti: Default::default(),
                    };
                    match inserted.iter_mut().find(|x| x.id == g.id) {
                        Some(x) => {
                            x.absorb(&g);
                        }
                        None => inserted.push(g),
                    }
                } else {
                    return Err(self.fail("only INSERT is allowed in WHEN NOT MATCHED BY TARGET"));
                }
                if ct == Tri::True {
                    break;
                }
                prev.extend(cv.all());
            }
        }
        t.set_groups(new_groups);
        for g in inserted {
            t.add_group(g);
        }
        self.record(format!("merges into {key}"));
        self.store_table(&mut st, &key, t);
        Ok(st)
    }

    // ------------------------------------------------------------------ DROP / ALTER

    fn exec_drop(&mut self, d: &Drop, mut st: State) -> R<State> {
        match d.object_type {
            ObjectType::Function | ObjectType::TableFunction => {
                let key = self.function_key(&d.name, false);
                if st.functions.remove(&key).is_none()
                    && !d.if_exists
                    && !self.cat.routines.contains_key(&key)
                {
                    return Err(self.fail(format!("function {key} does not exist")));
                }
                self.record(format!("drops function {key}"));
                Ok(st)
            }
            ObjectType::Procedure => {
                let key = self.function_key(&d.name, false);
                if st.procedures.remove(&key).is_none()
                    && !d.if_exists
                    && !self.cat.routines.contains_key(&key)
                {
                    return Err(self.fail(format!("procedure {key} does not exist")));
                }
                self.record(format!("drops procedure {key}"));
                Ok(st)
            }
            ObjectType::Model => {
                self.record(format!("drops model {}", d.name.dotted()));
                Ok(st)
            }
            ObjectType::Schema => {
                let parts = d.name.parts();
                let (dp, _) = self
                    .defaults
                    .borrow()
                    .last()
                    .cloned()
                    .unwrap_or((None, None));
                let prefix = match parts.len() {
                    1 => match &dp {
                        Some(p) => format!("{}.{}.", p, parts[0]).to_lowercase(),
                        None => format!("{}.", parts[0]).to_lowercase(),
                    },
                    _ => format!("{}.", parts.join(".")).to_lowercase(),
                };
                let mut keys: Vec<String> = st
                    .slots
                    .keys()
                    .filter(|k| k.starts_with(&prefix))
                    .cloned()
                    .collect();
                keys.extend(
                    self.cat
                        .tables
                        .keys()
                        .chain(self.cat.views.keys())
                        .filter(|k| k.starts_with(&prefix))
                        .cloned(),
                );
                for k in keys {
                    let s = self.slot(&k, &st)?;
                    if let Some(t) = s.table {
                        self.note_dropped(&k, t);
                    }
                    st.assumed.remove::<str>(k.as_ref());
                    st.slots.insert(k.clone(), Slot::absent());
                    self.touched.insert(k);
                }
                self.record(format!("drops dataset {}", d.name.dotted()));
                Ok(st)
            }
            _ => {
                let key = self.key_of(&d.name, &st);
                let slot = self.slot(&key, &st)?;
                if !slot.exists() {
                    if d.if_exists {
                        self.record(format!("{key} does not exist: nothing dropped"));
                        return Ok(st);
                    }
                    return Err(self.fail(format!("{key} does not exist")));
                }
                if slot.absent && !d.if_exists {
                    self.note_may_raise();
                }
                if let Some(t) = slot.table {
                    self.note_dropped(&key, t);
                }
                st.assumed.remove::<str>(key.as_ref());
                st.slots.insert(key.clone(), Slot::absent());
                self.touched.insert(key.clone());
                self.record(format!(
                    "drops {key}: lineage of tables built from it earlier is kept"
                ));
                Ok(st)
            }
        }
    }

    fn note_dropped(&mut self, key: &str, t: TableObj) {
        match self.dropped.get_mut(key) {
            Some(old) => old.join(&t),
            None => {
                self.dropped.insert(key.to_string(), t);
            }
        }
    }

    fn exec_alter(&mut self, a: &AlterTable, mut st: State) -> R<State> {
        let key = self.key_of(&a.name, &st);
        let slot = self.slot(&key, &st)?;
        if !matches!(
            a.object_type,
            ObjectType::Table | ObjectType::ExternalTable | ObjectType::SnapshotTable
        ) {
            self.record(format!("alters the options of {key}"));
            return Ok(st);
        }
        let Some(mut t) = slot.table.clone() else {
            if a.if_exists {
                self.record(format!("{key} does not exist: nothing altered"));
                return Ok(st);
            }
            return Err(self.fail(format!("table {key} does not exist")));
        };
        if slot.absent && !a.if_exists {
            self.note_may_raise();
        }
        let mut new_key = key.clone();
        for action in &a.actions {
            match action {
                AlterAction::AddColumn {
                    if_not_exists,
                    column,
                } => {
                    let name = column.name.value.clone();
                    let exists = match &t.columns {
                        Some(c) => {
                            if c.iter().any(|m| m.name.eq_ignore_ascii_case(&name)) {
                                Tri::True
                            } else {
                                Tri::False
                            }
                        }
                        None => Tri::Maybe,
                    };
                    match (exists, if_not_exists) {
                        (Tri::True, true) => continue,
                        (Tri::True, false) => {
                            return Err(self.fail(format!("{key} already has column {name}")))
                        }
                        _ => {}
                    }
                    if let Some(c) = &mut t.columns {
                        c.push(col_meta(column));
                    }
                    let lower = name.to_lowercase();
                    let groups: Vec<RowGroup> = t
                        .groups
                        .iter()
                        .map(|g| {
                            let mut g = g.clone();
                            // existing rows get NULL; a DEFAULT applies to later inserts only
                            let null = Val::constant("NULL");
                            let v = match (exists, g.col(&lower)) {
                                (Tri::Maybe, Some(old)) => old.join(&null),
                                _ => null,
                            };
                            g.cols.insert(lower.clone(), v);
                            g
                        })
                        .collect();
                    t.set_groups(groups);
                }
                AlterAction::DropColumn { if_exists, name } => {
                    if !t.has_column(&name.value) {
                        if *if_exists {
                            continue;
                        }
                        return Err(self.fail(format!("{key} has no column {}", name.value)));
                    }
                    if let Some(c) = &mut t.columns {
                        c.retain(|m| !m.name.eq_ignore_ascii_case(&name.value));
                    }
                    let lower = name.value.to_lowercase();
                    let groups = t
                        .groups
                        .iter()
                        .map(|g| {
                            let mut g = g.clone();
                            g.cols.remove(&lower);
                            g.forget_keys(&lower);
                            g
                        })
                        .collect();
                    t.set_groups(groups);
                }
                AlterAction::RenameColumn {
                    if_exists,
                    from,
                    to,
                } => {
                    if !t.has_column(&from.value) {
                        if *if_exists {
                            continue;
                        }
                        return Err(self.fail(format!("{key} has no column {}", from.value)));
                    }
                    if let Some(c) = &mut t.columns {
                        for m in c.iter_mut() {
                            if m.name.eq_ignore_ascii_case(&from.value) {
                                m.name = to.value.clone();
                            }
                        }
                    }
                    let (f, tl) = (from.value.to_lowercase(), to.value.to_lowercase());
                    let groups = t
                        .groups
                        .iter()
                        .map(|g| {
                            let mut g = g.clone();
                            if let Some(v) = g.col(&f) {
                                g.cols.remove(&f);
                                g.cols.insert(tl.clone(), v);
                            }
                            let rename = |k: &(String, String, String)| {
                                if k.0 == f {
                                    (tl.clone(), k.1.clone(), k.2.clone())
                                } else {
                                    k.clone()
                                }
                            };
                            g.forget_keys(&tl);
                            g.keys = g.keys.iter().map(rename).collect();
                            g.anti = g.anti.iter().map(rename).collect();
                            g
                        })
                        .collect();
                    t.set_groups(groups);
                }
                AlterAction::RenameTo(n) => {
                    let parts: Vec<&str> = key.split('.').collect();
                    let last = n.parts().last().cloned().unwrap_or_default().to_lowercase();
                    let mut p: Vec<String> = parts[..parts.len() - 1]
                        .iter()
                        .map(|s| s.to_string())
                        .collect();
                    p.push(last);
                    new_key = p.join(".");
                }
                AlterAction::AlterColumn {
                    if_exists,
                    name,
                    action,
                } => {
                    if !t.has_column(&name.value) {
                        if *if_exists {
                            continue;
                        }
                        return Err(self.fail(format!("{key} has no column {}", name.value)));
                    }
                    if let Some(c) = &mut t.columns {
                        if let Some(m) = c
                            .iter_mut()
                            .find(|m| m.name.eq_ignore_ascii_case(&name.value))
                        {
                            match action {
                                AlterColumnAction::SetDefault(e) => {
                                    m.default = Some(Rc::new(e.clone()))
                                }
                                AlterColumnAction::DropDefault => m.default = None,
                                AlterColumnAction::SetDataType(ty) => {
                                    m.data_type = Some(ty.clone())
                                }
                                AlterColumnAction::SetOptions(_)
                                | AlterColumnAction::DropNotNull => {}
                            }
                        }
                    } else if let AlterColumnAction::SetDefault(_) = action {
                        return Err(self.needs_columns(&key, "ALTER COLUMN SET DEFAULT changes it"));
                    }
                }
                AlterAction::SetOptions(_) | AlterAction::SetDefaultCollate(_) => {}
            }
        }
        self.record(format!("alters {key}"));
        if new_key != key {
            if self.existence(&new_key, &st) == Existence::Surely {
                return Err(self.fail(format!("{new_key} already exists")));
            }
            st.assumed.remove::<str>(key.as_ref());
            st.slots.insert(key.clone(), Slot::absent());
            self.touched.insert(key.clone());
            self.record(format!("renames {key} to {new_key}"));
        }
        let mut s = Slot::table(t);
        s.absent = false;
        st.assumed.remove::<str>(new_key.as_ref());
        st.slots.insert(new_key.clone(), s);
        self.touched.insert(new_key);
        Ok(st)
    }

    // ------------------------------------------------------------------ SET

    fn exec_set(&mut self, targets: &[Expr], value: &Expr, mut st: State) -> R<State> {
        let env = self.base_env();
        let vals: Vec<Val> = if targets.len() == 1 {
            vec![self.eval(value, &env, &st)?]
        } else {
            match value {
                Expr::Tuple(items) if items.len() == targets.len() => {
                    let mut out = Vec::new();
                    for x in items {
                        out.push(self.eval(x, &env, &st)?);
                    }
                    out
                }
                Expr::Struct { fields, .. } if fields.len() == targets.len() => {
                    let mut out = Vec::new();
                    for x in fields {
                        out.push(self.eval(&x.expr, &env, &st)?);
                    }
                    out
                }
                Expr::Subquery(q) => {
                    let rel = self.eval_query(q, &env, &st)?;
                    if !self.single_row(q) {
                        self.note_may_raise();
                    }
                    let vis = visible_indices(&rel.schema);
                    if vis.len() != targets.len() {
                        return Err(
                            self.fail("SET: the query returns a different number of columns")
                        );
                    }
                    let mut out: Vec<Val> = Vec::new();
                    for (n, &k) in vis.iter().enumerate() {
                        let mut acc: Option<Val> = None;
                        for r in &rel.rows {
                            let mut v = r.vals[k].clone();
                            v.add_i(&r.rows.i);
                            acc = Some(match acc {
                                Some(a) => a.join(&v),
                                None => v,
                            });
                        }
                        let mut v = acc.unwrap_or_else(Val::empty_null);
                        if !self.at_least_one_row(q) {
                            v.dom = v.dom.join(&Dom::constant("NULL"));
                        }
                        let _ = n;
                        out.push(v);
                    }
                    out
                }
                other => {
                    let v = self.eval(other, &env, &st)?;
                    let mut out = Vec::new();
                    for k in 0..targets.len() {
                        out.push(match &v.shape {
                            Shape::Struct(f) if f.len() == targets.len() => f[k].1.clone(),
                            _ => v.clone(),
                        });
                    }
                    out
                }
            }
        };
        let mut names = Vec::new();
        for (target, mut v) in targets.iter().zip(vals) {
            v.add_i(&st.ctrl);
            match target {
                Expr::Identifier(id) => {
                    names.push(id.value.clone());
                    let counted = if targets.len() == 1 {
                        self.count_table(value, &st)
                    } else {
                        None
                    };
                    match counted {
                        Some(t) => {
                            st.count_vars.insert(id.value.to_lowercase(), t);
                        }
                        None => {
                            st.count_vars.remove(&id.value.to_lowercase());
                        }
                    }
                    match st.var_mut(&id.value) {
                        Some(slot) => *slot = v,
                        None => {
                            return Err(self.fail(format!("variable {} is not declared", id.value)))
                        }
                    }
                }
                Expr::Parameter(Parameter::System(name)) => {
                    names.push(format!("@@{name}"));
                    let lower = name.to_lowercase();
                    if lower == "dataset_id"
                        || lower == "dataset_project_id"
                        || lower == "project_id"
                    {
                        let text = match v.dom.consts() {
                            Some(c) if c.len() == 1 => {
                                c.iter().next().and_then(|t| crate::fold::string_value(t))
                            }
                            _ => None,
                        };
                        let Some(text) = text else {
                            return Err(Stop::Input(LineageError::InvalidScript {
                                statement: self.where_(),
                                message: format!(
                                    "@@{name} is set to a value that is not a constant"
                                ),
                            }));
                        };
                        let mut d = self.defaults.borrow_mut();
                        let top = d.last_mut().expect("defaults");
                        if lower == "dataset_id" {
                            top.1 = Some(text);
                        } else {
                            top.0 = Some(text);
                        }
                    }
                }
                other => {
                    return Err(self.fail(format!(
                        "SET to {}",
                        kumosql_sql::printer::expr_to_sql(other)
                    )))
                }
            }
        }
        self.record(format!("sets {}", names.join(", ")));
        Ok(st)
    }

    // ------------------------------------------------------------------ LOAD DATA

    fn exec_load(&mut self, l: &LoadData, mut st: State) -> R<State> {
        let key = self.create_key_pub(&l.table, l.temporary);
        let parsed = parse_load_rest(&l.rest).map_err(|m| {
            Stop::Input(LineageError::Parse {
                what: format!("the LOAD DATA statement at {}", self.where_()),
                message: m,
            })
        })?;
        let uri_text = parsed.uris.join(",");
        let existing = if l.temporary {
            None
        } else {
            match self.existence(&key, &st) {
                Existence::Not => None,
                _ => self.slot(&key, &st)?.table,
            }
        };
        let mut metas: Vec<ColMeta> = if !parsed.columns.is_empty() {
            parsed.columns.clone()
        } else if let Some(cols) = existing.as_ref().and_then(|t| t.columns.clone()) {
            cols.into_iter()
                .filter(|c| {
                    !parsed
                        .partition_columns
                        .iter()
                        .any(|p| p.name.eq_ignore_ascii_case(&c.name))
                })
                .collect()
        } else if let Some(cols) = self.file_columns(&parsed.uris) {
            cols.into_iter().map(|n| ColMeta::named(&n)).collect()
        } else {
            return Err(Stop::Input(LineageError::MissingFileSchema {
                uris: uri_text,
                statement: self.where_(),
            }));
        };
        for p in &parsed.partition_columns {
            if !metas.iter().any(|m| m.name.eq_ignore_ascii_case(&p.name)) {
                metas.push(p.clone());
            }
        }
        let sig = crate::rel::sig_of(("load", &uri_text));
        let mut cols = BTreeMap::new();
        for m in &metas {
            let v = Val::origin(Origin::File {
                uris: uri_text.clone(),
                path: vec![m.name.to_lowercase()],
            });
            let node = self.write(&key, &m.name, sig, "load", v, &st);
            cols.insert(m.name.to_lowercase(), node);
        }
        let mut rows = Val::origin(Origin::FileRows {
            uris: uri_text.clone(),
        });
        rows.i.extend(st.ctrl.iter().cloned());
        let group = RowGroup {
            id: self.group_id(sig, "load"),
            cols,
            rows,
            open: None,
            keys: Default::default(),
            anti: Default::default(),
        };
        let mut t = match (l.overwrite, existing) {
            (false, Some(mut t)) => {
                if t.columns.is_none() {
                    t.columns = Some(metas.clone());
                }
                t
            }
            (true, Some(mut t)) => {
                t.columns = Some(metas.clone());
                t.set_groups(Vec::new());
                t
            }
            (_, None) => TableObj {
                kind: if l.temporary {
                    TKind::Temp
                } else {
                    TKind::Table
                },
                columns: Some(metas.clone()),
                groups: Vec::new(),
                history: Vec::new(),
                preexisting: false,
                uris: None,
            },
        };
        t.add_group(group);
        self.record(format!(
            "{} {key} from files {uri_text}",
            if l.overwrite {
                "overwrites"
            } else {
                "loads into"
            }
        ));
        self.store_table(&mut st, &key, t);
        Ok(st)
    }

    // ------------------------------------------------------------------ other statements

    fn exec_raw(&mut self, text: &str, st: State) -> R<State> {
        let words: Vec<String> = text
            .split_whitespace()
            .take(6)
            .map(|w| {
                w.trim_matches(|c: char| !c.is_alphanumeric() && c != '_')
                    .to_ascii_uppercase()
            })
            .collect();
        let w = |k: usize| words.get(k).map(String::as_str).unwrap_or("");
        let head = (w(0), w(1));
        let no_data = match head {
            ("GRANT", _) | ("REVOKE", _) => true,
            ("CREATE" | "ALTER" | "DROP", _) => {
                let rest: Vec<&str> = words[1..].iter().map(String::as_str).collect();
                let rest: Vec<&str> = rest
                    .into_iter()
                    .filter(|x| {
                        !matches!(
                            *x,
                            "OR" | "REPLACE" | "IF" | "NOT" | "EXISTS" | "TEMP" | "TEMPORARY"
                        )
                    })
                    .collect();
                matches!(
                    rest.first().copied().unwrap_or(""),
                    "MODEL"
                        | "ROW"
                        | "ALL"
                        | "SEARCH"
                        | "VECTOR"
                        | "CAPACITY"
                        | "RESERVATION"
                        | "ASSIGNMENT"
                        | "CONNECTION"
                        | "SCHEMA"
                        | "VIEW"
                        | "MATERIALIZED"
                        | "ORGANIZATION"
                        | "PROJECT"
                        | "BI_CAPACITY"
                        | "DATA"
                        | "AGGREGATE"
                )
            }
            _ => false,
        };
        if !no_data {
            return Err(Stop::Input(LineageError::Parse {
                what: format!("the statement at {}", self.where_()),
                message: format!(
                    "`{}` is not a statement this engine interprets",
                    words.join(" ")
                ),
            }));
        }
        self.record(format!(
            "{}: changes no table data",
            words.join(" ").to_lowercase()
        ));
        Ok(st)
    }
}

/// A column definition's metadata.
pub(crate) fn col_meta(c: &ColumnDef) -> ColMeta {
    ColMeta {
        name: c.name.value.clone(),
        data_type: Some(c.data_type.clone()),
        default: c.default.as_ref().map(|e| Rc::new(e.clone())),
    }
}

fn visible_indices(schema: &Schema) -> Vec<usize> {
    schema.visible().map(|(k, _)| k).collect()
}

fn path_text(p: &[Ident]) -> String {
    p.iter()
        .map(|i| i.value.to_lowercase())
        .collect::<Vec<_>>()
        .join(".")
}

/// Whether every row a clause kind applies to gets `col` set or is deleted: the clauses up to the
/// first unconditional one each set it or delete.
fn clauses_cover(clauses: &[MergeClause], kind: MergeMatch, col: &str) -> bool {
    for c in clauses.iter().filter(|c| c.kind == kind) {
        let ok = match &c.action {
            MergeAction::Update(a) => a
                .iter()
                .any(|x| x.target.len() == 1 && x.target[0].value.eq_ignore_ascii_case(col)),
            MergeAction::Delete => true,
            MergeAction::Insert { .. } => false,
        };
        if !ok {
            return false;
        }
        if c.condition.is_none() {
            return true;
        }
    }
    false
}

/// Whether every row a clause kind applies to is deleted.
fn clauses_delete(clauses: &[MergeClause], kind: MergeMatch) -> bool {
    for c in clauses.iter().filter(|c| c.kind == kind) {
        if !matches!(c.action, MergeAction::Delete) {
            return false;
        }
        if c.condition.is_none() {
            return true;
        }
    }
    false
}

fn assign_all_cover(assign: &[Assignment]) -> bool {
    assign.iter().all(|a| a.target.len() == 1)
}

/// Rows that surely exist: built from constants with no condition.
fn certain_row(r: &ARow) -> bool {
    r.rows.i.is_empty()
        && !r.rows.d.is_empty()
        && r.rows
            .d
            .iter()
            .all(|n| matches!(n, Node::Origin(Origin::Constant { text }) if text == "ROW"))
}

fn certain_group(g: &RowGroup) -> bool {
    g.rows.i.is_empty()
        && !g.rows.d.is_empty()
        && g.rows
            .d
            .iter()
            .all(|n| matches!(n, Node::Origin(Origin::Constant { text }) if text == "ROW"))
}

fn field_type(ty: &DataType, name: &str) -> Option<DataType> {
    match ty {
        DataType::Struct(fields) => fields
            .iter()
            .find(|f| {
                f.name
                    .as_ref()
                    .is_some_and(|n| n.value.eq_ignore_ascii_case(name))
            })
            .map(|f| f.data_type.clone()),
        _ => None,
    }
}

fn field_names(fields: &[StructField]) -> Vec<String> {
    fields
        .iter()
        .enumerate()
        .map(|(k, f)| {
            f.name
                .as_ref()
                .map(|n| n.value.clone())
                .unwrap_or_else(|| format!("_field_{}", k + 1))
        })
        .collect()
}

fn collect_strings(e: &Expr, out: &mut Vec<String>) {
    match e {
        Expr::Literal(Literal::String(s)) => out.push(s.value.clone()),
        Expr::Array { elements, .. } => {
            for x in elements {
                collect_strings(x, out);
            }
        }
        _ => {}
    }
}

#[derive(Debug, Default)]
struct LoadRest {
    columns: Vec<ColMeta>,
    partition_columns: Vec<ColMeta>,
    uris: Vec<String>,
}

/// Read the clauses after the table name of `LOAD DATA`.
fn parse_load_rest(rest: &str) -> Result<LoadRest, String> {
    let tokens: Vec<kumosql_sql::Token> = kumosql_sql::tokenize(rest)
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|t| !t.is_trivia())
        .collect();
    let mut out = LoadRest::default();
    let text = |t: &kumosql_sql::Token| t.text.clone();
    // a column list right after the name
    let mut i = 0;
    let matching = |start: usize| -> Option<usize> {
        let mut depth = 0i32;
        for (k, t) in tokens.iter().enumerate().skip(start) {
            match t.text.as_str() {
                "(" => depth += 1,
                ")" => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(k);
                    }
                }
                _ => {}
            }
        }
        None
    };
    let defs = |from: usize, to: usize| -> Result<Vec<ColMeta>, String> {
        let body = &rest[tokens[from].span.start..tokens[to].span.end];
        let sql = format!("CREATE TABLE __kumo_load {body}");
        match kumosql_sql::parse_statement(&sql).map_err(|e| e.to_string())? {
            Statement::CreateTable(ct) => Ok(ct.columns.iter().map(col_meta).collect()),
            _ => Err("expected column definitions".to_string()),
        }
    };
    if tokens.first().is_some_and(|t| t.text == "(") {
        let end = matching(0).ok_or("unclosed column list")?;
        out.columns = defs(0, end)?;
        i = end + 1;
    }
    while i < tokens.len() {
        let w = text(&tokens[i]).to_ascii_uppercase();
        if w == "URIS" {
            // uris = 'x' | uris = ['x', 'y']
            let mut k = i + 1;
            while k < tokens.len() && tokens[k].text != "," && tokens[k].text != ")"
                || (k < tokens.len() && in_brackets(&tokens, i, k))
            {
                if let kumosql_sql::TokenKind::String { value, .. } = &tokens[k].kind {
                    out.uris.push(value.clone());
                }
                k += 1;
            }
            i = k;
            continue;
        }
        if w == "PARTITION"
            && i > 0
            && tokens[i - 1].text.eq_ignore_ascii_case("WITH")
            && tokens
                .get(i + 1)
                .is_some_and(|t| t.text.eq_ignore_ascii_case("COLUMNS"))
        {
            if tokens.get(i + 2).is_some_and(|t| t.text == "(") {
                let end = matching(i + 2).ok_or("unclosed partition column list")?;
                out.partition_columns = defs(i + 2, end)?;
                i = end + 1;
                continue;
            }
            return Err(
                "WITH PARTITION COLUMNS without a column list: list the columns".to_string(),
            );
        }
        i += 1;
    }
    out.uris.sort();
    out.uris.dedup();
    if out.uris.is_empty() {
        return Err("no uris".to_string());
    }
    Ok(out)
}

fn in_brackets(tokens: &[kumosql_sql::Token], from: usize, at: usize) -> bool {
    let mut depth = 0i32;
    for t in &tokens[from..at] {
        match t.text.as_str() {
            "[" => depth += 1,
            "]" => depth -= 1,
            _ => {}
        }
    }
    depth > 0
}

/// Above this many row groups in a table, a statement that may or may not change a group
/// changes it in place (joining old and new values) instead of splitting it in two.
const MAX_SPLIT_GROUPS: usize = 96;

/// Add a group, absorbing it into one with the same id.
fn push_group(groups: &mut Vec<RowGroup>, g: RowGroup) {
    match groups.iter_mut().find(|x| x.id == g.id) {
        Some(x) => {
            x.absorb(&g);
        }
        None => groups.push(g),
    }
}

/// `target.c = source.k` (either side first): the target column and the source column.
fn key_equality(cond: &Expr, target: &str, source: &str) -> Option<(String, String)> {
    let Expr::BinaryOp {
        left,
        op: BinaryOperator::Eq,
        right,
    } = strip_nested(cond)
    else {
        return None;
    };
    let side = |e: &Expr| -> Option<(String, String)> {
        let p = strip_nested(e).column_parts()?;
        (p.len() == 2).then(|| (p[0].to_lowercase(), p[1].to_lowercase()))
    };
    let (l, r) = (side(left)?, side(right)?);
    if target == source {
        return None;
    }
    if l.0 == target && r.0 == source {
        Some((l.1, r.1))
    } else if r.0 == target && l.0 == source {
        Some((r.1, l.1))
    } else {
        None
    }
}

/// The group's rows all have a non-NULL key that some row of the (unchanged) table matches.
fn key_holds(g: &RowGroup, key: &(String, String, String), st: &State) -> bool {
    g.keys.contains(key)
        && st.unchanged(&key.1)
        && g.cols.get(&key.0).is_some_and(|v| !v.dom.may_be_null())
}
