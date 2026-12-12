//! Independent checks of the facts a mode may rely on, against a concrete database. They are
//! used to re-check a prover counterexample (it must respect the facts of its mode) and to
//! validate a fixture's below-mode witness (it must break the facts of the weakest mode and keep
//! the facts of the modes below it). Nothing here asks the prover.
//!
//! Every check fails closed. A contract the database cannot be shown to keep is never read as
//! kept: a table name that fits two tables, a column the table lacks, a row shorter than its
//! columns and a database that folds two table names into one are all `Unresolved`, and a foreign
//! key whose parent table is missing is broken as soon as a child row needs a parent.
//!
//! Key semantics follow the prover and the shared corpus: a unique key compares as `GROUP BY`
//! does, so two NULL keys are equal.

use std::collections::BTreeSet;

use kumosql::prover::eval::{same_bag, Relation, Table};
use kumosql::prover::schema::normalize_table_key;
use kumosql::prover::{evaluate_sql, Database, Value};

use crate::format::Case;

/// What looking a table up by name found.
pub enum Lookup<'a> {
    Found(&'a Table),
    /// No table has the name. An absent table holds no rows.
    Missing,
    /// The name fits two tables (`orders` against `a.orders` and `b.orders`): it says nothing
    /// about either.
    Ambiguous,
}

/// The table a name refers to: its exact normalized key, else the one table whose key ends in
/// the name (or the other way round). A name that fits two tables is ambiguous, never guessed.
pub fn lookup<'a>(db: &'a Database, name: &str) -> Lookup<'a> {
    let wanted = normalize_table_key(name);
    if let Some(t) = db.tables.get(&wanted) {
        return Lookup::Found(t);
    }
    let mut found = None;
    for (key, t) in &db.tables {
        if key.ends_with(&format!(".{wanted}")) || wanted.ends_with(&format!(".{key}")) {
            if found.is_some() {
                return Lookup::Ambiguous;
            }
            found = Some(t);
        }
    }
    found.map_or(Lookup::Missing, Lookup::Found)
}

pub fn column_index(table: &Table, column: &str) -> Option<usize> {
    table
        .columns
        .iter()
        .position(|c| c.eq_ignore_ascii_case(column))
}

/// A database from `(table, columns, rows)`, or why the tables cannot be one. Table names fold
/// to one key, so two names that differ only by case would silently become one table and the
/// second would replace the first; a column list may not repeat a name case-insensitively; every
/// row needs exactly one cell per column.
pub fn build_database<'a>(
    tables: impl IntoIterator<Item = (&'a str, Vec<String>, Vec<Vec<Value>>)>,
) -> Result<Database, String> {
    let mut db = Database::new();
    for (name, columns, rows) in tables {
        let key = normalize_table_key(name);
        if key.is_empty() {
            return Err("a table has no name".into());
        }
        if db.tables.contains_key(&key) {
            return Err(format!(
                "two tables fold to {key}: table names that differ only by case are one table here, so which rows belong to which is unknowable"
            ));
        }
        for (i, c) in columns.iter().enumerate() {
            if columns[..i].iter().any(|d| d.eq_ignore_ascii_case(c)) {
                return Err(format!(
                    "table {name} lists column {c} twice (names compare case-insensitively)"
                ));
            }
        }
        if let Some((i, row)) = rows
            .iter()
            .enumerate()
            .find(|(_, r)| r.len() != columns.len())
        {
            return Err(format!(
                "row {i} of {name} has {} cell(s) for {} column(s)",
                row.len(),
                columns.len()
            ));
        }
        db.insert(&key, Table { columns, rows });
    }
    Ok(db)
}

/// What checking the explicit contracts of a case against a database found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContractCheck {
    /// Every declared contract demonstrably holds.
    Holds,
    /// This contract does not hold.
    Broken(String),
    /// The database does not let a contract be checked, so none may be assumed kept.
    Unresolved(String),
}

impl ContractCheck {
    pub fn is_broken(&self) -> bool {
        matches!(self, ContractCheck::Broken(_))
    }
}

/// Whether the database keeps the explicit contracts of a case. A broken contract is reported
/// before one that cannot be resolved.
pub fn contract_check(case: &Case, db: &Database) -> ContractCheck {
    let mut unresolved: Option<String> = None;
    let mut note = |why: String| {
        unresolved.get_or_insert(why);
    };
    let c = &case.contracts;
    for (table, columns) in &c.not_null {
        let t = match lookup(db, table) {
            Lookup::Found(t) => t,
            Lookup::Missing => continue,
            Lookup::Ambiguous => {
                note(format!("the table name {table} fits two tables"));
                continue;
            }
        };
        for column in columns {
            let Some(i) = column_index(t, column) else {
                note(format!(
                    "{table} has no column {column} to check NOT NULL on"
                ));
                continue;
            };
            for row in &t.rows {
                match row.get(i) {
                    Some(v) if v.is_null() => {
                        return ContractCheck::Broken(format!(
                            "NULL in {table}.{column}, declared NOT NULL"
                        ))
                    }
                    Some(_) => {}
                    None => note(format!("a row of {table} has no cell for {column}")),
                }
            }
        }
    }
    for (table, keys) in &c.unique_keys {
        let t = match lookup(db, table) {
            Lookup::Found(t) => t,
            Lookup::Missing => continue,
            Lookup::Ambiguous => {
                note(format!("the table name {table} fits two tables"));
                continue;
            }
        };
        for key in keys {
            let idx: Option<Vec<usize>> = key.iter().map(|k| column_index(t, k)).collect();
            let Some(idx) = idx else {
                note(format!("{table} lacks a column of the key {key:?}"));
                continue;
            };
            let mut seen = BTreeSet::new();
            for row in &t.rows {
                let Some(tuple) = idx
                    .iter()
                    .map(|&i| row.get(i).map(Value::group_key))
                    .collect::<Option<Vec<String>>>()
                else {
                    note(format!("a row of {table} is shorter than its columns"));
                    continue;
                };
                if !seen.insert(tuple) {
                    return ContractCheck::Broken(format!("duplicate key {key:?} in {table}"));
                }
            }
        }
    }
    for (table, fks) in &c.foreign_keys {
        let t = match lookup(db, table) {
            Lookup::Found(t) => t,
            // no child rows, so no row needs a parent
            Lookup::Missing => continue,
            Lookup::Ambiguous => {
                note(format!("the table name {table} fits two tables"));
                continue;
            }
        };
        for fk in fks {
            let child: Option<Vec<usize>> = fk.columns.iter().map(|k| column_index(t, k)).collect();
            let Some(child) = child else {
                note(format!(
                    "{table} lacks a column of the foreign key {:?}",
                    fk.columns
                ));
                continue;
            };
            // the child rows that need a parent: every foreign-key cell non-NULL
            let mut needing: Vec<Vec<String>> = Vec::new();
            for row in &t.rows {
                let Some(cells) = child
                    .iter()
                    .map(|&i| row.get(i))
                    .collect::<Option<Vec<_>>>()
                else {
                    note(format!("a row of {table} is shorter than its columns"));
                    continue;
                };
                if cells.iter().any(|v| v.is_null()) {
                    continue;
                }
                needing.push(cells.iter().map(|v| v.group_key()).collect());
            }
            if needing.is_empty() {
                continue;
            }
            let parents: BTreeSet<Vec<String>> = match lookup(db, &fk.parent) {
                Lookup::Ambiguous => {
                    note(format!("the parent name {} fits two tables", fk.parent));
                    continue;
                }
                // an absent parent holds no rows, so a child row that needs one is orphaned
                Lookup::Missing => BTreeSet::new(),
                Lookup::Found(parent) => {
                    let par: Option<Vec<usize>> = fk
                        .parent_columns
                        .iter()
                        .map(|k| column_index(parent, k))
                        .collect();
                    let Some(par) = par else {
                        note(format!(
                            "the parent {} lacks a column of {:?}",
                            fk.parent, fk.parent_columns
                        ));
                        continue;
                    };
                    parent
                        .rows
                        .iter()
                        .filter_map(|r| {
                            par.iter()
                                .map(|&i| r.get(i).map(Value::group_key))
                                .collect::<Option<Vec<String>>>()
                        })
                        .collect()
                }
            };
            if needing.iter().any(|tuple| !parents.contains(tuple)) {
                return ContractCheck::Broken(format!(
                    "{table}.{:?} has no parent row in {}",
                    fk.columns, fk.parent
                ));
            }
        }
    }
    match unresolved {
        Some(why) => ContractCheck::Unresolved(why),
        None => ContractCheck::Holds,
    }
}

/// What checking the project models against a database found.
#[derive(Debug, PartialEq, Eq)]
pub enum ModelCheck {
    /// Every model table holds exactly the output of its definition.
    Holds,
    /// This model table differs from the output of its definition.
    Broken(String),
    /// The evaluator cannot run a model, or its name does not pick out one table: nothing is
    /// known.
    Unevaluable(String),
}

/// Whether each project model's table in `db` holds exactly what its definition returns there.
/// A model table the database does not mention is empty.
pub fn check_models(case: &Case, db: &Database) -> ModelCheck {
    for (name, sql) in &case.project_models {
        let output = match evaluate_sql(sql, db) {
            Ok(r) => r,
            Err(e) => return ModelCheck::Unevaluable(format!("{name}: {e}")),
        };
        let stored = match lookup(db, name) {
            Lookup::Found(t) => Relation {
                columns: t.columns.clone(),
                rows: t.rows.clone(),
            },
            Lookup::Missing => Relation {
                columns: output.columns.clone(),
                rows: Vec::new(),
            },
            Lookup::Ambiguous => {
                return ModelCheck::Unevaluable(format!("the model name {name} fits two tables"))
            }
        };
        if !same_bag(&stored, &output) {
            return ModelCheck::Broken(format!(
                "{name} holds {} row(s) but its definition returns {}",
                stored.rows.len(),
                output.rows.len()
            ));
        }
    }
    ModelCheck::Holds
}
