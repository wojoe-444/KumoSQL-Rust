//! Finance check: each invoice header total equals the sum of its line items, within an
//! absolute tolerance.
//!
//! The caller names two relations keyed by the same (possibly composite) invoice key: one
//! header row per invoice carrying the stated total, and any number of line rows carrying the
//! amounts that should add up to it. Each side is aggregated **separately** and then matched on
//! the key, so a header is never multiplied by its line count (join fanout).
//!
//! The generated query returns **zero rows exactly when** every invoice has exactly one header
//! and at least one line, no key or amount is `NULL`, and
//! `ABS(header_total - SUM(line amounts)) <= tolerance`. A difference equal to the tolerance
//! passes. Each returned row is one violation of one invoice key:
//!
//! | `violation` | Meaning |
//! | --- | --- |
//! | `null_header_key` / `null_line_key` | a key column is `NULL`; those rows match nothing and are reported only here |
//! | `missing_lines` | a header has no line rows (an empty invoice is reported, not read as a zero total) |
//! | `missing_header` | line rows have no header |
//! | `duplicate_header` | more than one header row for the key |
//! | `null_header_amount` | a header amount is `NULL` |
//! | `null_line_amount` | at least one line amount is `NULL` |
//! | `total_mismatch` | one header, no `NULL` amounts, and the totals differ by more than the tolerance |
//!
//! Every row carries `header_rows`, `line_rows`, `header_total`, `line_total` and `difference`
//! (`header_total - line_total`); a side that is absent reads `NULL`. The check **withholds the
//! total comparison** for an invoice with duplicate headers or `NULL` amounts: those are reported
//! instead of a `total_mismatch`, because no single comparison would be honest. `NULL` is never
//! read as zero.
//!
//! ```
//! use kumosql_checks::reconciliation::{AmountSource, InvoiceReconciliation, Tolerance};
//!
//! let check = InvoiceReconciliation::new(
//!     AmountSource::new("my-project.billing.invoices", ["invoice_id"], "total_amount"),
//!     AmountSource::new("my-project.billing.invoice_lines", ["invoice_id"], "line_amount"),
//!     "0.01".parse::<Tolerance>().unwrap(),
//! )
//! .violation_sql()
//! .unwrap();
//! assert!(check.sql.contains("> CAST('0.01' AS NUMERIC)"));
//! ```
//!
//! Exactness: amounts are summed and compared in the column's own type. Use `NUMERIC`,
//! `BIGNUMERIC` or `INT64` amount columns; `FLOAT64` sums are not exact and the check cannot
//! make them so. Text only: nothing is executed. This check is not admitted as a proof premise.
//!
//! # What zero rows establish
//!
//! [`InvoiceReconciliation::exact_totals`] says what a zero-row result would establish about the
//! totals, given the declared amount types. With tolerance `0` and exact amount types it returns
//! [`TotalsReading::Exact`]: every invoice has one header whose amount equals the exact sum of
//! its lines, so the sum of all header amounts equals the sum of all line amounts. It lists the
//! premises of that conclusion and how each is met. Otherwise it returns
//! [`TotalsReading::Withheld`] with the reasons. A positive tolerance bounds each invoice's
//! difference. It does not establish equality, and the bound does not carry to grand totals: `n`
//! invoices each off by the tolerance pass, with grand totals `n` times the tolerance apart.
//!
//! ```
//! use kumosql_checks::reconciliation::{
//!     AmountSource, AmountType, InvoiceReconciliation, Tolerance, TotalsReading,
//! };
//!
//! let rule = |tolerance: &str| InvoiceReconciliation::new(
//!     AmountSource::new("my-project.billing.invoices", ["invoice_id"], "total_amount"),
//!     AmountSource::new("my-project.billing.invoice_lines", ["invoice_id"], "line_amount"),
//!     tolerance.parse::<Tolerance>().unwrap(),
//! );
//! let exact = rule("0").exact_totals(AmountType::Numeric, AmountType::Numeric).unwrap();
//! assert!(exact.is_exact());
//! let within_a_cent = rule("0.01").exact_totals(AmountType::Numeric, AmountType::Numeric);
//! assert!(!within_a_cent.unwrap().is_exact());
//! ```
//!
//! This is a reading of a result the caller observes, not evidence that the query ran. It is
//! never converted into a fact or a prover premise. The Lean model
//! `experiments/sql-foundations/behavior/InvoiceTotals.lean` proves the exact reading for an
//! integer amount domain, its converse, the tolerance drift and a rounding counterexample.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::typed::{
    each, fresh, ident, invalid, key_aliases, require_column, require_columns, require_table,
};
pub use crate::typed::{BusinessCheckSql, TypedCheckError};

/// The check kind reported in [`BusinessCheckSql::kind`].
pub const KIND: &str = "invoice_reconciliation";

/// The most integer digits of a tolerance: BigQuery `NUMERIC` precision 38, scale 9.
const MAX_INTEGER_DIGITS: usize = 29;
/// The most fractional digits of a tolerance (`NUMERIC` scale). More would be rounded silently.
const MAX_FRACTION_DIGITS: usize = 9;

/// A non-negative, exact decimal tolerance that fits BigQuery `NUMERIC` without rounding.
///
/// Written as a plain decimal string (`"0"`, `"0.01"`, `"12.5"`): no sign, exponent or
/// whitespace, at most 29 integer and 9 fractional digits. Serialized as that string; a JSON
/// number is rejected, so a binary floating-point value can never become the tolerance.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Tolerance(String);

impl Tolerance {
    /// Exact equality.
    pub fn zero() -> Self {
        Tolerance("0".to_owned())
    }

    /// The canonical decimal text (no redundant leading or trailing zeros).
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this is exact equality. `"0.000"` parses to the canonical `"0"`.
    pub fn is_zero(&self) -> bool {
        self.0 == "0"
    }
}

impl FromStr for Tolerance {
    type Err = TypedCheckError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        const FIELD: &str = "tolerance";
        let (int, frac) = match text.split_once('.') {
            Some((i, f)) => (i, Some(f)),
            None => (text, None),
        };
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        if !digits(int) || frac.is_some_and(|f| !digits(f)) {
            return Err(invalid(
                FIELD,
                "must be a non-negative decimal such as `0` or `0.01` (no sign, exponent or spaces)",
            ));
        }
        let int = int.trim_start_matches('0');
        let frac = frac.unwrap_or("").trim_end_matches('0');
        if int.len() > MAX_INTEGER_DIGITS {
            return Err(invalid(
                FIELD,
                "has more than 29 integer digits (NUMERIC range)",
            ));
        }
        if frac.len() > MAX_FRACTION_DIGITS {
            return Err(invalid(
                FIELD,
                "has more than 9 significant fractional digits (NUMERIC would round it)",
            ));
        }
        let int = if int.is_empty() { "0" } else { int };
        Ok(Tolerance(if frac.is_empty() {
            int.to_owned()
        } else {
            format!("{int}.{frac}")
        }))
    }
}

impl TryFrom<String> for Tolerance {
    type Error = TypedCheckError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<Tolerance> for String {
    fn from(value: Tolerance) -> Self {
        value.0
    }
}

impl fmt::Display for Tolerance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One side of the reconciliation: a table, its invoice key columns and its amount column.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AmountSource {
    /// The BigQuery table path, written as one quoted path.
    pub table: String,
    /// The invoice key columns, non-empty and distinct; matched to the other side by position
    /// with `=`.
    pub key: Vec<String>,
    /// The amount column. Must not be a key column.
    pub amount: String,
}

impl AmountSource {
    /// A side over `table`.
    pub fn new<C: Into<String>>(
        table: impl Into<String>,
        key: impl IntoIterator<Item = C>,
        amount: impl Into<String>,
    ) -> Self {
        Self {
            table: table.into(),
            key: key.into_iter().map(Into::into).collect(),
            amount: amount.into(),
        }
    }

    fn validate(
        &self,
        table: &'static str,
        key: &'static str,
        amount: &'static str,
    ) -> Result<(), TypedCheckError> {
        require_table(table, &self.table)?;
        require_columns(key, &self.key)?;
        require_column(amount, &self.amount)?;
        if self.key.contains(&self.amount) {
            return Err(invalid(
                amount,
                "the amount column must not be a key column",
            ));
        }
        Ok(())
    }
}

/// The rule "each header total equals the sum of its lines, within `tolerance`".
///
/// Serialized, every field is required and unknown fields are rejected.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InvoiceReconciliation {
    /// The header side: one row per invoice, carrying the stated total.
    pub headers: AmountSource,
    /// The line side: the rows whose amounts should sum to the header total.
    pub lines: AmountSource,
    /// The largest accepted absolute difference.
    pub tolerance: Tolerance,
}

impl InvoiceReconciliation {
    /// The rule over `headers` and `lines`.
    pub fn new(headers: AmountSource, lines: AmountSource, tolerance: Tolerance) -> Self {
        Self {
            headers,
            lines,
            tolerance,
        }
    }

    /// Checks the structure of the rule: both sides well-formed and keys of equal length.
    pub fn validate(&self) -> Result<(), TypedCheckError> {
        self.headers
            .validate("headers.table", "headers.key", "headers.amount")?;
        self.lines
            .validate("lines.table", "lines.key", "lines.amount")?;
        if self.headers.key.len() != self.lines.key.len() {
            return Err(invalid(
                "lines.key",
                "must have as many columns as `headers.key`",
            ));
        }
        Ok(())
    }

    /// The rule in words.
    pub fn description(&self) -> String {
        format!(
            "{}.{} per ({}) equals SUM({}.{}) per ({}) within {}",
            self.headers.table,
            self.headers.amount,
            self.headers.key.join(", "),
            self.lines.table,
            self.lines.amount,
            self.lines.key.join(", "),
            self.tolerance,
        )
    }

    /// What a zero-row result of [`InvoiceReconciliation::violation_sql`] would establish about
    /// the totals, given the declared SQL types of the header and line amount columns.
    ///
    /// Returns [`TotalsReading::Exact`] exactly when the tolerance is zero and both types are
    /// exact (`INT64`, `NUMERIC`, `BIGNUMERIC`). The reasons of [`TotalsReading::Withheld`] come
    /// in a fixed order: tolerance, then headers, then lines. KumoSQL does not read the schema:
    /// a wrong declaration makes the reading wrong. The result says nothing about whether the
    /// query ran or what it returned.
    ///
    /// # Errors
    /// [`TypedCheckError::InvalidInput`] when [`InvoiceReconciliation::validate`] fails.
    pub fn exact_totals(
        &self,
        headers: AmountType,
        lines: AmountType,
    ) -> Result<TotalsReading, TypedCheckError> {
        self.validate()?;
        let mut reasons = Vec::new();
        if !self.tolerance.is_zero() {
            reasons.push(WithheldReason::NonzeroTolerance);
        }
        for (side, ty) in [(Side::Headers, headers), (Side::Lines, lines)] {
            if !ty.is_exact() {
                reasons.push(WithheldReason::InexactAmount { side });
            }
        }
        Ok(if reasons.is_empty() {
            TotalsReading::Exact {
                premises: TotalsPremise::ALL.to_vec(),
            }
        } else {
            TotalsReading::Withheld { reasons }
        })
    }

    /// Generates the zero-row violation query.
    ///
    /// Output columns: the header key columns under their own names, then `violation`,
    /// `header_rows`, `line_rows`, `header_total`, `line_total` and `difference` (renamed with a
    /// trailing `_` if a key column already has the name).
    ///
    /// # Errors
    /// [`TypedCheckError::InvalidInput`] when [`InvoiceReconciliation::validate`] fails.
    pub fn violation_sql(&self) -> Result<BusinessCheckSql, TypedCheckError> {
        self.validate()?;
        let keys = key_aliases(self.headers.key.len());
        let key_list = keys.join(", ");
        let taken: BTreeSet<String> = self.headers.key.iter().cloned().collect();
        let out: Vec<String> = [
            "violation",
            "header_rows",
            "line_rows",
            "header_total",
            "line_total",
            "difference",
        ]
        .iter()
        .map(|n| fresh(n, &taken))
        .collect();

        let project = |side: &AmountSource| {
            side.key
                .iter()
                .zip(&keys)
                .map(|(c, k)| format!("s.{} AS {k}", ident(c)))
                .chain([format!("s.{} AS amount", ident(&side.amount))])
                .collect::<Vec<_>>()
                .join(", ")
        };
        let null_key = each(&keys, |k| format!("{k} IS NULL"), " OR ");
        let totals = |rows: &str| {
            format!(
                "SELECT {key_list}, COUNT(*) AS row_count, COUNTIF(amount IS NULL) AS null_amounts, \
                 SUM(amount) AS total, LOGICAL_OR({null_key}) AS null_key\n\
                 \x20 FROM {rows} GROUP BY {key_list}"
            )
        };
        let joined_keys = each(
            &keys,
            |k| format!("IF(h.row_count IS NULL, l.{k}, h.{k}) AS {k}"),
            ", ",
        );
        let matched = each(&keys, |k| format!("h.{k} = l.{k}"), " AND ");
        let renamed = self
            .headers
            .key
            .iter()
            .zip(&keys)
            .map(|(c, k)| format!("{k} AS {}", ident(c)))
            .collect::<Vec<_>>()
            .join(", ");
        let measures = format!(
            "header_rows AS {}, line_rows AS {}, header_total AS {}, line_total AS {}, \
             header_total - line_total AS {}",
            ident(&out[1]),
            ident(&out[2]),
            ident(&out[3]),
            ident(&out[4]),
            ident(&out[5]),
        );
        let violation_q = ident(&out[0]);
        let branch = |label: &str, condition: &str| {
            format!(
                "SELECT {renamed}, '{label}' AS {violation_q}, {measures}\n\
                 FROM joined WHERE {condition}"
            )
        };
        let tolerance = format!("CAST('{}' AS NUMERIC)", self.tolerance.as_str());
        let branches = [
            branch("null_header_key", "header_null_key"),
            branch("null_line_key", "line_null_key"),
            branch(
                "missing_lines",
                "header_rows IS NOT NULL AND NOT header_null_key AND line_rows IS NULL",
            ),
            branch(
                "missing_header",
                "line_rows IS NOT NULL AND NOT line_null_key AND header_rows IS NULL",
            ),
            branch(
                "duplicate_header",
                "header_rows > 1 AND NOT header_null_key",
            ),
            branch(
                "null_header_amount",
                "header_null_amounts > 0 AND NOT header_null_key",
            ),
            branch(
                "null_line_amount",
                "line_null_amounts > 0 AND NOT line_null_key",
            ),
            branch(
                "total_mismatch",
                &format!(
                    "header_rows = 1 AND header_null_amounts = 0 AND line_null_amounts = 0 \
                     AND ABS(header_total - line_total) > {tolerance}"
                ),
            ),
        ];

        let sql = format!(
            "WITH header_source AS (\n\
             \x20 SELECT {header_project} FROM {header_table} AS s\n\
             ),\n\
             line_source AS (\n\
             \x20 SELECT {line_project} FROM {line_table} AS s\n\
             ),\n\
             header_totals AS (\n\
             \x20 {header_totals}\n\
             ),\n\
             line_totals AS (\n\
             \x20 {line_totals}\n\
             ),\n\
             joined AS (\n\
             \x20 SELECT {joined_keys},\n\
             \x20   h.row_count AS header_rows, h.null_amounts AS header_null_amounts,\n\
             \x20   h.total AS header_total, h.null_key AS header_null_key,\n\
             \x20   l.row_count AS line_rows, l.null_amounts AS line_null_amounts,\n\
             \x20   l.total AS line_total, l.null_key AS line_null_key\n\
             \x20 FROM header_totals AS h FULL JOIN line_totals AS l ON {matched}\n\
             )\n\
             {branches}",
            header_project = project(&self.headers),
            line_project = project(&self.lines),
            header_table = ident(&self.headers.table),
            line_table = ident(&self.lines.table),
            header_totals = totals("header_source"),
            line_totals = totals("line_source"),
            branches = branches.join("\nUNION ALL\n"),
        );

        let mut columns = self.headers.key.clone();
        columns.extend(out);
        Ok(BusinessCheckSql {
            kind: KIND.to_owned(),
            description: self.description(),
            sql,
            columns,
        })
    }
}

/// The declared SQL type of an amount column. KumoSQL does not read the schema: the caller
/// states it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AmountType {
    /// `INT64`: exact; overflow is a query error.
    #[serde(rename = "int64")]
    Int64,
    /// `NUMERIC`: exact decimal with scale 9; overflow is a query error.
    #[serde(rename = "numeric")]
    Numeric,
    /// `BIGNUMERIC`: exact decimal with scale 38; overflow is a query error.
    #[serde(rename = "bignumeric")]
    BigNumeric,
    /// `FLOAT64`: binary floating point. Sums round and depend on the order of addition.
    #[serde(rename = "float64")]
    Float64,
}

impl AmountType {
    /// Whether `SUM` and subtraction are exact in this type whenever they succeed. Mixing exact
    /// types is exact too: `INT64` and `NUMERIC` coerce to `NUMERIC`, and either coerces to
    /// `BIGNUMERIC`, without rounding.
    pub fn is_exact(self) -> bool {
        !matches!(self, AmountType::Float64)
    }
}

/// One side of the reconciliation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    /// The header relation.
    Headers,
    /// The line relation.
    Lines,
}

/// How a premise of [`TotalsReading::Exact`] is met.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PremiseBasis {
    /// The generated query reports every breach as a row, so zero rows discharge it.
    Checked,
    /// The caller's declaration of the amount types; KumoSQL does not verify it.
    Declared,
    /// Neither checked nor declared: the caller must judge it.
    Assumed,
}

/// A premise of the exact reading of a zero-row result.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TotalsPremise {
    /// Grain: every invoice key has at most one header row.
    OneHeaderPerInvoice,
    /// Coverage: every header has at least one line.
    EveryHeaderHasLines,
    /// Coverage: every line has a header.
    EveryLineHasHeader,
    /// No key column is `NULL` on either side.
    NonNullKeys,
    /// No amount is `NULL` on either side.
    NonNullAmounts,
    /// Both amount types are exact, as declared.
    ExactAmounts,
    /// `=` on non-NULL keys matches exactly the groups `GROUP BY` forms on each side.
    KeyEquality,
    /// The query ran to completion once and returned zero rows.
    CompleteRun,
}

impl TotalsPremise {
    /// Every premise, in the order [`TotalsReading::Exact`] lists them.
    pub const ALL: [TotalsPremise; 8] = [
        TotalsPremise::OneHeaderPerInvoice,
        TotalsPremise::EveryHeaderHasLines,
        TotalsPremise::EveryLineHasHeader,
        TotalsPremise::NonNullKeys,
        TotalsPremise::NonNullAmounts,
        TotalsPremise::ExactAmounts,
        TotalsPremise::KeyEquality,
        TotalsPremise::CompleteRun,
    ];

    /// How the premise is met.
    pub fn basis(self) -> PremiseBasis {
        match self {
            TotalsPremise::OneHeaderPerInvoice
            | TotalsPremise::EveryHeaderHasLines
            | TotalsPremise::EveryLineHasHeader
            | TotalsPremise::NonNullKeys
            | TotalsPremise::NonNullAmounts => PremiseBasis::Checked,
            TotalsPremise::ExactAmounts => PremiseBasis::Declared,
            TotalsPremise::KeyEquality | TotalsPremise::CompleteRun => PremiseBasis::Assumed,
        }
    }

    /// The `violation` labels whose absence discharges a [`PremiseBasis::Checked`] premise;
    /// empty for the others.
    pub fn violations(self) -> &'static [&'static str] {
        match self {
            TotalsPremise::OneHeaderPerInvoice => &["duplicate_header"],
            TotalsPremise::EveryHeaderHasLines => &["missing_lines"],
            TotalsPremise::EveryLineHasHeader => &["missing_header"],
            TotalsPremise::NonNullKeys => &["null_header_key", "null_line_key"],
            TotalsPremise::NonNullAmounts => &["null_header_amount", "null_line_amount"],
            TotalsPremise::ExactAmounts
            | TotalsPremise::KeyEquality
            | TotalsPremise::CompleteRun => &[],
        }
    }

    /// The premise in words.
    pub fn description(self) -> &'static str {
        match self {
            TotalsPremise::OneHeaderPerInvoice => "each invoice key has exactly one header row",
            TotalsPremise::EveryHeaderHasLines => "each header has at least one line row",
            TotalsPremise::EveryLineHasHeader => "each line row has a header",
            TotalsPremise::NonNullKeys => "no key column is NULL on either side",
            TotalsPremise::NonNullAmounts => "no amount is NULL on either side",
            TotalsPremise::ExactAmounts => {
                "both amount columns are INT64, NUMERIC or BIGNUMERIC as declared, so sums and \
                 differences are exact and overflow is a query error"
            }
            TotalsPremise::KeyEquality => {
                "on non-NULL keys, `=` between the two sides matches exactly the groups GROUP BY \
                 forms on each side (review FLOAT64 and collated keys)"
            }
            TotalsPremise::CompleteRun => {
                "the query ran to completion once and returned zero rows; the conclusion covers \
                 only the data it read"
            }
        }
    }
}

/// Why [`InvoiceReconciliation::exact_totals`] withholds the exact reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
#[non_exhaustive]
pub enum WithheldReason {
    /// The tolerance is positive. Zero rows bound each invoice's difference by it, which is not
    /// equality, and `n` passing invoices can put the grand totals `n` times the tolerance apart.
    NonzeroTolerance,
    /// The side's amount type is not exact (`FLOAT64`): sums round and depend on the order of
    /// addition, so a zero difference does not mean equal exact totals.
    InexactAmount {
        /// The side with the inexact type.
        side: Side,
    },
}

/// What a zero-row result of the reconciliation check would establish about totals.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reading", rename_all = "snake_case")]
#[non_exhaustive]
pub enum TotalsReading {
    /// Zero rows would establish, on the data the query read, that every invoice has one header
    /// whose amount equals the exact sum of its line amounts, and that the sum of all header
    /// amounts equals the sum of all line amounts, under `premises`.
    Exact {
        /// Every premise of the conclusion; see [`TotalsPremise::basis`].
        premises: Vec<TotalsPremise>,
    },
    /// Zero rows would not establish equal totals.
    Withheld {
        /// Why, in a fixed order; never empty.
        reasons: Vec<WithheldReason>,
    },
}

impl TotalsReading {
    /// Whether this is [`TotalsReading::Exact`].
    pub fn is_exact(&self) -> bool {
        matches!(self, TotalsReading::Exact { .. })
    }
}
