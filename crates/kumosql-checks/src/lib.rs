//! Zero-row violation SQL, standalone check scripts and Dataform assertions for
//! [`kumosql_facts`] facts.
//!
//! Each supported fact becomes a BigQuery query that returns **no rows exactly when the fact
//! holds**, with the same NULL matching, scope filters and multiplicity rules as the reference
//! semantics in [`kumosql_facts::Fact::check`]:
//!
//! | Fact | Rows returned |
//! | --- | --- |
//! | unique | key groups with more than one in-scope row (`GROUP BY` for null-safe, non-NULL keys only for SQL matching) |
//! | not null | grouped counts, or the caller's identity columns per violating row |
//! | row predicate | likewise, for rows whose predicate is not `TRUE` (or is `FALSE`, when `UNKNOWN` is permitted) |
//! | inclusion | child key tuples without an in-scope parent tuple; bag containment also reports excess multiplicity |
//! | functional dependency | determinant groups whose dependents are not null-safe constant |
//! | column agreement | child key groups with a joined row (`LEFT JOIN`, or `INNER JOIN` for matched-only) whose payload `IS DISTINCT FROM` the parent's; the parent scope stays in `ON` |
//!
//! ```
//! use kumosql_checks::{violation_sql, CheckOptions};
//! use kumosql_facts::Fact;
//!
//! let fact = Fact::unique("orders").columns(["order_id"]).build().unwrap();
//! let check = violation_sql(&fact, &CheckOptions::new()).unwrap();
//! assert!(check.sql.contains("HAVING COUNT(*) > 1"));
//! ```
//!
//! # Text only
//!
//! This crate renders text. It never runs a query, opens a connection, reads a file or loads a
//! project, and it depends only on `kumosql-facts`. Running a check is the caller's decision, on
//! the caller's warehouse. Output is deterministic and derived from the *normalized* fact, so
//! facts with equal [`kumosql_facts::FactId`]s give identical SQL. A generated check is a
//! suggestion for a human or agent to review: nothing here adopts, registers or enforces it.
//!
//! Unsupported facts (custom kinds, SQLX-unsafe text) return an [`Unsupported`] reason instead of
//! an approximation. See `docs/violation-sql.md` for semantics, output columns and limits.
//!
//! # Relational checks
//!
//! [`relational`] checks two relations against each other: how many parent rows each child row
//! matches ([`relational::JoinMatchCheck`]) and whether two relations share a key
//! ([`relational::DisjointKeysCheck`]). They take strictly typed, serde-ready inputs and return
//! the same kind of zero-row SQL. See `docs/relational-checks.md`.
//!
//! # Typed business checks
//!
//! Rules that are not single facts have typed inputs and their own modules: [`periods`]
//! (effective periods per entity do not overlap) and [`reconciliation`] (invoice totals equal
//! their line items within a tolerance). They return a [`BusinessCheckSql`] with the same
//! zero-rows-means-holds contract. See `docs/business-checks.md`.
//!
//! [`asof`] uses a recorded passing run of the period check to bound an as-of join's matches per
//! probe row by one. It never concludes coverage (exactly one match).

pub mod asof;
mod dataform;
mod error;
mod generate;
mod options;
pub mod periods;
pub mod reconciliation;
pub mod relational;
mod typed;

pub use dataform::{dataform_assertion, DataformAssertion};
pub use error::{CheckError, Unsupported};
pub use options::{CheckOptions, TableRef};
pub use typed::{BusinessCheckSql, TypedCheckError};

use generate::{Gen, Mode};
use kumosql_facts::{Fact, FactId};
use serde::{Deserialize, Serialize};

/// A generated zero-row check in plain BigQuery SQL.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViolationSql {
    /// The identity of the fact the query checks.
    pub fact: FactId,
    /// The fact kind (`unique`, `inclusion`, ...).
    pub kind: String,
    /// The fact in words (diagnostic text, not an identity).
    pub description: String,
    /// The query. Zero rows means the fact holds; there is no trailing semicolon.
    pub sql: String,
    /// The output columns, in order: the violating key (or identity) columns, then
    /// `violating_rows` (and `violation` for bag inclusion). For disjoint keys: the shared key
    /// columns, then `left_rows` and `right_rows`. For a column agreement: the child key columns,
    /// then `violating_rows`, the number of disagreeing joined rows. Renamed with a trailing `_` when a key column
    /// already has the name.
    pub columns: Vec<String>,
}

/// Generates the zero-row violation query of `fact`.
///
/// # Errors
/// [`CheckError::InvalidFact`] for an ill-formed fact; [`CheckError::Unsupported`] with the
/// reason when the fact has no exact check (custom kinds, or a relation bound to a Dataform
/// reference).
pub fn violation_sql(fact: &Fact, options: &CheckOptions) -> Result<ViolationSql, CheckError> {
    let built = Gen::new(options, Mode::Sql).build(fact)?;
    Ok(ViolationSql {
        fact: fact.id(),
        kind: fact.kind_name().to_owned(),
        description: fact.to_string(),
        sql: built.sql,
        columns: built.columns,
    })
}

impl ViolationSql {
    /// A self-describing script: a comment header naming the fact and how to read the result,
    /// then the query and a semicolon. Suitable for a standalone contract file or a console.
    pub fn standalone(&self) -> String {
        format!(
            "-- KumoSQL violation check\n\
             -- fact: {}\n\
             -- meaning: {}\n\
             -- Zero rows: the fact holds on this data. Each row is one violating group or row.\n\
             -- Generated text only. KumoSQL does not run it.\n\
             {};\n",
            self.fact,
            comment_text(&self.description),
            self.sql
        )
    }
}

/// Text safe inside a `--` comment: no line breaks or control characters can end the comment.
pub(crate) fn comment_text(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() || c == '\u{2028}' || c == '\u{2029}' {
                ' '
            } else {
                c
            }
        })
        .collect()
}
