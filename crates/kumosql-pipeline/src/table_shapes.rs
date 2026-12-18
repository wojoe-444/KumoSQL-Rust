//! The columns of real tables over the loaded job scripts, as their DDL shapes them, in run order.
//!
//! An `INSERT` without a column list fills its table by position, so its lineage needs the
//! table's columns, in order, as they were when it ran. Loaded job history often holds the DDL
//! that gives them in jobs of its own: `CREATE TABLE t (a INT64, ...)` (with `IF NOT EXISTS`,
//! `OR REPLACE`, `PARTITION BY` ...), `CREATE TABLE t AS SELECT` with named outputs, `CREATE
//! TABLE t LIKE / COPY / CLONE s`, `ALTER TABLE t ADD COLUMN / DROP COLUMN / RENAME COLUMN /
//! RENAME TO`, `DROP TABLE`. [`TableShapes`] replays them in the order they ran (each script at its
//! first and at its last run, statements in script order) and answers "what were the columns of
//! `t` just before statement `n` of this script ran".
//!
//! Reads only the SQL text already loaded; nothing here contacts BigQuery.

use std::collections::{BTreeMap, HashMap};

use kumosql_sql::ast::{AlterAction, CopyKind, ObjectName, Statement};
use kumosql_sql::scripts::{script_tree, NodeKind, ScriptNode};

/// What one statement does to a table's columns.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Change {
    /// `CREATE TABLE`: its columns (`None` when a query's output names are not all known), and
    /// whether they are a declared definition (a column list or `LIKE`) rather than a query's.
    Create {
        columns: Option<Vec<String>>,
        declared: bool,
        if_not_exists: bool,
    },
    /// `CREATE TABLE t LIKE / COPY / CLONE source`: the source's columns.
    CopyOf {
        source: String,
        declared: bool,
        if_not_exists: bool,
    },
    AddColumn {
        name: String,
    },
    DropColumn {
        name: String,
    },
    RenameColumn {
        from: String,
        to: String,
    },
    /// `ALTER TABLE t RENAME TO new`: the columns move to `new`.
    RenameTo {
        to: String,
    },
    /// `DROP TABLE`.
    Drop,
}

#[derive(Debug, Clone)]
struct Event {
    /// When it ran: the script's first or last run (RFC 3339 text; empty when unknown).
    time: String,
    /// The script, by its place among the loaded inputs.
    script: (usize, usize),
    /// Its number in the script (1-based, as the job steps number statements).
    statement: usize,
    table: String,
    change: Change,
}

/// A table's columns at one point of the replay.
#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    /// The table exists with these columns; `declared` when a definition (not a query) gave them.
    Known {
        columns: Vec<String>,
        declared: bool,
    },
    /// The table exists, but its columns are not known.
    Unknown,
}

/// Where a statement of a loaded script ran, for [`TableShapes::before`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Place {
    /// The script's place among the loaded inputs.
    pub script: (usize, usize),
    /// The time of the script's latest run (RFC 3339 text; empty when unknown).
    pub last: String,
}

/// The DDL of every loaded script that shapes a real table, in run order.
#[derive(Debug, Clone, Default)]
pub(crate) struct TableShapes {
    events: Vec<Event>,
    /// Columns of tables no loaded DDL defines (a warehouse schema snapshot, the declared
    /// schema), for the source of a `LIKE`, `COPY` or `CLONE`.
    outside: BTreeMap<String, Vec<String>>,
}

impl TableShapes {
    /// Add the DDL of one script: `project` and `dataset` complete its unqualified names, `first`
    /// and `last` are its first and latest run times (RFC 3339 text, empty when unknown).
    pub(crate) fn add_script(
        &mut self,
        text: &str,
        project: &str,
        dataset: &str,
        script: (usize, usize),
        first: &str,
        last: &str,
    ) {
        if !mentions_ddl(text) {
            return;
        }
        let mut found: Vec<(usize, String, Change)> = Vec::new();
        let mut number = 0usize;
        walk(&script_tree(text), false, &mut number, &mut |n, header| {
            for (table, change) in changes(header, project, dataset) {
                found.push((n, table, change));
            }
        });
        let mut times = vec![first.to_string()];
        if last != first {
            times.push(last.to_string());
        }
        for time in times {
            for (statement, table, change) in &found {
                self.events.push(Event {
                    time: time.clone(),
                    script,
                    statement: *statement,
                    table: table.clone(),
                    change: change.clone(),
                });
            }
        }
        self.events.sort_by(|a, b| {
            (&a.time, a.script, a.statement).cmp(&(&b.time, b.script, b.statement))
        });
    }

    /// The sources of every `LIKE`, `COPY` and `CLONE`, whose columns may come from outside.
    pub(crate) fn copy_sources(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .events
            .iter()
            .filter_map(|e| match &e.change {
                Change::CopyOf { source, .. } => Some(source.clone()),
                _ => None,
            })
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// Columns of a table no loaded DDL defines (key as [`TableShapes::copy_sources`] gives it).
    pub(crate) fn set_outside(&mut self, table: &str, columns: Vec<String>) {
        if !columns.is_empty() {
            self.outside.insert(table.to_lowercase(), columns);
        }
    }

    /// The columns of `table` (a key completed with the script's project and dataset) just before
    /// statement `statement` of the script at `place` ran, when the loaded DDL gives them.
    pub(crate) fn before(
        &self,
        table: &str,
        place: &Place,
        statement: usize,
    ) -> Option<Vec<String>> {
        let mut states: HashMap<String, State> = HashMap::new();
        for event in &self.events {
            let applies = if event.script == place.script {
                // the script's own statements, once, at its latest run
                event.time == place.last && event.statement < statement
            } else {
                (&event.time, event.script) < (&place.last, place.script)
            };
            if applies {
                self.apply(&mut states, event);
            }
        }
        match lookup(&states, table)? {
            State::Known { columns, .. } => Some(columns.clone()),
            State::Unknown => None,
        }
    }

    /// Every table whose columns the loaded DDL last declared (a `CREATE TABLE t (...)` or `LIKE`,
    /// then any `ALTER`s), with those columns, after every loaded script ran. A table a query
    /// last defined is left out (its writer's outputs give its columns), as is one whose columns
    /// became unknown; a table dropped or renamed away keeps the columns it last had.
    pub(crate) fn declared(&self) -> BTreeMap<String, Vec<String>> {
        let mut states: HashMap<String, State> = HashMap::new();
        let mut last: BTreeMap<String, State> = BTreeMap::new();
        for event in &self.events {
            self.apply(&mut states, event);
            for table in [Some(&event.table), renamed_to(&event.change)]
                .into_iter()
                .flatten()
            {
                if let Some(state) = states.get(table) {
                    last.insert(table.clone(), state.clone());
                }
            }
        }
        last.into_iter()
            .filter_map(|(table, state)| match state {
                State::Known {
                    columns,
                    declared: true,
                } if !columns.is_empty() => Some((table, columns)),
                _ => None,
            })
            .collect()
    }

    fn apply(&self, states: &mut HashMap<String, State>, event: &Event) {
        let table = &event.table;
        match &event.change {
            Change::Create {
                columns,
                declared,
                if_not_exists,
            } => {
                if *if_not_exists && states.contains_key(table) {
                    return;
                }
                let state = match columns {
                    Some(columns) => State::Known {
                        columns: columns.clone(),
                        declared: *declared,
                    },
                    None => State::Unknown,
                };
                states.insert(table.clone(), state);
            }
            Change::CopyOf {
                source,
                declared,
                if_not_exists,
            } => {
                if *if_not_exists && states.contains_key(table) {
                    return;
                }
                let columns = match lookup(states, source) {
                    Some(State::Known { columns, .. }) => Some(columns.clone()),
                    Some(State::Unknown) => None,
                    None => self.outside.get(source).cloned(),
                };
                let state = match columns {
                    Some(columns) => State::Known {
                        columns,
                        declared: *declared,
                    },
                    None => State::Unknown,
                };
                states.insert(table.clone(), state);
            }
            Change::AddColumn { name } => {
                match states.entry(table.clone()).or_insert(State::Unknown) {
                    State::Known { columns, .. } => {
                        if !columns.iter().any(|c| c.eq_ignore_ascii_case(name)) {
                            columns.push(name.clone());
                        }
                    }
                    State::Unknown => {}
                }
            }
            Change::DropColumn { name } => {
                if let State::Known { columns, .. } =
                    states.entry(table.clone()).or_insert(State::Unknown)
                {
                    columns.retain(|c| !c.eq_ignore_ascii_case(name));
                }
            }
            Change::RenameColumn { from, to } => {
                if let State::Known { columns, .. } =
                    states.entry(table.clone()).or_insert(State::Unknown)
                {
                    for column in columns.iter_mut() {
                        if column.eq_ignore_ascii_case(from) {
                            *column = to.clone();
                        }
                    }
                }
            }
            Change::RenameTo { to } => {
                let state = states.remove(table).unwrap_or(State::Unknown);
                states.insert(to.clone(), state);
            }
            Change::Drop => {
                states.remove(table);
            }
        }
    }
}

fn renamed_to(change: &Change) -> Option<&String> {
    match change {
        Change::RenameTo { to } => Some(to),
        _ => None,
    }
}

/// The state of `table`: its own key, or for a partial name the one key that ends that way.
fn lookup<'s>(states: &'s HashMap<String, State>, table: &str) -> Option<&'s State> {
    let key = table.to_lowercase();
    if let Some(found) = states.get(&key) {
        return Some(found);
    }
    let tail = format!(".{key}");
    let mut ends = states.iter().filter(|(k, _)| k.ends_with(&tail));
    let first = ends.next()?;
    ends.next().is_none().then_some(first.1)
}

/// Whether the text may hold a statement that shapes a table.
fn mentions_ddl(text: &str) -> bool {
    let upper = text.to_ascii_uppercase();
    upper.contains("CREATE") || upper.contains("ALTER") || upper.contains("DROP")
}

/// Number every statement as the job steps do (depth first, procedure bodies included) and call
/// `found` with each one outside a procedure body.
fn walk(
    nodes: &[ScriptNode],
    in_procedure: bool,
    number: &mut usize,
    found: &mut dyn FnMut(usize, &str),
) {
    for node in nodes {
        if node.kind == NodeKind::Stmt {
            *number += 1;
            if !in_procedure {
                found(*number, &node.header);
            }
            continue;
        }
        for branch in &node.branches {
            walk(
                branch,
                in_procedure || node.kind == NodeKind::Procedure,
                number,
                found,
            );
        }
    }
}

/// `name` completed with the script's project and dataset, in lower case.
pub(crate) fn table_key(name: &ObjectName, project: &str, dataset: &str) -> Option<String> {
    let table = name.table_name();
    if table.name.is_empty() {
        return None;
    }
    if table
        .dataset
        .as_deref()
        .is_some_and(|d| d.eq_ignore_ascii_case("_SESSION"))
    {
        return None;
    }
    let mut parts: Vec<String> = [table.project, table.dataset, Some(table.name)]
        .into_iter()
        .flatten()
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() == 1 && !dataset.is_empty() {
        parts.insert(0, dataset.to_string());
    }
    if parts.len() == 2 && !project.is_empty() {
        parts.insert(0, project.to_string());
    }
    Some(parts.join(".").to_lowercase())
}

/// What one statement does to the columns of the real tables it names.
fn changes(text: &str, project: &str, dataset: &str) -> Vec<(String, Change)> {
    let head: String = text
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect::<String>()
        .to_ascii_uppercase();
    if !matches!(head.as_str(), "CREATE" | "ALTER" | "DROP") {
        return Vec::new();
    }
    let Ok(statement) = kumosql_sql::parse_statement(text) else {
        return Vec::new();
    };
    let key = |name: &ObjectName| table_key(name, project, dataset);
    let mut out = Vec::new();
    match statement {
        Statement::CreateTable(create) => {
            if create.temporary {
                return out;
            }
            let Some(table) = key(&create.name) else {
                return out;
            };
            let declared_names: Vec<String> = create
                .columns
                .iter()
                .map(|c| c.name.value.clone())
                .collect();
            let change = if let Some(query) = &create.query {
                let columns = if declared_names.is_empty() {
                    query
                        .output_names()
                        .filter(|names| !names.is_empty() && !names.iter().any(|n| n == "*"))
                } else {
                    Some(declared_names)
                };
                Change::Create {
                    columns,
                    declared: false,
                    if_not_exists: create.if_not_exists,
                }
            } else if let Some(copy) = &create.copy {
                let Some(source) = key(&copy.source) else {
                    return out;
                };
                Change::CopyOf {
                    source,
                    declared: copy.kind == CopyKind::Like,
                    if_not_exists: create.if_not_exists,
                }
            } else if !declared_names.is_empty() {
                Change::Create {
                    columns: Some(declared_names),
                    declared: true,
                    if_not_exists: create.if_not_exists,
                }
            } else {
                return out;
            };
            out.push((table, change));
        }
        Statement::AlterTable(alter) => {
            let Some(table) = key(&alter.name) else {
                return out;
            };
            for action in &alter.actions {
                let change = match action {
                    AlterAction::AddColumn { column, .. } => Change::AddColumn {
                        name: column.name.value.clone(),
                    },
                    AlterAction::DropColumn { name, .. } => Change::DropColumn {
                        name: name.value.clone(),
                    },
                    AlterAction::RenameColumn { from, to, .. } => Change::RenameColumn {
                        from: from.value.clone(),
                        to: to.value.clone(),
                    },
                    AlterAction::RenameTo(to) => {
                        let Some(to) = renamed_key(&table, to, project, dataset) else {
                            continue;
                        };
                        Change::RenameTo { to }
                    }
                    _ => continue,
                };
                out.push((table.clone(), change));
            }
        }
        Statement::Drop(drop) if drop.object_type.is_relation() => {
            if let Some(table) = key(&drop.name) {
                out.push((table, Change::Drop));
            }
        }
        _ => {}
    }
    out
}

/// The key a table renamed from `old` to `to` has: a bare new name stays in the old dataset.
pub(crate) fn renamed_key(
    old: &str,
    to: &ObjectName,
    project: &str,
    dataset: &str,
) -> Option<String> {
    let name = to.table_name();
    if name.name.is_empty() {
        return None;
    }
    if name.dataset.is_none() {
        let mut parts: Vec<&str> = old.split('.').collect();
        parts.pop();
        parts.push(&name.name);
        return Some(parts.join(".").to_lowercase());
    }
    table_key(to, project, dataset)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(script: usize, last: &str) -> Place {
        Place {
            script: (0, script),
            last: last.into(),
        }
    }

    #[test]
    fn ddl_replays_in_run_order() {
        let mut shapes = TableShapes::default();
        shapes.add_script(
            "CREATE TABLE t (a INT64, b INT64)",
            "p",
            "d",
            (0, 0),
            "1",
            "1",
        );
        shapes.add_script(
            "ALTER TABLE d.t ADD COLUMN c STRING, DROP COLUMN a",
            "p",
            "",
            (0, 1),
            "2",
            "2",
        );
        shapes.add_script(
            "ALTER TABLE p.d.t RENAME COLUMN b TO bee",
            "",
            "",
            (0, 2),
            "3",
            "3",
        );
        assert_eq!(shapes.before("p.d.t", &place(9, "0"), 1), None);
        assert_eq!(
            shapes.before("p.d.t", &place(9, "15"), 1),
            Some(vec!["a".into(), "b".into()])
        );
        assert_eq!(
            shapes.before("p.d.t", &place(9, "4"), 1),
            Some(vec!["bee".into(), "c".into()])
        );
        assert_eq!(
            shapes.declared()["p.d.t"],
            vec!["bee".to_string(), "c".to_string()]
        );
    }

    #[test]
    fn a_scripts_own_statements_count_in_order() {
        let mut shapes = TableShapes::default();
        shapes.add_script(
            "CREATE TABLE IF NOT EXISTS d.t (a INT64);\nINSERT INTO d.t SELECT 1;\n\
             ALTER TABLE d.t ADD COLUMN b INT64;\nINSERT INTO d.t SELECT 1, 2;",
            "p",
            "",
            (0, 0),
            "1",
            "5",
        );
        let at = place(0, "5");
        assert_eq!(shapes.before("p.d.t", &at, 2), Some(vec!["a".into()]));
        assert_eq!(
            shapes.before("p.d.t", &at, 4),
            Some(vec!["a".into(), "b".into()])
        );
    }

    #[test]
    fn renames_likes_and_queries() {
        let mut shapes = TableShapes::default();
        shapes.add_script(
            "CREATE TABLE d.base (a INT64, b INT64);\nCREATE TABLE d.copy LIKE d.base;\n\
             ALTER TABLE d.copy RENAME TO moved;\nCREATE TABLE d.q AS SELECT x AS a, y FROM d.src;\n\
             CREATE TABLE d.s AS SELECT * FROM d.src;",
            "p",
            "",
            (0, 0),
            "",
            "",
        );
        let end = place(1, "");
        assert_eq!(
            shapes.before("p.d.moved", &end, 1),
            Some(vec!["a".into(), "b".into()])
        );
        assert_eq!(shapes.before("p.d.copy", &end, 1), None);
        assert_eq!(
            shapes.before("p.d.q", &end, 1),
            Some(vec!["a".into(), "y".into()])
        );
        assert_eq!(shapes.before("p.d.s", &end, 1), None);
        let declared = shapes.declared();
        assert!(declared.contains_key("p.d.moved") && declared.contains_key("p.d.copy"));
        assert!(!declared.contains_key("p.d.q"));
    }
}
