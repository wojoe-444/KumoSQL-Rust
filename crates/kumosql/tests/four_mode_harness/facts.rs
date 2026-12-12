//! Independent checks of the facts a mode may rely on, against a concrete database. They are
//! used to re-check a prover counterexample (it must respect the facts of its mode) and to
//! validate a fixture's below-mode witness (it must break the facts of the weakest mode and keep
//! the facts of the modes below it). Nothing here asks the prover.
//!
//! Key semantics follow the prover and the shared corpus: a unique key compares as `GROUP BY`
//! does, so two NULL keys are equal.

use std::collections::BTreeSet;

use kumosql::prover::eval::{same_bag, Relation, Table};
use kumosql::prover::{evaluate_sql, Database};

use crate::format::Case;

/// The table a name refers to: its exact normalized key, else the one table whose key ends in
/// the name (or the other way round). A name that fits two tables finds none.
pub fn find_table<'a>(db: &'a Database, name: &str) -> Option<&'a Table> {
    let wanted = name.to_lowercase();
    if let Some(t) = db.tables.get(&wanted) {
        return Some(t);
    }
    let mut found = None;
    for (key, t) in &db.tables {
        if key.ends_with(&format!(".{wanted}")) || wanted.ends_with(&format!(".{key}")) {
            if found.is_some() {
                return None;
            }
            found = Some(t);
        }
    }
    found
}

pub fn column_index(table: &Table, column: &str) -> Option<usize> {
    table
        .columns
        .iter()
        .position(|c| c.eq_ignore_ascii_case(column))
}

/// The first explicit contract the database breaks, if any.
pub fn broken_contract(case: &Case, db: &Database) -> Option<String> {
    let c = &case.contracts;
    for (table, columns) in &c.not_null {
        let Some(t) = find_table(db, table) else {
            continue;
        };
        for column in columns {
            let Some(i) = column_index(t, column) else {
                continue;
            };
            if t.rows.iter().any(|r| r[i].is_null()) {
                return Some(format!("NULL in {table}.{column}, declared NOT NULL"));
            }
        }
    }
    for (table, keys) in &c.unique_keys {
        let Some(t) = find_table(db, table) else {
            continue;
        };
        for key in keys {
            let idx: Option<Vec<usize>> = key.iter().map(|k| column_index(t, k)).collect();
            let Some(idx) = idx else { continue };
            let mut seen = BTreeSet::new();
            for row in &t.rows {
                let tuple: Vec<String> = idx.iter().map(|&i| row[i].group_key()).collect();
                if !seen.insert(tuple) {
                    return Some(format!("duplicate key {key:?} in {table}"));
                }
            }
        }
    }
    for (table, fks) in &c.foreign_keys {
        let Some(t) = find_table(db, table) else {
            continue;
        };
        for fk in fks {
            let Some(parent) = find_table(db, &fk.parent) else {
                continue;
            };
            let child: Option<Vec<usize>> = fk.columns.iter().map(|k| column_index(t, k)).collect();
            let par: Option<Vec<usize>> = fk
                .parent_columns
                .iter()
                .map(|k| column_index(parent, k))
                .collect();
            let (Some(child), Some(par)) = (child, par) else {
                continue;
            };
            let parents: BTreeSet<Vec<String>> = parent
                .rows
                .iter()
                .map(|r| par.iter().map(|&i| r[i].group_key()).collect())
                .collect();
            for row in &t.rows {
                if child.iter().any(|&i| row[i].is_null()) {
                    continue;
                }
                let tuple: Vec<String> = child.iter().map(|&i| row[i].group_key()).collect();
                if !parents.contains(&tuple) {
                    return Some(format!(
                        "{table}.{:?} has no parent row in {}",
                        fk.columns, fk.parent
                    ));
                }
            }
        }
    }
    None
}

/// What checking the project models against a database found.
#[derive(Debug, PartialEq, Eq)]
pub enum ModelCheck {
    /// Every model table holds exactly the output of its definition.
    Holds,
    /// This model table differs from the output of its definition.
    Broken(String),
    /// The evaluator cannot run a model, so nothing is known.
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
        let stored = find_table(db, name)
            .map(|t| Relation {
                columns: t.columns.clone(),
                rows: t.rows.clone(),
            })
            .unwrap_or(Relation {
                columns: output.columns.clone(),
                rows: Vec::new(),
            });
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
