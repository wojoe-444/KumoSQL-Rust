//! Relational checks between two relations: how many rows a join matches, and whether two
//! relations share a key.
//!
//! | Check | Holds when | Each returned row |
//! | --- | --- | --- |
//! | [`JoinMatchCheck`] | every in-scope child row matches between `min` and `max` in-scope parent rows | a child key (or child row, with identity columns) whose match count is out of bounds, with the count and why |
//! | [`DisjointKeysCheck`] | no key tuple occurs in scope on both sides | a key present on both sides, with the number of rows on each side |
//!
//! Like the fact checks, each query returns **zero rows exactly when the check holds**, and the
//! crate only renders text: nothing here runs a query, opens a connection or reads a file. Every
//! input type deserializes strictly (`deny_unknown_fields`, `matching` required), so callers can
//! store checks as JSON without silently dropping a misspelled option.
//!
//! [`JoinMatchCheck::evaluate`] and [`DisjointKeysCheck::evaluate`] are the reference semantics
//! on a small in-memory [`Instance`]; the tests replay the generated SQL against them on every
//! small instance.
//!
//! ```
//! use kumosql_checks::relational::{JoinMatchCheck, KeySide, MatchBounds};
//! use kumosql_checks::CheckOptions;
//!
//! // Each order must belong to exactly one customer.
//! let check = JoinMatchCheck::new(
//!     KeySide::new("shop.sales.orders", ["customer_id"]),
//!     KeySide::new("shop.sales.customers", ["customer_id"]),
//! )
//! .bounds(MatchBounds::exactly_one());
//! let sql = check.violation_sql(&CheckOptions::new()).unwrap();
//! assert_eq!(sql.columns, ["customer_id", "violating_rows", "matches", "violation"]);
//! ```
//!
//! See `docs/relational-checks.md` for SQL `NULL` behavior, duplicate rows and limits.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use kumosql_facts::{
    Column, DisjointKeysFact, EvalError, Fact, FactError, InclusionFact, InclusionMultiplicity,
    Instance, Matching, Predicate, Relation, Row, Scope, Truth, Value,
};
use serde::{Deserialize, Serialize};

use crate::comment_text;
use crate::error::{CheckError, Unsupported};
use crate::generate::{distinct_columns, indent, Gen, Mode, INDENT};
use crate::options::CheckOptions;
use crate::typed::fresh;

// -------------------------------------------------------------------------------------------
// inputs
// -------------------------------------------------------------------------------------------

/// One side of a relational check: the in-scope rows of a relation and the key columns that
/// are compared with the other side, positionally.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeySide {
    /// The relation (table path, unless bound in [`CheckOptions`]).
    pub relation: Relation,
    /// A row is in scope when this is `TRUE`; `FALSE` and `UNKNOWN` rows are ignored. Defaults
    /// to `TRUE` (all rows).
    #[serde(
        default = "Predicate::always",
        skip_serializing_if = "Predicate::is_always"
    )]
    pub filter: Predicate,
    /// The key columns, matched by position with the other side's columns. A column may repeat.
    pub columns: Vec<Column>,
}

impl KeySide {
    /// All rows of `relation`, keyed by `columns`.
    pub fn new<C: Into<Column>>(
        relation: impl Into<Relation>,
        columns: impl IntoIterator<Item = C>,
    ) -> Self {
        Self {
            relation: relation.into(),
            filter: Predicate::True,
            columns: columns.into_iter().map(Into::into).collect(),
        }
    }

    /// Restricts the side to rows for which `filter` is `TRUE`.
    #[must_use]
    pub fn filter(mut self, filter: Predicate) -> Self {
        self.filter = filter;
        self
    }

    fn scope(&self) -> Scope {
        Scope::filtered(self.relation.clone(), self.filter.normalized())
    }

    fn describe(&self) -> String {
        let cols: Vec<&str> = self.columns.iter().map(Column::as_str).collect();
        let filtered = if self.filter.is_always() {
            ""
        } else {
            ", filtered"
        };
        format!("`{}` ({}{filtered})", self.relation, cols.join(", "))
    }
}

/// How many parent rows each child row must match. `max: None` means no upper bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatchBounds {
    /// The fewest matches allowed.
    pub min: u32,
    /// The most matches allowed; absent or `null` for no limit.
    #[serde(default)]
    pub max: Option<u32>,
}

impl Default for MatchBounds {
    fn default() -> Self {
        Self::exactly_one()
    }
}

impl MatchBounds {
    /// Exactly one match: a lookup that neither drops nor duplicates the child row.
    pub fn exactly_one() -> Self {
        Self::between(1, 1)
    }

    /// At most one match: a `LEFT JOIN` that never fans out.
    pub fn at_most_one() -> Self {
        Self::between(0, 1)
    }

    /// At least one match: an `INNER JOIN` that drops no child row.
    pub fn at_least_one() -> Self {
        Self::at_least(1)
    }

    /// No match at all: an anti-join that keeps every child row.
    pub fn none() -> Self {
        Self::between(0, 0)
    }

    /// At least `min` matches, with no upper bound.
    pub fn at_least(min: u32) -> Self {
        Self { min, max: None }
    }

    /// Between `min` and `max` matches, inclusive.
    pub fn between(min: u32, max: u32) -> Self {
        Self {
            min,
            max: Some(max),
        }
    }

    fn validate(self) -> Result<(), RelationalError> {
        match self.max {
            Some(max) if max < self.min => Err(RelationalError::EmptyBounds { min: self.min, max }),
            None if self.min == 0 => Err(RelationalError::VacuousBounds),
            _ => Ok(()),
        }
    }

    fn allows(self, matches: u64) -> bool {
        matches >= u64::from(self.min) && self.max.is_none_or(|m| matches <= u64::from(m))
    }
}

impl fmt::Display for MatchBounds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.min, self.max) {
            (min, Some(max)) if min == max => write!(f, "exactly {min}"),
            (0, Some(max)) => write!(f, "at most {max}"),
            (min, Some(max)) => write!(f, "between {min} and {max}"),
            (min, None) => write!(f, "at least {min}"),
        }
    }
}

/// Every in-scope child row matches between `bounds.min` and `bounds.max` in-scope parent rows.
///
/// A child row's match count is the number of in-scope parent rows whose key tuple agrees with
/// its key tuple under `matching`, which is the number of rows a `JOIN` on those columns would
/// produce for it. Counts are per child row: duplicate child rows are each checked and each
/// counted, never merged, and they never inflate each other's count.
///
/// Under [`Matching::Sql`] a child key with a `NULL` component matches nothing (as `=` does in a
/// join), so it violates any `min` of 1 or more and is reported as [`MatchViolation::NullKey`].
/// To exempt such rows, filter the child side on `key IS NOT NULL`. Under
/// [`Matching::NullSafe`] `NULL` agrees with `NULL`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JoinMatchCheck {
    /// The rows whose matches are counted (orders).
    pub child: KeySide,
    /// The rows that are matched (customers). A filter here limits what counts as a match.
    pub parent: KeySide,
    /// How key tuples with `NULL` compare. Required in JSON.
    pub matching: Matching,
    /// The allowed number of matches. Defaults to exactly one.
    #[serde(default)]
    pub bounds: MatchBounds,
}

/// No key tuple occurs in scope on both sides.
///
/// A set property: it says nothing about duplicates within one side (that is a uniqueness
/// check) and is the same whether a shared key occurs once or many times. The query reports
/// each shared key once, with how many rows carry it on each side.
///
/// Under [`Matching::Sql`] a key with a `NULL` component is never shared. Under
/// [`Matching::NullSafe`] `NULL` agrees with `NULL`, so a `NULL` key on both sides overlaps.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisjointKeysCheck {
    /// One side (the active table).
    pub left: KeySide,
    /// The other side (the archive table), with key columns matched by position.
    pub right: KeySide,
    /// How key tuples with `NULL` compare. Required in JSON.
    pub matching: Matching,
}

/// Any relational check, tagged by `check` in JSON (`join_match` or `disjoint_keys`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "check", rename_all = "snake_case")]
#[non_exhaustive]
pub enum RelationalCheck {
    /// See [`JoinMatchCheck`].
    JoinMatch(JoinMatchCheck),
    /// See [`DisjointKeysCheck`].
    DisjointKeys(DisjointKeysCheck),
}

impl RelationalCheck {
    /// Checks that the input is well-formed.
    ///
    /// # Errors
    /// See [`RelationalError`].
    pub fn validate(&self) -> Result<(), RelationalError> {
        match self {
            RelationalCheck::JoinMatch(c) => c.validate(),
            RelationalCheck::DisjointKeys(c) => c.validate(),
        }
    }

    /// The zero-row violation query.
    ///
    /// # Errors
    /// See [`RelationalError`].
    pub fn violation_sql(&self, options: &CheckOptions) -> Result<RelationalSql, RelationalError> {
        match self {
            RelationalCheck::JoinMatch(c) => c.violation_sql(options),
            RelationalCheck::DisjointKeys(c) => c.violation_sql(options),
        }
    }
}

impl From<JoinMatchCheck> for RelationalCheck {
    fn from(value: JoinMatchCheck) -> Self {
        RelationalCheck::JoinMatch(value)
    }
}

impl From<DisjointKeysCheck> for RelationalCheck {
    fn from(value: DisjointKeysCheck) -> Self {
        RelationalCheck::DisjointKeys(value)
    }
}

// -------------------------------------------------------------------------------------------
// outputs and errors
// -------------------------------------------------------------------------------------------

/// A generated zero-row relational check in plain BigQuery SQL.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationalSql {
    /// `join_match` or `disjoint_keys`.
    pub kind: String,
    /// The check in words (diagnostic text: names relations and columns, never filter values).
    pub description: String,
    /// The query. Zero rows means the check holds; there is no trailing semicolon.
    pub sql: String,
    /// The output columns, in order. Count and reason columns get a trailing `_` when a key or
    /// identity column already has the name.
    pub columns: Vec<String>,
}

impl RelationalSql {
    /// A self-describing script: a comment header, then the query and a semicolon.
    pub fn standalone(&self) -> String {
        format!(
            "-- KumoSQL relational check: {}\n\
             -- meaning: {}\n\
             -- Zero rows: the check holds on this data. Each row is one violating key.\n\
             -- Generated text only. KumoSQL does not run it.\n\
             {};\n",
            self.kind,
            comment_text(&self.description),
            self.sql
        )
    }
}

/// Why a child row of a [`JoinMatchCheck`] is out of bounds. In SQL output this is the
/// `violation` column, in `snake_case`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchViolation {
    /// [`Matching::Sql`] only: a key component is `NULL`, so the row matches nothing, and at
    /// least one match is required.
    NullKey,
    /// No parent row matches and at least one is required.
    NoMatch,
    /// Some parent rows match, but fewer than `min`.
    TooFewMatches,
    /// More parent rows match than `max` allows: the join fans out (with `max` 0, any match).
    Fanout,
}

impl MatchViolation {
    /// The `snake_case` name used in SQL output.
    pub fn as_str(self) -> &'static str {
        match self {
            MatchViolation::NullKey => "null_key",
            MatchViolation::NoMatch => "no_match",
            MatchViolation::TooFewMatches => "too_few_matches",
            MatchViolation::Fanout => "fanout",
        }
    }
}

/// A child row out of bounds, by index into the instance's child rows. Carries no values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct JoinMatchRow {
    /// Index of the child row.
    pub row: usize,
    /// How many in-scope parent rows it matches.
    pub matches: u64,
    /// Why that count violates the bounds.
    pub reason: MatchViolation,
}

/// One key present on both sides of a [`DisjointKeysCheck`], as row indexes. Carries no values.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct KeyOverlap {
    /// Indexes of the left rows carrying the key, ascending.
    pub left_rows: Vec<usize>,
    /// Indexes of the right rows carrying the key, ascending.
    pub right_rows: Vec<usize>,
}

/// A relational check that is ill-formed, cannot be rendered, or cannot be evaluated. Messages
/// name structure (sides, relations, counts), never filter literals or row values.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RelationalError {
    /// A side names no key columns.
    #[error("the {side} side must name at least one key column")]
    EmptyKey {
        /// `child`, `parent`, `left` or `right`.
        side: &'static str,
    },
    /// The two sides have key lists of different lengths.
    #[error("the {first} side has {first_len} key columns but the {second} side has {second_len}")]
    KeyArity {
        /// The first side's name.
        first: &'static str,
        /// Its key length.
        first_len: usize,
        /// The second side's name.
        second: &'static str,
        /// Its key length.
        second_len: usize,
    },
    /// `max` is below `min`: no count satisfies the bounds.
    #[error("match bounds are empty: min {min} exceeds max {max}")]
    EmptyBounds {
        /// The minimum.
        min: u32,
        /// The maximum.
        max: u32,
    },
    /// `min` 0 with no `max` accepts every count, so the check could never fail.
    #[error("match bounds with min 0 and no max accept every row; set a min or a max")]
    VacuousBounds,
    /// A name or filter is ill-formed (empty or control-character names, an empty `IN` list).
    #[error("check is ill-formed: {0}")]
    Invalid(#[from] FactError),
    /// The check is well-formed but cannot be written as plain SQL with these options.
    #[error("unsupported: {0}")]
    Unsupported(#[from] Unsupported),
    /// The reference semantics could not evaluate the instance.
    #[error("evaluation failed: {0}")]
    Eval(#[from] EvalError),
}

impl From<CheckError> for RelationalError {
    fn from(value: CheckError) -> Self {
        match value {
            CheckError::InvalidFact(e) => RelationalError::Invalid(e),
            CheckError::Unsupported(u) => RelationalError::Unsupported(u),
        }
    }
}

/// Shared structural validation: non-empty keys of equal length, then the facts crate's name
/// and predicate rules (via the equivalent inclusion fact).
fn validate_sides(
    (first, a): (&'static str, &KeySide),
    (second, b): (&'static str, &KeySide),
    matching: Matching,
) -> Result<(), RelationalError> {
    for (side, s) in [(first, a), (second, b)] {
        if s.columns.is_empty() {
            return Err(RelationalError::EmptyKey { side });
        }
    }
    if a.columns.len() != b.columns.len() {
        return Err(RelationalError::KeyArity {
            first,
            first_len: a.columns.len(),
            second,
            second_len: b.columns.len(),
        });
    }
    Fact::Inclusion(InclusionFact {
        child: a.scope(),
        child_columns: a.columns.clone(),
        parent: b.scope(),
        parent_columns: b.columns.clone(),
        matching,
        multiplicity: InclusionMultiplicity::Set,
    })
    .validate()?;
    Ok(())
}

/// Every column name a check mentions, so generated aliases never collide with one.
fn mentioned(sides: &[&KeySide], extra: &[Column]) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = extra.iter().map(|c| c.as_str().to_owned()).collect();
    for s in sides {
        out.extend(s.columns.iter().map(|c| c.as_str().to_owned()));
        out.extend(s.filter.columns().iter().map(|c| c.as_str().to_owned()));
    }
    out
}

/// The disjoint-keys violation query, shared by [`DisjointKeysCheck`] and a
/// [`Fact::DisjointKeys`] passed to [`crate::violation_sql`]: each returned row is one shared
/// key, as the distinct left key columns, then `left_rows` and `right_rows`.
pub(crate) fn disjoint_query(
    g: &Gen,
    (left, left_columns): (&Scope, &[Column]),
    (right, right_columns): (&Scope, &[Column]),
    matching: Matching,
    taken: &BTreeSet<String>,
) -> Result<(String, Vec<String>), CheckError> {
    let l = fresh("_l", taken);
    let r = fresh("_r", taken);
    let left_counts = g.tuple_counts(left, left_columns, matching, taken)?;
    let right_counts = g.tuple_counts(right, right_columns, matching, taken)?;

    let mut seen = BTreeSet::new();
    let mut select = Vec::new();
    let mut columns = Vec::new();
    for (i, col) in left_columns.iter().enumerate() {
        if seen.insert(col) {
            select.push(format!("{l}._k{i} AS {}", g.ident(col.as_str())));
            columns.push(col.as_str().to_owned());
        }
    }
    let left_rows = output_name("left_rows", &mut columns);
    select.push(format!("{l}._n AS {}", g.ident(&left_rows)));
    let right_rows = output_name("right_rows", &mut columns);
    select.push(format!("{r}._n AS {}", g.ident(&right_rows)));

    let on: Vec<String> = (0..left_columns.len())
        .map(|i| g.match_condition(matching, &format!("{l}._k{i}"), &format!("{r}._k{i}")))
        .collect();
    let sql = format!(
        "SELECT\n{}\nFROM (\n{}\n) AS {l}\nJOIN (\n{}\n) AS {r}\n{INDENT}ON {}",
        indent(&select.join(",\n"), 1),
        indent(&left_counts, 1),
        indent(&right_counts, 1),
        on.join(&format!("\n{INDENT}{INDENT}AND ")),
    );
    Ok((sql, columns))
}

fn names(columns: &[&Column]) -> Vec<String> {
    columns.iter().map(|c| c.as_str().to_owned()).collect()
}

/// A fresh output name, and the name recorded as used.
fn output_name(base: &str, used: &mut Vec<String>) -> String {
    let set: BTreeSet<String> = used.iter().cloned().collect();
    let name = fresh(base, &set);
    used.push(name.clone());
    name
}

// -------------------------------------------------------------------------------------------
// join match
// -------------------------------------------------------------------------------------------

impl JoinMatchCheck {
    /// Exactly one match per child row, under [`Matching::Sql`].
    pub fn new(child: KeySide, parent: KeySide) -> Self {
        Self {
            child,
            parent,
            matching: Matching::Sql,
            bounds: MatchBounds::exactly_one(),
        }
    }

    /// Sets the matching mode.
    #[must_use]
    pub fn matching(mut self, matching: Matching) -> Self {
        self.matching = matching;
        self
    }

    /// Sets the allowed number of matches.
    #[must_use]
    pub fn bounds(mut self, bounds: MatchBounds) -> Self {
        self.bounds = bounds;
        self
    }

    /// Checks that the input is well-formed.
    ///
    /// # Errors
    /// [`RelationalError::EmptyKey`], [`RelationalError::KeyArity`],
    /// [`RelationalError::EmptyBounds`], [`RelationalError::VacuousBounds`] or
    /// [`RelationalError::Invalid`].
    pub fn validate(&self) -> Result<(), RelationalError> {
        validate_sides(
            ("child", &self.child),
            ("parent", &self.parent),
            self.matching,
        )?;
        self.bounds.validate()
    }

    fn description(&self) -> String {
        format!(
            "each in-scope row of {} matches {} in-scope row(s) of {} under {} matching",
            self.child.describe(),
            self.bounds,
            self.parent.describe(),
            matching_name(self.matching),
        )
    }

    /// The zero-row violation query.
    ///
    /// Without identity columns, each returned row is one child key with a violating match
    /// count: the distinct child key columns, `violating_rows` (in-scope child rows with that
    /// key, duplicates included), `matches` and `violation` ([`MatchViolation`] as text). With
    /// [`CheckOptions::identity`] set for the child relation, each returned row is one violating
    /// child row: its identity columns, the remaining key columns, `matches` and `violation`.
    ///
    /// # Errors
    /// Any [`JoinMatchCheck::validate`] error, or [`RelationalError::Unsupported`] when a
    /// relation is bound to a Dataform reference (plain SQL needs a table path).
    pub fn violation_sql(&self, options: &CheckOptions) -> Result<RelationalSql, RelationalError> {
        self.validate()?;
        let g = Gen::new(options, Mode::Sql);
        let identity: Option<Vec<&Column>> = options
            .identity
            .get(&self.child.relation)
            .map(|cols| distinct_columns(cols));
        let taken = mentioned(
            &[&self.child, &self.parent],
            &identity
                .iter()
                .flatten()
                .map(|c| (*c).clone())
                .collect::<Vec<_>>(),
        );
        let c = fresh("_c", &taken);
        let p = fresh("_p", &taken);
        let v = fresh("_v", &taken);

        // Parent match counts per key tuple. Grouping first means a child row joins at most one
        // group, so neither duplicate parents nor duplicate children multiply rows.
        let parent_counts = g.tuple_counts(
            &self.parent.scope(),
            &self.parent.columns,
            self.matching,
            &taken,
        )?;
        let on: Vec<String> = self
            .child
            .columns
            .iter()
            .enumerate()
            .map(|(i, col)| {
                g.match_condition(self.matching, &format!("{p}._k{i}"), &g.column(&c, col))
            })
            .collect();

        // The reported columns: identity columns then the remaining key columns, or the
        // distinct key columns.
        let keys = distinct_columns(&self.child.columns);
        let reported: Vec<&Column> = match &identity {
            Some(ident) => {
                let mut out = ident.clone();
                out.extend(keys.iter().copied().filter(|k| !ident.contains(k)));
                out
            }
            None => keys.clone(),
        };

        let mut arms = Vec::new();
        if self.bounds.min >= 1 {
            if self.matching == Matching::Sql {
                let nulls: Vec<String> = keys
                    .iter()
                    .map(|k| format!("{} IS NULL", g.column(&c, k)))
                    .collect();
                arms.push(format!("WHEN {} THEN 'null_key'", nulls.join(" OR ")));
            }
            arms.push(format!("WHEN {p}._n IS NULL THEN 'no_match'"));
        }
        if self.bounds.min >= 2 {
            arms.push(format!(
                "WHEN {p}._n < {} THEN 'too_few_matches'",
                self.bounds.min
            ));
        }
        if let Some(max) = self.bounds.max {
            arms.push(format!("WHEN {p}._n > {max} THEN 'fanout'"));
        }
        let case = format!(
            "CASE\n{}\n{INDENT}ELSE NULL\nEND",
            indent(&arms.join("\n"), 1)
        );

        let mut inner_select: Vec<String> = reported
            .iter()
            .enumerate()
            .map(|(i, col)| format!("{} AS _o{i}", g.column(&c, col)))
            .collect();
        inner_select.push(format!("COALESCE({p}._n, 0) AS _m"));
        inner_select.push(format!("{case} AS _r"));
        let mut inner = format!(
            "SELECT\n{}\nFROM {} AS {c}\nLEFT JOIN (\n{}\n) AS {p}\n{INDENT}ON {}",
            indent(&inner_select.join(",\n"), 1),
            g.table(&self.child.relation)?,
            indent(&parent_counts, 1),
            on.join(&format!("\n{INDENT}{INDENT}AND ")),
        );
        let child_scope = self.child.scope();
        let conds = g.scope_conditions(&child_scope, &c);
        if let Some((first, rest)) = conds.split_first() {
            inner.push_str(&format!("\nWHERE {first}"));
            for cond in rest {
                inner.push_str(&format!("\n{INDENT}AND {cond}"));
            }
        }

        let mut columns = names(&reported);
        let mut select: Vec<String> = reported
            .iter()
            .enumerate()
            .map(|(i, col)| format!("{v}._o{i} AS {}", g.ident(col.as_str())))
            .collect();
        let grouped = identity.is_none();
        if grouped {
            let count = output_name("violating_rows", &mut columns);
            select.push(format!("COUNT(*) AS {}", g.ident(&count)));
        }
        let matches = output_name("matches", &mut columns);
        select.push(format!("{v}._m AS {}", g.ident(&matches)));
        let reason = output_name("violation", &mut columns);
        select.push(format!("{v}._r AS {}", g.ident(&reason)));

        let mut sql = format!(
            "SELECT\n{}\nFROM (\n{}\n) AS {v}\nWHERE {v}._r IS NOT NULL",
            indent(&select.join(",\n"), 1),
            indent(&inner, 1),
        );
        if grouped {
            let mut group: Vec<String> =
                (0..reported.len()).map(|i| format!("{v}._o{i}")).collect();
            group.push(format!("{v}._m"));
            group.push(format!("{v}._r"));
            sql.push_str(&format!("\nGROUP BY {}", group.join(", ")));
        }
        Ok(RelationalSql {
            kind: "join_match".to_owned(),
            description: self.description(),
            sql,
            columns,
        })
    }

    /// The reference semantics: every in-scope child row whose match count is out of bounds,
    /// in row order. Empty exactly when the check holds.
    ///
    /// Keys compare structurally, so values of different types never match (BigQuery would
    /// reject such a comparison instead).
    ///
    /// # Errors
    /// Any [`JoinMatchCheck::validate`] error, or [`RelationalError::Eval`] for a missing
    /// relation or column or an ill-typed filter.
    pub fn evaluate(&self, instance: &Instance) -> Result<Vec<JoinMatchRow>, RelationalError> {
        self.validate()?;
        let mut parent: BTreeMap<Vec<Value>, u64> = BTreeMap::new();
        for (_, row) in in_scope(instance, &self.parent)? {
            let key = project(row, &self.parent.columns)?;
            if participates(&key, self.matching) {
                *parent.entry(key).or_default() += 1;
            }
        }
        let mut out = Vec::new();
        for (i, row) in in_scope(instance, &self.child)? {
            let key = project(row, &self.child.columns)?;
            let null_key = !participates(&key, self.matching);
            let matches = if null_key {
                0
            } else {
                parent.get(&key).copied().unwrap_or(0)
            };
            if self.bounds.allows(matches) {
                continue;
            }
            let reason = if matches < u64::from(self.bounds.min) {
                if null_key {
                    MatchViolation::NullKey
                } else if matches == 0 {
                    MatchViolation::NoMatch
                } else {
                    MatchViolation::TooFewMatches
                }
            } else {
                MatchViolation::Fanout
            };
            out.push(JoinMatchRow {
                row: i,
                matches,
                reason,
            });
        }
        Ok(out)
    }
}

// -------------------------------------------------------------------------------------------
// disjoint keys
// -------------------------------------------------------------------------------------------

impl DisjointKeysCheck {
    /// No key shared between `left` and `right`, under [`Matching::Sql`].
    pub fn new(left: KeySide, right: KeySide) -> Self {
        Self {
            left,
            right,
            matching: Matching::Sql,
        }
    }

    /// Sets the matching mode.
    #[must_use]
    pub fn matching(mut self, matching: Matching) -> Self {
        self.matching = matching;
        self
    }

    /// Checks that the input is well-formed.
    ///
    /// # Errors
    /// [`RelationalError::EmptyKey`], [`RelationalError::KeyArity`] or
    /// [`RelationalError::Invalid`].
    pub fn validate(&self) -> Result<(), RelationalError> {
        validate_sides(("left", &self.left), ("right", &self.right), self.matching)
    }

    fn description(&self) -> String {
        format!(
            "no key of {} occurs in {} under {} matching",
            self.left.describe(),
            self.right.describe(),
            matching_name(self.matching),
        )
    }

    /// The zero-row violation query. Each returned row is one shared key: the distinct left key
    /// columns, then `left_rows` and `right_rows`, the number of in-scope rows carrying the key
    /// on each side. Only key values are returned, never other columns of the records.
    ///
    /// # Errors
    /// Any [`DisjointKeysCheck::validate`] error, or [`RelationalError::Unsupported`] when a
    /// relation is bound to a Dataform reference.
    pub fn violation_sql(&self, options: &CheckOptions) -> Result<RelationalSql, RelationalError> {
        self.validate()?;
        let g = Gen::new(options, Mode::Sql);
        let taken = mentioned(&[&self.left, &self.right], &[]);
        let (sql, columns) = disjoint_query(
            &g,
            (&self.left.scope(), &self.left.columns),
            (&self.right.scope(), &self.right.columns),
            self.matching,
            &taken,
        )?;
        Ok(RelationalSql {
            kind: "disjoint_keys".to_owned(),
            description: self.description(),
            sql,
            columns,
        })
    }

    /// The fact this check establishes: when its query returns zero rows on a snapshot, the
    /// [`DisjointKeysFact`] holds there. Evidence from running the check belongs to this fact's
    /// id, which `kumosql_facts` propagation can then use to separate `UNION` branches.
    ///
    /// # Errors
    /// Any [`DisjointKeysCheck::validate`] error.
    pub fn fact(&self) -> Result<Fact, RelationalError> {
        self.validate()?;
        Ok(Fact::DisjointKeys(DisjointKeysFact {
            left: self.left.scope(),
            left_columns: self.left.columns.clone(),
            right: self.right.scope(),
            right_columns: self.right.columns.clone(),
            matching: self.matching,
        })
        .normalized())
    }

    /// The check of a [`DisjointKeysFact`], side for side.
    pub fn from_fact(fact: &DisjointKeysFact) -> Self {
        Self {
            left: KeySide {
                relation: fact.left.relation.clone(),
                filter: fact.left.filter.clone(),
                columns: fact.left_columns.clone(),
            },
            right: KeySide {
                relation: fact.right.relation.clone(),
                filter: fact.right.filter.clone(),
                columns: fact.right_columns.clone(),
            },
            matching: fact.matching,
        }
    }

    /// The reference semantics: every key present in scope on both sides, ordered by the first
    /// left row carrying it. Empty exactly when the check holds.
    ///
    /// # Errors
    /// Any [`DisjointKeysCheck::validate`] error, or [`RelationalError::Eval`].
    pub fn evaluate(&self, instance: &Instance) -> Result<Vec<KeyOverlap>, RelationalError> {
        self.validate()?;
        let left = groups(instance, &self.left, self.matching)?;
        let right = groups(instance, &self.right, self.matching)?;
        let mut out: Vec<KeyOverlap> = left
            .into_iter()
            .filter_map(|(key, left_rows)| {
                right.get(&key).map(|right_rows| KeyOverlap {
                    left_rows,
                    right_rows: right_rows.clone(),
                })
            })
            .collect();
        out.sort();
        Ok(out)
    }
}

// -------------------------------------------------------------------------------------------
// reference semantics helpers
// -------------------------------------------------------------------------------------------

fn matching_name(matching: Matching) -> &'static str {
    match matching {
        Matching::NullSafe => "null-safe",
        _ => "SQL",
    }
}

fn in_scope<'a>(
    instance: &'a Instance,
    side: &KeySide,
) -> Result<Vec<(usize, &'a Row)>, EvalError> {
    let rows = instance
        .rows(&side.relation)
        .ok_or_else(|| EvalError::UnknownRelation(side.relation.clone()))?;
    let mut out = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        if side.filter.evaluate(row)? == Truth::True {
            out.push((i, row));
        }
    }
    Ok(out)
}

fn project(row: &Row, columns: &[Column]) -> Result<Vec<Value>, EvalError> {
    columns
        .iter()
        .map(|c| {
            row.get(c)
                .cloned()
                .ok_or_else(|| EvalError::MissingColumn(c.clone()))
        })
        .collect()
}

/// Whether a key tuple can agree with anything under `matching`.
fn participates(key: &[Value], matching: Matching) -> bool {
    matching == Matching::NullSafe || key.iter().all(|v| !v.is_null())
}

fn groups(
    instance: &Instance,
    side: &KeySide,
    matching: Matching,
) -> Result<BTreeMap<Vec<Value>, Vec<usize>>, EvalError> {
    let mut out: BTreeMap<Vec<Value>, Vec<usize>> = BTreeMap::new();
    for (i, row) in in_scope(instance, side)? {
        let key = project(row, &side.columns)?;
        if participates(&key, matching) {
            out.entry(key).or_default().push(i);
        }
    }
    Ok(out)
}
