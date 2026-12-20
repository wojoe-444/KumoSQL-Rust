//! The premises a proof lists, checked on generated data independently of the prover.
//!
//! A premise is read from the exact assumption text through the four-mode harness's
//! classification (`evidence::classify`), never from words it contains. Each one gets an
//! executable check on a database, written here against `kumosql-eval` values:
//!
//! | Premise | Check on a database |
//! |---|---|
//! | errors scope | none on the data: a runtime error on one side is a scope boundary (`classify.rs`) |
//! | supplied names and types | holds by construction: generated tables have exactly the declared columns and types |
//! | `FLOAT64 values are never NaN` | violated when any FLOAT64 cell of any table is NaN |
//! | declared facts (the note, NOT NULL, keys, foreign keys) | every declared NOT NULL, unique key (NULLs equal, as `GROUP BY` groups them) and foreign key of the schema the prover received |
//! | anything else (ties, clocks, routines, exact arithmetic, name resolution, a discharged text, an unknown text) | undecided: the data cannot show it holds |
//!
//! The NaN check is conservative in one direction only: a base-table NaN is the only source it
//! sees. A NaN computed from infinities (`inf - inf`) is not detected, so a disagreement it causes
//! is reported as in-domain and fails loudly instead of hiding.

use kumosql::eval::{group_key, EvalType, Key, Value};
use kumosql::prover::ProverSchema;

use super::evidence::{classify as classify_assumption, Basis};
use super::generate::{Rows, Shape};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    /// Runtime errors are not modeled: the successful-results scope.
    Scope,
    /// Names and types the caller supplied.
    Schema,
    /// No FLOAT64 value is NaN.
    NoNan,
    /// Every declared fact of the prover's schema holds.
    Declared,
    /// Nothing on the data can show it.
    Undecidable,
}

#[derive(Debug, Clone)]
pub struct Premise {
    pub text: String,
    /// The four-mode source vocabulary (`scope`, `schema`, `declared_facts`, `discharged`,
    /// `external`, `unknown`).
    pub source: &'static str,
    pub check: Check,
    /// A declared or discharged premise the caller supplied with the question. Violating it is
    /// outside the question the caller asked; violating any other premise is outside a domain
    /// only the prover chose.
    pub authorized: bool,
}

impl Premise {
    pub fn from_text(text: &str, discharged: &[String]) -> Premise {
        let basis = classify_assumption(text, discharged);
        let check = match basis {
            Basis::Scope => Check::Scope,
            Basis::Schema => Check::Schema,
            Basis::Declared => Check::Declared,
            Basis::External("nan") => Check::NoNan,
            Basis::External(_) | Basis::Unknown | Basis::Discharged => Check::Undecidable,
        };
        Premise {
            text: text.to_string(),
            source: basis.source(),
            check,
            authorized: basis.is_authorized(),
        }
    }
}

pub fn premises(assumptions: &[String], discharged: &[String]) -> Vec<Premise> {
    assumptions
        .iter()
        .map(|a| Premise::from_text(a, discharged))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Holds,
    Violated(String),
    Undecided(String),
}

impl State {
    pub fn name(&self) -> &'static str {
        match self {
            State::Holds => "holds",
            State::Violated(_) => "violated",
            State::Undecided(_) => "undecided",
        }
    }
}

/// The shape a declared table name refers to: exact (case-insensitive) or the single dotted
/// suffix match, as the evaluator resolves names.
fn find(shapes: &[Shape], name: &str) -> Option<usize> {
    let norm = |s: &str| s.replace('`', "").to_lowercase();
    let key = norm(name);
    if let Some(i) = shapes.iter().position(|s| norm(&s.name) == key) {
        return Some(i);
    }
    let suffix = |long: &str, short: &str| {
        long.len() > short.len()
            && long.ends_with(short)
            && long.as_bytes()[long.len() - short.len() - 1] == b'.'
    };
    let hits: Vec<usize> = shapes
        .iter()
        .enumerate()
        .filter(|(_, s)| {
            let n = norm(&s.name);
            suffix(&n, &key) || suffix(&key, &n)
        })
        .map(|(i, _)| i)
        .collect();
    (hits.len() == 1).then(|| hits[0])
}

fn column(shape: &Shape, name: &str) -> Option<usize> {
    shape
        .columns
        .iter()
        .position(|(c, _)| c.eq_ignore_ascii_case(name))
}

fn key_of(row: &[Value], cols: &[usize]) -> Vec<Key> {
    cols.iter().map(|&c| group_key(&row[c])).collect()
}

/// Check every declared fact of `schema` on `rows`. Table and column names never reach a
/// message with data values: only names and row positions.
pub fn declared_state(schema: Option<&ProverSchema>, shapes: &[Shape], rows: &Rows) -> State {
    let Some(schema) = schema else {
        return State::Undecided(
            "the proof lists declared facts but no schema was supplied".into(),
        );
    };
    for (name, table) in &schema.tables {
        let has_facts = !table.not_null.is_empty()
            || !table.unique_keys.is_empty()
            || !table.foreign_keys.is_empty();
        if !table.functional_dependencies.is_empty() || !table.row_conditions.is_empty() {
            return State::Undecided(format!(
                "{name} declares functional dependencies or row conditions this check does not evaluate"
            ));
        }
        if !has_facts {
            continue;
        }
        let Some(t) = find(shapes, name) else {
            return State::Undecided(format!("declared table {name} is not generated"));
        };
        let shape = &shapes[t];
        let data = &rows.0[t];
        for c in &table.not_null {
            let Some(i) = column(shape, c) else {
                return State::Undecided(format!("declared column {name}.{c} is not generated"));
            };
            if let Some(r) = data.iter().position(|row| row[i].is_null()) {
                return State::Violated(format!("{name}.{c} is NULL in row {r}"));
            }
        }
        for key in &table.unique_keys {
            let Some(cols) = key
                .iter()
                .map(|c| column(shape, c))
                .collect::<Option<Vec<_>>>()
            else {
                return State::Undecided(format!("a key column of {name} is not generated"));
            };
            let mut seen = std::collections::BTreeMap::new();
            for (r, row) in data.iter().enumerate() {
                if let Some(first) = seen.insert(key_of(row, &cols), r) {
                    return State::Violated(format!(
                        "({}) repeats in {name} rows {first} and {r}",
                        key.join(", ")
                    ));
                }
            }
        }
        for fk in &table.foreign_keys {
            let Some(cols) = fk
                .columns
                .iter()
                .map(|c| column(shape, c))
                .collect::<Option<Vec<_>>>()
            else {
                return State::Undecided(format!(
                    "a foreign key column of {name} is not generated"
                ));
            };
            let parent = find(shapes, &fk.parent);
            for (r, row) in data.iter().enumerate() {
                if cols.iter().any(|&c| row[c].is_null()) {
                    continue;
                }
                let Some(p) = parent else {
                    return State::Violated(format!(
                        "{name} row {r} references the absent table {}",
                        fk.parent
                    ));
                };
                let pshape = &shapes[p];
                let Some(pcols) = fk
                    .parent_columns
                    .iter()
                    .map(|c| column(pshape, c))
                    .collect::<Option<Vec<_>>>()
                else {
                    return State::Undecided(format!(
                        "a parent column of {} is not generated",
                        fk.parent
                    ));
                };
                let want = key_of(row, &cols);
                if !rows.0[p].iter().any(|prow| key_of(prow, &pcols) == want) {
                    return State::Violated(format!(
                        "{name} row {r} has no parent in {}",
                        fk.parent
                    ));
                }
            }
        }
    }
    State::Holds
}

pub fn nan_state(shapes: &[Shape], rows: &Rows) -> State {
    for (shape, data) in shapes.iter().zip(&rows.0) {
        for (i, (c, ty)) in shape.columns.iter().enumerate() {
            if *ty != EvalType::Float64 {
                continue;
            }
            if let Some(r) = data
                .iter()
                .position(|row| matches!(row[i], Value::Float64(f) if f.is_nan()))
            {
                return State::Violated(format!("{}.{c} is NaN in row {r}", shape.name));
            }
        }
    }
    State::Holds
}

pub fn state(
    premise: &Premise,
    schema: Option<&ProverSchema>,
    shapes: &[Shape],
    rows: &Rows,
) -> State {
    match premise.check {
        Check::Scope | Check::Schema => State::Holds,
        Check::NoNan => nan_state(shapes, rows),
        Check::Declared => declared_state(schema, shapes, rows),
        Check::Undecidable => State::Undecided(format!("{} premise", premise.source)),
    }
}

/// The closest database the checkable premises allow, or `None` when `rows` already conform
/// (or nothing checkable is listed). Rows are only dropped, never invented: NaN rows, NULLs in
/// NOT NULL columns, later rows repeating a key, and orphaned children (to a fixpoint).
pub fn repair(
    premises: &[Premise],
    schema: Option<&ProverSchema>,
    shapes: &[Shape],
    rows: &Rows,
) -> Option<Rows> {
    let nan = premises.iter().any(|p| p.check == Check::NoNan);
    let declared = premises.iter().any(|p| p.check == Check::Declared);
    if !nan && !declared {
        return None;
    }
    let mut out = rows.clone();
    if nan {
        for (shape, data) in shapes.iter().zip(out.0.iter_mut()) {
            let floats: Vec<usize> = shape
                .columns
                .iter()
                .enumerate()
                .filter(|(_, (_, t))| *t == EvalType::Float64)
                .map(|(i, _)| i)
                .collect();
            data.retain(|row| {
                !floats
                    .iter()
                    .any(|&i| matches!(row[i], Value::Float64(f) if f.is_nan()))
            });
        }
    }
    if declared {
        if let Some(schema) = schema {
            loop {
                let before = out.row_count();
                for (name, table) in &schema.tables {
                    let Some(t) = find(shapes, name) else {
                        continue;
                    };
                    let shape = &shapes[t];
                    let nn: Vec<usize> = table
                        .not_null
                        .iter()
                        .filter_map(|c| column(shape, c))
                        .collect();
                    out.0[t].retain(|row| !nn.iter().any(|&i| row[i].is_null()));
                    for key in &table.unique_keys {
                        let Some(cols) = key
                            .iter()
                            .map(|c| column(shape, c))
                            .collect::<Option<Vec<_>>>()
                        else {
                            continue;
                        };
                        let mut seen = std::collections::BTreeSet::new();
                        out.0[t].retain(|row| seen.insert(key_of(row, &cols)));
                    }
                    for fk in &table.foreign_keys {
                        let Some(cols) = fk
                            .columns
                            .iter()
                            .map(|c| column(shape, c))
                            .collect::<Option<Vec<_>>>()
                        else {
                            continue;
                        };
                        let parents: Vec<Vec<Key>> = match find(shapes, &fk.parent) {
                            Some(p) => {
                                let pshape = &shapes[p];
                                let Some(pcols) = fk
                                    .parent_columns
                                    .iter()
                                    .map(|c| column(pshape, c))
                                    .collect::<Option<Vec<_>>>()
                                else {
                                    continue;
                                };
                                out.0[p].iter().map(|r| key_of(r, &pcols)).collect()
                            }
                            None => Vec::new(),
                        };
                        out.0[t].retain(|row| {
                            cols.iter().any(|&c| row[c].is_null())
                                || parents.contains(&key_of(row, &cols))
                        });
                    }
                }
                if out.row_count() == before {
                    break;
                }
            }
        }
    }
    (out != *rows).then_some(out)
}
