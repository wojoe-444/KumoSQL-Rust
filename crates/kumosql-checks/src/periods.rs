//! History check: effective periods of one entity must not overlap.
//!
//! A row of the checked table is one version of an entity (a price, a contract term, an
//! assignment) valid on the **half-open** period `[start, end)`. The rule holds when, for every
//! entity, no two rows' periods share a point. Adjacent periods (`a.end = b.start`) do not overlap.
//! Identical and nested periods do, and so do duplicate rows.
//!
//! The generated query returns **zero rows exactly when** every row is well-formed and no two
//! well-formed rows of one entity overlap. Entities are matched with `=`, so a `FLOAT64` entity
//! value that is `NaN` matches no row, itself included, and its overlaps are not reported. Each
//! returned row is one violation of one entity:
//!
//! | `violation` | Meaning | `violation_count` |
//! | --- | --- | --- |
//! | `null_entity` | some entity column is `NULL`; the row belongs to no entity and is not compared | rows |
//! | `null_start` | `start` is `NULL` and [`NullBound::Invalid`] was chosen for it | rows |
//! | `null_end` | `end` is `NULL` and [`NullBound::Invalid`] was chosen for it | rows |
//! | `invalid_bounds` | both bounds present but not `start < end` (empty, reversed or incomparable) | rows |
//! | `overlap` | well-formed rows of the entity overlap | unordered overlapping row pairs |
//!
//! A row reported as malformed is **not** compared with the others: the check withholds an
//! overlap verdict for it rather than guessing what its period was meant to be. Fix or exclude it
//! and run the check again.
//!
//! ```
//! use kumosql_checks::periods::{NullBound, PeriodOverlap};
//!
//! let check = PeriodOverlap::new(
//!     "my-project.pricing.product_prices",
//!     ["product_id", "region"],
//!     "valid_from",
//!     "valid_to",
//! )
//! .null_end(NullBound::Unbounded) // NULL `valid_to` means "still current"
//! .violation_sql()
//! .unwrap();
//! assert_eq!(check.columns, ["product_id", "region", "violation", "violation_count"]);
//! ```
//!
//! Text only: nothing is executed. The overlap search is a self-join within each entity, so its
//! cost grows with the square of the number of versions per entity. This check is not admitted
//! as a proof premise; a run that returns zero rows is evidence about the data it read, nothing
//! more.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::typed::{
    each, fresh, ident, invalid, key_aliases, require_column, require_columns, require_table,
};
pub use crate::typed::{BusinessCheckSql, TypedCheckError};

/// The check kind reported in [`BusinessCheckSql::kind`].
pub const KIND: &str = "period_overlap";

/// What a `NULL` bound means.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NullBound {
    /// A `NULL` bound is a data error: the row is reported (`null_start` / `null_end`) and not
    /// compared with other rows.
    Invalid,
    /// A `NULL` bound is open: a `NULL` start is before every value, a `NULL` end after every
    /// value. A row with both bounds `NULL` covers all time.
    Unbounded,
}

/// The rule "effective periods `[start, end)` of `table` do not overlap within one `entity`".
///
/// Serialized, every field is required and unknown fields are rejected, so a request cannot
/// silently fall back to a `NULL` convention it did not state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeriodOverlap {
    /// The BigQuery table path (`project.dataset.table`), written as one quoted path.
    pub table: String,
    /// The entity columns (a composite key), compared with `=`. Non-empty and distinct.
    pub entity: Vec<String>,
    /// The inclusive start column.
    pub start: String,
    /// The exclusive end column.
    pub end: String,
    /// What a `NULL` start means.
    pub null_start: NullBound,
    /// What a `NULL` end means.
    pub null_end: NullBound,
}

impl PeriodOverlap {
    /// The rule over `table`, with the common slowly-changing-dimension convention: a `NULL`
    /// start is invalid and a `NULL` end is unbounded (the current version). Change either with
    /// [`PeriodOverlap::null_start`] and [`PeriodOverlap::null_end`].
    pub fn new<C: Into<String>>(
        table: impl Into<String>,
        entity: impl IntoIterator<Item = C>,
        start: impl Into<String>,
        end: impl Into<String>,
    ) -> Self {
        Self {
            table: table.into(),
            entity: entity.into_iter().map(Into::into).collect(),
            start: start.into(),
            end: end.into(),
            null_start: NullBound::Invalid,
            null_end: NullBound::Unbounded,
        }
    }

    /// Sets what a `NULL` start means.
    #[must_use]
    pub fn null_start(mut self, meaning: NullBound) -> Self {
        self.null_start = meaning;
        self
    }

    /// Sets what a `NULL` end means.
    #[must_use]
    pub fn null_end(mut self, meaning: NullBound) -> Self {
        self.null_end = meaning;
        self
    }

    /// Checks the structure of the rule: a table path, a non-empty list of distinct entity
    /// columns, and two different bound columns that are not entity columns.
    pub fn validate(&self) -> Result<(), TypedCheckError> {
        require_table("table", &self.table)?;
        require_columns("entity", &self.entity)?;
        require_column("start", &self.start)?;
        require_column("end", &self.end)?;
        if self.start == self.end {
            return Err(invalid("end", "start and end must be different columns"));
        }
        if self.entity.contains(&self.start) {
            return Err(invalid(
                "start",
                "a bound column must not be an entity column",
            ));
        }
        if self.entity.contains(&self.end) {
            return Err(invalid(
                "end",
                "a bound column must not be an entity column",
            ));
        }
        Ok(())
    }

    /// The rule in words.
    pub fn description(&self) -> String {
        format!(
            "periods [{}, {}) of {} do not overlap per ({}); NULL start is {}, NULL end is {}",
            self.start,
            self.end,
            self.table,
            self.entity.join(", "),
            bound_word(self.null_start),
            bound_word(self.null_end),
        )
    }

    /// Generates the zero-row violation query.
    ///
    /// Output columns: the entity columns under their own names, then `violation` and
    /// `violation_count` (renamed with trailing `_` if an entity column already has the name).
    ///
    /// # Errors
    /// [`TypedCheckError::InvalidInput`] when [`PeriodOverlap::validate`] fails.
    pub fn violation_sql(&self) -> Result<BusinessCheckSql, TypedCheckError> {
        self.validate()?;
        let keys = key_aliases(self.entity.len());
        let taken: BTreeSet<String> = self.entity.iter().cloned().collect();
        let violation = fresh("violation", &taken);
        let count = fresh("violation_count", &taken);

        let projected = self
            .entity
            .iter()
            .zip(&keys)
            .map(|(c, k)| format!("t.{} AS {k}", ident(c)))
            .collect::<Vec<_>>()
            .join(", ");
        let key_list = keys.join(", ");

        let mut status = vec![format!(
            "WHEN {} THEN 'null_entity'",
            each(&keys, |k| format!("{k} IS NULL"), " OR ")
        )];
        if self.null_start == NullBound::Invalid {
            status.push("WHEN period_start IS NULL THEN 'null_start'".to_owned());
        }
        if self.null_end == NullBound::Invalid {
            status.push("WHEN period_end IS NULL THEN 'null_end'".to_owned());
        }
        status.push(
            "WHEN period_start IS NOT NULL AND period_end IS NOT NULL \
             AND NOT (period_start < period_end) THEN 'invalid_bounds'"
                .to_owned(),
        );

        let same_entity = each(&keys, |k| format!("a.{k} = b.{k}"), " AND ");
        let overlap = format!("{} AND {}", self.before("a", "b"), self.before("b", "a"));
        let renamed = |prefix: &str| {
            self.entity
                .iter()
                .zip(&keys)
                .map(|(c, k)| format!("{prefix}{k} AS {}", ident(c)))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let counts_match = each(&keys, |k| format!("p.{k} = c.{k}"), " AND ");

        let sql = format!(
            "WITH periods AS (\n\
             \x20 SELECT {projected}, t.{start} AS period_start, t.{end} AS period_end\n\
             \x20 FROM {table} AS t\n\
             ),\n\
             classified AS (\n\
             \x20 SELECT {key_list}, period_start, period_end,\n\
             \x20   CASE\n\
             \x20     {status}\n\
             \x20     ELSE 'valid'\n\
             \x20   END AS status\n\
             \x20 FROM periods\n\
             ),\n\
             valid AS (\n\
             \x20 SELECT {key_list}, period_start, period_end FROM classified WHERE status = 'valid'\n\
             ),\n\
             pairs AS (\n\
             \x20 SELECT {a_keys}, COUNT(*) AS n\n\
             \x20 FROM valid AS a JOIN valid AS b\n\
             \x20   ON {same_entity}\n\
             \x20   AND {overlap}\n\
             \x20 GROUP BY {a_keys}\n\
             ),\n\
             versions AS (\n\
             \x20 SELECT {key_list}, COUNT(*) AS n FROM valid GROUP BY {key_list}\n\
             )\n\
             SELECT {plain_renamed}, status AS {violation_q}, COUNT(*) AS {count_q}\n\
             FROM classified\n\
             WHERE status <> 'valid'\n\
             GROUP BY {ordinals}\n\
             UNION ALL\n\
             SELECT {p_renamed}, 'overlap' AS {violation_q}, DIV(p.n - c.n, 2) AS {count_q}\n\
             FROM pairs AS p JOIN versions AS c ON {counts_match}\n\
             WHERE p.n > c.n",
            start = ident(&self.start),
            end = ident(&self.end),
            table = ident(&self.table),
            status = status.join("\n      "),
            // ordinals: an entity column named `status` or `k0` cannot capture an output alias
            ordinals = (1..=keys.len() + 1).map(|i| i.to_string()).collect::<Vec<_>>().join(", "),
            a_keys = each(&keys, |k| format!("a.{k}"), ", "),
            plain_renamed = renamed(""),
            p_renamed = renamed("p."),
            violation_q = ident(&violation),
            count_q = ident(&count),
        );

        let mut columns = self.entity.clone();
        columns.push(violation);
        columns.push(count);
        Ok(BusinessCheckSql {
            kind: KIND.to_owned(),
            description: self.description(),
            sql,
            columns,
        })
    }

    /// `x` starts before `y` ends, with the chosen meaning of `NULL` bounds. Applied in both
    /// directions it is the half-open overlap test. Every well-formed row satisfies it against
    /// itself, which the query relies on to count self-pairs.
    fn before(&self, x: &str, y: &str) -> String {
        let mut terms = Vec::new();
        if self.null_start == NullBound::Unbounded {
            terms.push(format!("{x}.period_start IS NULL"));
        }
        if self.null_end == NullBound::Unbounded {
            terms.push(format!("{y}.period_end IS NULL"));
        }
        terms.push(format!("{x}.period_start < {y}.period_end"));
        format!("({})", terms.join(" OR "))
    }
}

fn bound_word(b: NullBound) -> &'static str {
    match b {
        NullBound::Invalid => "invalid",
        NullBound::Unbounded => "unbounded",
    }
}
