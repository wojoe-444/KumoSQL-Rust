//! The constraint-based equivalence prover: canonical forms, predicate reasoning, bounded
//! counterexamples and conditional proofs.
//!
//! [`prove_equivalent_smt`] answers in four ways:
//!
//! * [`SmtStatus::Proven`]: the canonical forms are equal, or equal once every filter slot
//!   (`WHERE`, `HAVING`, `QUALIFY`, outer-join `ON`) is replaced by a placeholder and each pair
//!   of differing filters is proven to keep the same rows by [`crate::logic`];
//! * [`SmtStatus::NotEquivalent`]: a small database on which the two queries return different
//!   bags was found and checked by evaluation ([`Counterexample`]), or the output column names or
//!   counts differ;
//! * [`SmtStatus::ProvenConditionally`]: proven once some facts the queries never state are
//!   assumed (a column is NOT NULL, a column set is unique, a foreign key holds). The conditions
//!   are minimal for this prover, and each carries `check_sql` counting the rows that break it;
//! * [`SmtStatus::Unknown`]: none of these.

use std::collections::HashSet;

use indexmap::IndexMap;
use kumosql_sql::ast::*;
use kumosql_sql::printer::{expr_to_sql, query_to_sql_compact};
use serde::Serialize;

use crate::canonical::{
    canonicalize_query, null_supplied, output_columns, select_aliases, AliasInfo, CanonOptions,
    Canonical, ERRORS_ASSUMPTION, ROUTINE_ASSUMPTION,
};
use crate::logic::{filter_equivalent, Decision, PredicateFacts};
use crate::schema::{ProverSchema, TableSchema};
use crate::search::{
    find_counterexample, infer_specs, satisfies, search, Comparison, Found, SearchConfig,
};
use crate::util::{quote_ident, quote_path};
use crate::value::Value;

/// Outcomes of the constraint-based prover.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SmtStatus {
    Proven,
    /// Equivalent on every database meeting [`SmtEquivalenceResult::conditions`]; never counted
    /// as proven.
    ProvenConditionally,
    NotEquivalent,
    Unknown,
}

/// A database on which two queries return different result bags.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Counterexample {
    /// Table -> rows (column -> value).
    pub tables: IndexMap<String, Vec<IndexMap<String, Value>>>,
    /// Table -> its columns (also for a table without rows).
    pub columns: IndexMap<String, Vec<String>>,
    pub left_rows: Vec<Vec<Value>>,
    pub right_rows: Vec<Vec<Value>>,
    pub description: String,
}

impl Counterexample {
    pub(crate) fn from_found(found: &Found) -> Self {
        let mut tables = IndexMap::new();
        let mut columns = IndexMap::new();
        for (name, t) in &found.database.tables {
            columns.insert(name.clone(), t.columns.clone());
            let rows = t
                .rows
                .iter()
                .map(|r| {
                    t.columns
                        .iter()
                        .cloned()
                        .zip(r.iter().cloned())
                        .collect::<IndexMap<String, Value>>()
                })
                .collect();
            tables.insert(name.clone(), rows);
        }
        let (only_l, only_r) = crate::eval::bag_difference(&found.left, &found.right);
        let mut description = if found.left.columns.len() != found.right.columns.len() {
            format!(
                "the queries return {} and {} columns",
                found.left.columns.len(),
                found.right.columns.len()
            )
        } else {
            format!(
                "on this database the left query returns {} row(s) the right one does not, and the right {} row(s) the left one does not",
                only_l.len(),
                only_r.len()
            )
        };
        if found.inferred {
            description.push_str(
                " (no schema listed the tables' columns: they hold only the columns the queries read)",
            );
        }
        Counterexample {
            tables,
            columns,
            left_rows: found.left.rows.clone(),
            right_rows: found.right.rows.clone(),
            description,
        }
    }

    /// The database as a BigQuery `WITH` clause of literal tables, to run both queries on.
    pub fn as_with_clause(&self) -> String {
        let mut ctes = Vec::new();
        for (name, rows) in &self.tables {
            let alias = quote_ident(name.rsplit('.').next().unwrap_or(name));
            let body = if rows.is_empty() {
                let cols: Vec<String> = self
                    .columns
                    .get(name)
                    .map(|cs| {
                        cs.iter()
                            .map(|c| format!("NULL AS {}", quote_ident(c)))
                            .collect()
                    })
                    .unwrap_or_default();
                let cols = if cols.is_empty() {
                    vec!["NULL AS empty".to_string()]
                } else {
                    cols
                };
                format!("SELECT {} FROM (SELECT 1) WHERE FALSE", cols.join(", "))
            } else {
                rows.iter()
                    .map(|r| {
                        let cols: Vec<String> = r
                            .iter()
                            .map(|(c, v)| format!("{} AS {}", v.to_sql(), quote_ident(c)))
                            .collect();
                        format!("SELECT {}", cols.join(", "))
                    })
                    .collect::<Vec<_>>()
                    .join(" UNION ALL ")
            };
            ctes.push(format!("{alias} AS ({body})"));
        }
        format!("WITH {}", ctes.join(", "))
    }
}

/// What a condition asserts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConditionKind {
    NotNull,
    Unique,
    ForeignKey,
    /// A FLOAT64 column holds no NaN (every ordered comparison with NaN is FALSE).
    NotNan,
}

/// One fact a pair is equivalent under.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct Condition {
    pub kind: ConditionKind,
    /// The table, lower-case, as the prover looks it up.
    pub table: String,
    pub columns: Vec<String>,
    pub parent: Option<String>,
    pub parent_columns: Vec<String>,
    /// The fact in words.
    pub text: String,
    /// A query counting the rows that break the fact (zero when it holds).
    pub check_sql: String,
}

impl Condition {
    pub fn not_null(table: &str, column: &str) -> Self {
        let t = quote_path(table);
        let c = quote_ident(column);
        Condition {
            kind: ConditionKind::NotNull,
            table: table.to_string(),
            columns: vec![column.to_string()],
            parent: None,
            parent_columns: Vec::new(),
            text: format!("{table}.{column} is NOT NULL"),
            check_sql: format!("SELECT COUNT(*) AS violations FROM {t} WHERE {c} IS NULL"),
        }
    }

    /// `column` of `table` never holds a FLOAT64 NaN.
    pub fn not_nan(table: &str, column: &str) -> Self {
        let t = quote_path(table);
        let c = quote_ident(column);
        Condition {
            kind: ConditionKind::NotNan,
            table: table.to_string(),
            columns: vec![column.to_string()],
            parent: None,
            parent_columns: Vec::new(),
            text: format!("{table}.{column} is not NaN"),
            check_sql: format!("SELECT COUNT(*) AS violations FROM {t} WHERE IS_NAN({c})"),
        }
    }

    pub fn unique(table: &str, columns: &[String]) -> Self {
        let t = quote_path(table);
        let cols: Vec<String> = columns.iter().map(|c| quote_ident(c)).collect();
        Condition {
            kind: ConditionKind::Unique,
            table: table.to_string(),
            columns: columns.to_vec(),
            parent: None,
            parent_columns: Vec::new(),
            text: format!("({}) is unique in {table}", columns.join(", ")),
            check_sql: format!(
                "SELECT COUNT(*) AS violations FROM (SELECT {c} FROM {t} GROUP BY {c} HAVING COUNT(*) > 1) AS duplicated",
                c = cols.join(", ")
            ),
        }
    }

    pub fn foreign_key(
        table: &str,
        columns: &[String],
        parent: &str,
        parent_columns: &[String],
    ) -> Self {
        let present: Vec<String> = columns
            .iter()
            .map(|c| format!("c.{} IS NOT NULL", quote_ident(c)))
            .collect();
        let matched: Vec<String> = columns
            .iter()
            .zip(parent_columns)
            .map(|(c, p)| format!("p.{} = c.{}", quote_ident(p), quote_ident(c)))
            .collect();
        Condition {
            kind: ConditionKind::ForeignKey,
            table: table.to_string(),
            columns: columns.to_vec(),
            parent: Some(parent.to_string()),
            parent_columns: parent_columns.to_vec(),
            text: format!(
                "{table}({}) references {parent}({})",
                columns.join(", "),
                parent_columns.join(", ")
            ),
            check_sql: format!(
                "SELECT COUNT(*) AS violations FROM {} AS c WHERE {} AND NOT EXISTS (SELECT 1 FROM {} AS p WHERE {})",
                quote_path(table),
                present.join(" AND "),
                quote_path(parent),
                matched.join(" AND ")
            ),
        }
    }

    /// The assumption text the canonicalizer records when it uses this fact.
    pub(crate) fn fact_text(&self) -> String {
        match self.kind {
            ConditionKind::NotNull => {
                format!("{}.{} is NOT NULL (declared)", self.table, self.columns[0])
            }
            ConditionKind::NotNan => crate::schema::not_nan_fact(&self.table, &self.columns[0]),
            ConditionKind::Unique => format!(
                "({}) is unique in {} (declared key)",
                self.columns.join(", "),
                self.table
            ),
            ConditionKind::ForeignKey => format!(
                "{}({}) references {}({}) (declared foreign key)",
                self.table,
                self.columns.join(", "),
                self.parent.as_deref().unwrap_or_default(),
                self.parent_columns.join(", ")
            ),
        }
    }

    /// A predicate over the condition's table, TRUE on the rows breaking it.
    pub fn violation_predicate(&self) -> String {
        let t = self
            .table
            .rsplit('.')
            .next()
            .unwrap_or(&self.table)
            .to_string();
        match self.kind {
            ConditionKind::NotNull => format!(
                "{}.{} IS NULL",
                quote_ident(&t),
                quote_ident(&self.columns[0])
            ),
            ConditionKind::NotNan => format!(
                "IS_NAN({}.{})",
                quote_ident(&t),
                quote_ident(&self.columns[0])
            ),
            ConditionKind::Unique => {
                let eq: Vec<String> = self
                    .columns
                    .iter()
                    .map(|c| {
                        format!(
                            "d.{c} IS NOT DISTINCT FROM {}.{c}",
                            quote_ident(&t),
                            c = quote_ident(c)
                        )
                    })
                    .collect();
                format!(
                    "(SELECT COUNT(*) FROM {} AS d WHERE {}) > 1",
                    quote_path(&self.table),
                    eq.join(" AND ")
                )
            }
            ConditionKind::ForeignKey => {
                let parent = self.parent.clone().unwrap_or_default();
                let present: Vec<String> = self
                    .columns
                    .iter()
                    .map(|c| format!("{}.{} IS NOT NULL", quote_ident(&t), quote_ident(c)))
                    .collect();
                let matched: Vec<String> = self
                    .columns
                    .iter()
                    .zip(&self.parent_columns)
                    .map(|(c, p)| {
                        format!(
                            "p.{} = {}.{}",
                            quote_ident(p),
                            quote_ident(&t),
                            quote_ident(c)
                        )
                    })
                    .collect();
                format!(
                    "{} AND NOT EXISTS (SELECT 1 FROM {} AS p WHERE {})",
                    present.join(" AND "),
                    quote_path(&parent),
                    matched.join(" AND ")
                )
            }
        }
    }

    fn apply(&self, schema: &mut ProverSchema) {
        let key = schema
            .resolve_key(&self.table)
            .unwrap_or_else(|| self.table.clone());
        if !schema.tables.contains_key(&key) {
            schema.tables.insert(key.clone(), TableSchema::default());
        }
        let table = schema.tables.get_mut(&key).expect("table");
        match self.kind {
            ConditionKind::NotNull => {
                if !table.not_null.contains(&self.columns[0]) {
                    table.not_null.push(self.columns[0].clone());
                }
            }
            ConditionKind::NotNan => {
                if !table.not_nan.contains(&self.columns[0]) {
                    table.not_nan.push(self.columns[0].clone());
                }
            }
            ConditionKind::Unique => {
                if !table.unique_keys.contains(&self.columns) {
                    table.unique_keys.push(self.columns.clone());
                }
            }
            ConditionKind::ForeignKey => {
                let fk = crate::schema::ForeignKey {
                    columns: self.columns.clone(),
                    parent: self.parent.clone().unwrap_or_default(),
                    parent_columns: self.parent_columns.clone(),
                };
                if !table.foreign_keys.contains(&fk) {
                    table.foreign_keys.push(fk);
                }
            }
        }
    }

    fn declared(&self, schema: Option<&ProverSchema>) -> bool {
        let Some(schema) = schema else {
            return false;
        };
        let Some(table) = schema.table(&self.table) else {
            return false;
        };
        match self.kind {
            ConditionKind::NotNull => table.is_not_null(&self.columns[0]),
            ConditionKind::NotNan => table.is_not_nan(&self.columns[0]),
            ConditionKind::Unique => table.key_within(&self.columns).is_some(),
            ConditionKind::ForeignKey => {
                let Some(parent) = self
                    .parent
                    .as_deref()
                    .and_then(|name| schema.resolve_key(name))
                else {
                    return false;
                };
                table.foreign_keys.iter().any(|fk| {
                    fk.columns == self.columns
                        && fk.parent_columns == self.parent_columns
                        && schema.resolve_key(&fk.parent).as_ref() == Some(&parent)
                })
            }
        }
    }
}

/// The result of [`prove_equivalent_smt`].
#[derive(Debug, Clone, Serialize)]
pub struct SmtEquivalenceResult {
    pub status: SmtStatus,
    pub reason: String,
    pub method: Option<String>,
    pub counterexample: Option<Counterexample>,
    pub assumptions: Vec<String>,
    pub conditions: Vec<Condition>,
    pub diagnostics: Vec<String>,
    pub normalized_left: Option<String>,
    pub normalized_right: Option<String>,
    /// The time limit ([`SmtOptions::timeout`]) passed before the prover finished, so
    /// [`SmtStatus::Unknown`] means "not decided in time", not "no proof exists".
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub timed_out: bool,
    /// Unknown because the prover does not support the input, not because a search was
    /// inconclusive.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unsupported: bool,
}

impl SmtEquivalenceResult {
    pub fn unknown(reason: impl Into<String>) -> Self {
        SmtEquivalenceResult {
            status: SmtStatus::Unknown,
            reason: reason.into(),
            method: None,
            counterexample: None,
            assumptions: Vec::new(),
            conditions: Vec::new(),
            diagnostics: Vec::new(),
            normalized_left: None,
            normalized_right: None,
            timed_out: false,
            unsupported: false,
        }
    }

    pub fn proven(&self) -> bool {
        self.status == SmtStatus::Proven
    }

    pub fn conditionally_proven(&self) -> bool {
        self.status == SmtStatus::ProvenConditionally
    }
}

/// How the constraint-based prover works.
#[derive(Debug, Clone, Copy)]
pub struct SmtOptions<'a> {
    pub schema: Option<&'a ProverSchema>,
    pub ignore_row_order: bool,
    pub compare_names: bool,
    /// Search for a counterexample database when the proof fails.
    pub counterexamples: bool,
    /// Look for conditions (NOT NULL, unique, foreign keys) under which the pair is equivalent.
    pub conditional: bool,
    pub search: SearchConfig,
    /// Read `+`, `-` and `*` as exact arithmetic (Python's `exact_arithmetic`): sums and products
    /// that differ only in order or grouping compare equal. Every proof that used it lists
    /// [`crate::exact::EXACT_ARITHMETIC_ASSUMPTION`]; operands that are visibly FLOAT64 or not
    /// numbers are left alone (see [`crate::exact`]).
    pub exact_arithmetic: bool,
    /// Stop after this long. Work that is cut short is never read as a proof or a refutation: the
    /// result is [`SmtStatus::Unknown`] with [`SmtEquivalenceResult::timed_out`] set, unless a
    /// counterexample database was already found and checked. `None` (the default) is no limit.
    pub timeout: Option<std::time::Duration>,
    /// Treat tie-dependent constructs (positional windows, `ANY_VALUE`, `ARRAY_AGG` without a
    /// deciding `ORDER BY`, `LIMIT` inside a subquery) as provable when both queries compute
    /// them from the same rows, on the stated assumption that tied rows are broken the same way
    /// on both sides (see [`SAME_TIE_BREAKING_ASSUMPTION`]). Off by default.
    pub same_tie_breaking: bool,
}

/// Diagnostics that a unique key or the tie-breaking assumption would settle.
const TIE_HINT_FOR: [&str; 3] = [
    "tie-dependent window",
    "order-dependent aggregate",
    "LIMIT inside a subquery",
];

/// What would make the tie-dependent constructs provable.
pub const TIE_HINT: &str = "hint: declare a unique key that the ordering covers (so no rows tie), or set same_tie_breaking to prove the pair on the assumption that ties are broken the same way in both queries";

/// The reason of a pair left unknown because a value or a row selection can differ between
/// runs.
pub const UNSTABLE_SELECTION_REASON: &str =
    "nondeterministic value or row selection was not proven stable";

/// What a proof that accepts tie-dependent constructs rests on.
pub const SAME_TIE_BREAKING_ASSUMPTION: &str =
    "rows that tie on an ordering are broken the same way in both queries (the result is the same up to the tie-breaking BigQuery leaves unspecified)";

impl Default for SmtOptions<'_> {
    fn default() -> Self {
        SmtOptions {
            schema: None,
            ignore_row_order: true,
            compare_names: true,
            counterexamples: true,
            conditional: true,
            search: SearchConfig::default(),
            exact_arithmetic: false,
            timeout: None,
            same_tie_breaking: false,
        }
    }
}

/// Prove two single queries equivalent (see the module docs).
pub fn prove_equivalent_smt(left: &str, right: &str, opts: &SmtOptions) -> SmtEquivalenceResult {
    prove_with_parser(left, right, opts, kumosql_sql::parse_query)
}

/// Prove two single queries using the opt-in Spark/Calcite syntax translations.
pub fn prove_equivalent_smt_extended(
    left: &str,
    right: &str,
    opts: &SmtOptions,
) -> SmtEquivalenceResult {
    prove_with_parser(left, right, opts, kumosql_sql::parse_query_extended)
}

fn prove_with_parser(
    left: &str,
    right: &str,
    opts: &SmtOptions,
    parse: fn(&str) -> kumosql_sql::Result<Query>,
) -> SmtEquivalenceResult {
    // the limit covers everything from here, `prove_queries` included
    let _limit = crate::deadline::attempt(opts.timeout);
    let parse_side = |sql: &str, side| {
        if crate::deadline::expired() {
            return Err(String::new());
        }
        parse(sql).map_err(|e| format!("the {side} query does not parse: {e}"))
    };
    let result = match crate::sqlx::Input::pair(left, right) {
        Err(reason) => SmtEquivalenceResult::unknown(reason),
        Ok((left, right)) => {
            let bound = opts.schema.and_then(|s| left.schema(s));
            let opts = &SmtOptions {
                schema: bound.as_ref().or(opts.schema),
                ..*opts
            };
            match parse_side(&left.sql, "left")
                .and_then(|l| parse_side(&right.sql, "right").map(|r| (l, r)))
            {
                Ok((l, r)) if left.dynamic => dynamic_identity(&l, &r, opts),
                Ok((l, r)) => {
                    let (mut result, _) =
                        prove_queries_with_keys(&l, &r, opts, &left.output_keys());
                    left.restore_smt(&mut result);
                    result
                }
                Err(reason) => SmtEquivalenceResult::unknown(reason),
            }
        }
    };
    settle_deadline(result, opts)
}

/// Only called after comparing the unmasked templates and their enclosing blocks.
pub(crate) fn dynamic_identity(l: &Query, r: &Query, opts: &SmtOptions) -> SmtEquivalenceResult {
    // Parsed equivalence and containment can call this without the parser's
    // outer scope. Enforce the per-attempt limit and any caller deadline here.
    let _limit = crate::deadline::attempt(opts.timeout);
    let result = if crate::deadline::expired() {
        SmtEquivalenceResult::unknown("")
    } else {
        dynamic_identity_within(l, r, opts)
    };
    settle_deadline(result, opts)
}

fn dynamic_identity_within(l: &Query, r: &Query, opts: &SmtOptions) -> SmtEquivalenceResult {
    if l != r {
        return SmtEquivalenceResult::unknown(crate::sqlx::DYNAMIC);
    }
    let mut out = match check_inputs(l, r, opts) {
        Ok(assumptions) => {
            let mut out = SmtEquivalenceResult::unknown("the queries are identical");
            out.status = SmtStatus::Proven;
            out.method = Some("identical".into());
            out.assumptions = assumptions;
            out.assumptions.push(
                "a masked Dataform expression compiles to the same deterministic SQL on both sides"
                    .into(),
            );
            out
        }
        Err(refusal) => *refusal,
    };
    out.diagnostics.push("masked SQLX expression".into());
    out
}

#[derive(Default)]
struct ArrayUse {
    constructed: bool,
}

impl Visitor for ArrayUse {
    fn visit_expr(&mut self, expr: &Expr) {
        self.constructed |= matches!(expr, Expr::ArraySubquery(_));
    }
}

/// Nondeterminism of a query: what blocks a proof, and what a proof must assume.
pub(crate) fn nondeterminism(
    q: &Query,
    schema: Option<&ProverSchema>,
    same_tie_breaking: bool,
) -> (Vec<String>, Vec<String>) {
    nondeterminism_with_keys(q, schema, same_tie_breaking, &[])
}

fn nondeterminism_with_keys(
    q: &Query,
    schema: Option<&ProverSchema>,
    same_tie_breaking: bool,
    keys: &[crate::tie_determinism::SqlxKey],
) -> (Vec<String>, Vec<String>) {
    let facts = crate::gate_lower::query_facts(q, schema, keys);
    crate::gate_lower::agreed(
        crate::gate_lower::rendered(&crate::gate_kernel::query_gate(same_tie_breaking, &facts)),
        legacy_nondeterminism_with_keys(q, schema, same_tie_breaking, keys),
    )
}

/// The earlier implementation of [`nondeterminism_with_keys`], checked against the kernel (the
/// `--volatility` projection reads it).
fn legacy_nondeterminism_with_keys(
    q: &Query,
    schema: Option<&ProverSchema>,
    same_tie_breaking: bool,
    keys: &[crate::tie_determinism::SqlxKey],
) -> (Vec<String>, Vec<String>) {
    let scan = crate::volatile::scan_query(q);
    let mut blocking = scan.hard_blocking();
    // sites that depend on ties: blocking, or an assumption when ties are taken as broken alike
    let mut ties = scan.tie_dependent();
    let mut assumptions = Vec::new();
    // An ARRAY(SELECT ...) keeps its rows' order, which OFFSET, WITH OFFSET or the output observe
    // (a direct UNNEST without offsets does not, and the tie analysis leaves it alone).
    let mut arrays = ArrayUse::default();
    walk_query(q, &mut arrays);
    if arrays.constructed {
        let facts = schema.map(ProverSchema::tie_facts).unwrap_or_default();
        let report = crate::tie_determinism::check_query_ties_with(q, &facts);
        if report.unsupported.is_some() {
            blocking.push("an array whose element order could not be checked".into());
        }
        for finding in report.findings {
            if finding.kind == crate::tie_determinism::TieKind::Array {
                ties.push(format!("tie-dependent array order: {}", finding.detail));
            }
        }
        assumptions.extend(report.judged_assuming);
    }
    if !scan.stable.is_empty() {
        assumptions.push(crate::volatile::STABLE_QUERY_ASSUMPTION.to_string());
    }
    if !scan.routines.is_empty() {
        assumptions.push(ROUTINE_ASSUMPTION.to_string());
    }
    if scan.inner_limits > 0 {
        // a LIMIT inside a subquery is stable when its ORDER BY covers a declared unique key
        let facts = schema.map(ProverSchema::tie_facts).unwrap_or_default();
        let report = crate::tie_determinism::check_query_ties_with(q, &facts);
        let tied = report
            .findings
            .iter()
            .any(|f| f.kind == crate::tie_determinism::TieKind::Limit);
        if report.unsupported.is_some() {
            blocking
                .push("LIMIT inside a subquery can select different rows on each run".to_string());
        } else if tied {
            ties.push("LIMIT inside a subquery can select different rows on each run".to_string());
        } else {
            assumptions.extend(report.judged_assuming);
        }
    }
    if !scan.positional_windows.is_empty() || !scan.row_frames.is_empty() {
        let facts = schema.map(ProverSchema::tie_facts).unwrap_or_default();
        let report = crate::tie_determinism::check_query_ties_with_keys(q, &facts, keys);
        for f in report
            .findings
            .iter()
            .filter(|f| f.kind == crate::tie_determinism::TieKind::Window)
        {
            ties.push(format!("tie-dependent window: {}", f.detail));
        }
        if report.unsupported.is_some() {
            blocking.push("window calls the tie analysis could not read".to_string());
        }
        for j in report.judged_assuming {
            assumptions.push(j);
        }
    }
    if q.limit.is_some() && q.order_by.is_empty() {
        blocking.push("LIMIT without ORDER BY can return different rows on each run".to_string());
    }
    if same_tie_breaking {
        assumptions.extend(
            ties.iter()
                .map(|site| format!("{SAME_TIE_BREAKING_ASSUMPTION}: {site}")),
        );
    } else {
        blocking.extend(ties);
    }
    (blocking, assumptions)
}

/// The prover on parsed queries.
pub fn prove_queries(l: &Query, r: &Query, opts: &SmtOptions) -> SmtEquivalenceResult {
    prove_queries_for_fallback(l, r, opts).0
}

/// Only a pair that passed the input checks may go to another evaluator.
pub(crate) fn prove_queries_for_fallback(
    l: &Query,
    r: &Query,
    opts: &SmtOptions,
) -> (SmtEquivalenceResult, bool) {
    prove_queries_with_keys(l, r, opts, &[])
}

pub(crate) fn prove_queries_with_keys(
    l: &Query,
    r: &Query,
    opts: &SmtOptions,
    keys: &[crate::tie_determinism::SqlxKey],
) -> (SmtEquivalenceResult, bool) {
    let _limit = crate::deadline::attempt(opts.timeout);
    if crate::deadline::expired() {
        return (
            settle_deadline(SmtEquivalenceResult::unknown(""), opts),
            false,
        );
    }
    let forms = match checked_forms(l, r, opts, true, keys) {
        Ok(forms) => forms,
        Err(result) => return (settle_deadline(*result, opts), false),
    };
    // Neither synthetic databases nor external evaluators enforce SQLX output keys.
    // Keep the structural-only restriction for floating-point reductions independent.
    let relies_on_output = keys
        .iter()
        .any(|k| forms.assumptions.contains(&k.premise()));
    let opts = &SmtOptions {
        counterexamples: opts.counterexamples && !relies_on_output,
        ..*opts
    };
    let structural_only = forms.structural_only;
    let rewritten = forms.fd.is_some();
    let result = settle_deadline(prove_queries_within(l, r, opts, forms), opts);
    let allow_fallback = !structural_only
        && !relies_on_output
        && !result.timed_out
        && matches!(
            result.status,
            SmtStatus::Unknown | SmtStatus::ProvenConditionally
        );
    // A fallback evaluates the originals and cannot rely on a rewritten tie check.
    (
        result,
        allow_fallback && (!rewritten || check_inputs(l, r, opts).is_ok()),
    )
}

/// What a result may claim after some step noticed the deadline had passed.
///
/// Every step that is cut short answers "no result" (not proven, no database found), so the
/// answers below it are safe; this is the guard that makes it a rule rather than a property of
/// each step. A counterexample was replayed on both queries in full, so it stands. Everything
/// else (a proof, a conditional proof whose conditions are no longer known to be minimal, an
/// unknown whose reason was a symptom of the cut) becomes [`SmtStatus::Unknown`] with
/// [`SmtEquivalenceResult::timed_out`].
pub(crate) fn settle_deadline(
    mut result: SmtEquivalenceResult,
    opts: &SmtOptions,
) -> SmtEquivalenceResult {
    if !crate::deadline::expired() {
        return result;
    }
    if result.status == SmtStatus::NotEquivalent {
        result.conditions.clear();
        return result;
    }
    let limit = match opts.timeout.or_else(crate::deadline::attempt_limit) {
        Some(t) => format!("the {} ms time limit", t.as_millis()),
        None => "the time limit".to_string(),
    };
    if result.status != SmtStatus::Unknown {
        result.diagnostics.push(format!(
            "a {} result was reached after {limit} had passed in some step, and is not reported",
            match result.status {
                SmtStatus::Proven => "proven",
                SmtStatus::ProvenConditionally => "conditionally proven",
                _ => "decided",
            }
        ));
    } else if !result.reason.is_empty() {
        let last = format!("last reason before the limit: {}", result.reason);
        result.diagnostics.push(last);
    }
    result.status = SmtStatus::Unknown;
    result.reason = format!(
        "{}{limit} was reached before the pair was proven or refuted",
        crate::deadline::TIMED_OUT_PREFIX
    );
    result.method = None;
    result.counterexample = None;
    result.assumptions.clear();
    result.conditions.clear();
    result.timed_out = true;
    result
}

type FdForms = (Query, Query, Vec<String>);

const AGGREGATION_ORDER: &str = "aggregation order may affect a floating-point result";

struct CheckedForms {
    assumptions: Vec<String>,
    fd: Option<FdForms>,
    structural_only: bool,
}

/// Both queries in the form functional dependencies of the schema allow (see
/// [`crate::fd_rewrite`]), with the premises of every rewrite, or `None` when nothing applies.
fn fd_forms(l: &Query, r: &Query, opts: &SmtOptions) -> Option<FdForms> {
    let schema = opts.schema.filter(|s| s.has_functional_dependencies())?;
    let options = crate::fd_rewrite::SimplifyOptions::for_comparison();
    let a = crate::fd_rewrite::simplify_query(l, schema, &options);
    let b = crate::fd_rewrite::simplify_query(r, schema, &options);
    if !a.changed() && !b.changed() {
        return None;
    }
    let premises = crate::util::dedup(
        a.premises()
            .into_iter()
            .chain(b.premises())
            .chain(a.assumptions.iter().cloned())
            .chain(b.assumptions.iter().cloned()),
    );
    Some((a.query, b.query, premises))
}

/// An explicit external backend may decline a pair here, but only the
/// constraint prover reports a local output-shape mismatch as a refutation.
/// A FROM name of several parts whose first part names another range of the query. BigQuery
/// reads it as a path through that range (an implicit, correlated UNNEST); the external
/// encodings read it as a table, so equal table lists would no longer mean equal rows.
fn range_path(q: &Query) -> Option<String> {
    #[derive(Default)]
    struct Ranges {
        names: Vec<String>,
        paths: Vec<(String, String, String)>,
    }
    impl kumosql_sql::ast::Visitor for Ranges {
        fn visit_table_factor(&mut self, factor: &TableFactor) {
            let own = match factor {
                TableFactor::Table { name, alias, .. } => {
                    let own = alias
                        .as_ref()
                        .map_or_else(|| name.base_name(), |a| a.value.clone())
                        .to_ascii_lowercase();
                    let parts = name.parts();
                    if parts.len() > 1 {
                        let first = parts[0].to_ascii_lowercase();
                        self.paths.push((first, name.dotted(), own.clone()));
                    }
                    own
                }
                other => match other.alias() {
                    Some(a) => a.value.to_ascii_lowercase(),
                    None => return,
                },
            };
            self.names.push(own);
        }
    }
    let mut ranges = Ranges::default();
    kumosql_sql::ast::walk_query(q, &mut ranges);
    ranges.paths.into_iter().find_map(|(first, path, own)| {
        let named = ranges.names.iter().filter(|n| **n == first).count();
        (named > usize::from(first == own)).then_some(path)
    })
}

pub(crate) fn external_input_refusal(
    l: &Query,
    r: &Query,
    schema: Option<&ProverSchema>,
) -> Option<SmtEquivalenceResult> {
    for (query, side) in [(l, "left"), (r, "right")] {
        if let Some(path) = range_path(query) {
            return Some(SmtEquivalenceResult::unknown(format!(
                "the {side} query reads {path}, which may be a path through another range (an implicit UNNEST) rather than a table; external backends encode only tables"
            )));
        }
    }
    let opts = SmtOptions {
        schema,
        ..SmtOptions::default()
    };
    let mut refusal = match checked_forms(l, r, &opts, false, &[]) {
        Ok(forms) if forms.structural_only => SmtEquivalenceResult::unknown(AGGREGATION_ORDER),
        Ok(_) => return None,
        Err(result) => *result,
    };
    refusal.status = SmtStatus::Unknown;
    Some(refusal)
}

pub(crate) fn check_inputs(
    l: &Query,
    r: &Query,
    opts: &SmtOptions,
) -> Result<Vec<String>, Box<SmtEquivalenceResult>> {
    checked_forms(l, r, opts, false, &[]).map(|forms| forms.assumptions)
}

fn checked_forms(
    l: &Query,
    r: &Query,
    opts: &SmtOptions,
    simplify: bool,
    keys: &[crate::tie_determinism::SqlxKey],
) -> Result<CheckedForms, Box<SmtEquivalenceResult>> {
    // Validate the original inputs before any rewrite can hide an invalid reference.
    let mut structural_only = false;
    for (query, side) in [(l, "left"), (r, "right")] {
        structural_only |=
            crate::input_checks::check(query, opts.schema, side).map_err(|reason| {
                let mut out = SmtEquivalenceResult::unknown(reason);
                out.unsupported = true;
                Box::new(out)
            })?;
    }
    let fd = if simplify { fd_forms(l, r, opts) } else { None };
    let (pl, pr) = fd.as_ref().map_or((l, r), |f| (&f.0, &f.1));
    let (lb, la) = nondeterminism_with_keys(pl, opts.schema, opts.same_tie_breaking, keys);
    let (rb, ra) = nondeterminism_with_keys(pr, opts.schema, opts.same_tie_breaking, keys);
    let blocking: Vec<String> = crate::util::dedup(lb.into_iter().chain(rb));
    if !blocking.is_empty() {
        let mut out = SmtEquivalenceResult::unknown(UNSTABLE_SELECTION_REASON);
        out.diagnostics = blocking;
        if out
            .diagnostics
            .iter()
            .any(|d| TIE_HINT_FOR.iter().any(|p| d.starts_with(p)))
        {
            out.diagnostics.push(TIE_HINT.to_string());
        }
        return Err(Box::new(out));
    }
    let mut assumptions: Vec<String> = crate::util::dedup(la.into_iter().chain(ra));
    if structural_only {
        assumptions.push(crate::canonical::FLOAT_AGGREGATION_ASSUMPTION.to_string());
    }
    if opts.exact_arithmetic && !structural_only {
        assumptions.push(crate::exact::EXACT_ARITHMETIC_ASSUMPTION.to_string());
    }
    // output columns that differ by name or count are different results
    if let (Some(ln), Some(rn)) = (output_columns(l), output_columns(r)) {
        if ln.len() != rn.len() {
            let mut out = SmtEquivalenceResult::unknown(format!(
                "the queries return {} and {} columns",
                ln.len(),
                rn.len()
            ));
            out.status = SmtStatus::NotEquivalent;
            return Err(Box::new(out));
        }
        if opts.compare_names
            && ln.iter().all(|n| !n.is_empty())
            && rn.iter().all(|n| !n.is_empty())
            && ln != rn
        {
            if ln.iter().zip(&rn).enumerate().any(|(i, (a, b))| {
                a != b
                    && (crate::input_checks::unresolved_label(l, i, opts.schema)
                        || crate::input_checks::unresolved_label(r, i, opts.schema))
            }) {
                return Err(Box::new(SmtEquivalenceResult::unknown(
                    "cannot validate differing implicit output names without declared columns",
                )));
            }
            let mut out = SmtEquivalenceResult::unknown(format!(
                "the queries name their output columns differently ({} vs {})",
                ln.join(", "),
                rn.join(", ")
            ));
            out.status = SmtStatus::NotEquivalent;
            return Err(Box::new(out));
        }
    }
    Ok(CheckedForms {
        assumptions,
        fd,
        structural_only,
    })
}

fn prove_queries_within(
    l: &Query,
    r: &Query,
    opts: &SmtOptions,
    forms: CheckedForms,
) -> SmtEquivalenceResult {
    let CheckedForms {
        mut assumptions,
        fd,
        structural_only,
    } = forms;
    let fd = fd.as_ref();
    if opts.ignore_row_order {
        if let Some(reason) = crate::closed::prove_closed(l, r, opts.compare_names) {
            return SmtEquivalenceResult {
                status: SmtStatus::Proven,
                reason,
                method: Some("closed query evaluation".into()),
                counterexample: None,
                assumptions: crate::util::dedup(assumptions.into_iter().chain([
                    crate::admission::CLOSED_EVALUATION_NOTE.to_string(),
                    ERRORS_ASSUMPTION.to_string(),
                ])),
                conditions: Vec::new(),
                diagnostics: Vec::new(),
                normalized_left: None,
                normalized_right: None,
                timed_out: false,
                unsupported: false,
            };
        }
    }
    let (pl, pr) = fd.map_or((l, r), |f| (&f.0, &f.1));
    // A derived column may hide a FLOAT64 from the arithmetic normalizer.
    // Never treat an unresolved operand as exact in a guarded reduction.
    let proof_opts = SmtOptions {
        exact_arithmetic: opts.exact_arithmetic && !structural_only,
        ..*opts
    };
    let proof = static_proof(pl, pr, opts.schema, &proof_opts);
    if proof.proven {
        assumptions.extend(proof.assumptions);
        if let Some((_, _, premises)) = fd {
            assumptions.extend(premises.iter().cloned());
        }
        assumptions.push(ERRORS_ASSUMPTION.to_string());
        if let Some(schema) = opts.schema {
            if assumptions.iter().any(|a| a.contains("(declared")) {
                assumptions.extend(schema.notes());
            }
        }
        let mut diagnostics = proof.diagnostics;
        if l.limit.is_some() {
            diagnostics.push(
                "both apply the same ORDER BY ... LIMIT: rows tied on the ordering may be picked differently, as on any two runs of either query"
                    .to_string(),
            );
        }
        return SmtEquivalenceResult {
            status: SmtStatus::Proven,
            reason: proof.reason,
            method: Some(proof.method),
            counterexample: None,
            assumptions: crate::util::dedup(assumptions),
            conditions: Vec::new(),
            diagnostics,
            normalized_left: proof.normalized.as_ref().map(|n| n.0.clone()),
            normalized_right: proof.normalized.as_ref().map(|n| n.1.clone()),
            timed_out: false,
            unsupported: false,
        };
    }
    let mut result = SmtEquivalenceResult::unknown(proof.reason.clone());
    result.unsupported = proof.unsupported;
    result.diagnostics = proof.diagnostics.clone();
    result.normalized_left = proof.normalized.as_ref().map(|n| n.0.clone());
    result.normalized_right = proof.normalized.as_ref().map(|n| n.1.clone());
    // A different reduction tree can change rounding. Neither evaluating one
    // possible order nor inferring extra schema facts settles that difference.
    if structural_only {
        result.reason = AGGREGATION_ORDER.into();
        return result;
    }
    let found = if opts.counterexamples {
        find_counterexample(l, r, opts.schema, &opts.search, Comparison::Equal)
    } else {
        None
    };
    if let Some(f) = &found {
        result.status = SmtStatus::NotEquivalent;
        result.reason = "a database on which the queries return different rows was found and checked by evaluation".into();
        result.method = Some("bounded counterexample search".into());
        result.counterexample = Some(Counterexample::from_found(f));
    }
    if opts.conditional {
        if let Some((conditions, extra)) = conditional_proof(l, r, opts, found.as_ref()) {
            if found.is_none() {
                result.status = SmtStatus::ProvenConditionally;
                result.reason = format!(
                    "equivalent on every database meeting {} condition(s)",
                    conditions.len()
                );
                result.method = Some("conditional canonical proof".into());
                assumptions.extend(extra);
                assumptions.push(ERRORS_ASSUMPTION.to_string());
                result.assumptions = crate::util::dedup(assumptions);
            }
            result.conditions = conditions;
        }
    }
    result
}

/// A static proof attempt.
#[derive(Debug, Clone, Default)]
pub(crate) struct StaticProof {
    /// A query could not be canonicalized because it holds an unsupported construct.
    pub unsupported: bool,
    pub proven: bool,
    pub reason: String,
    pub method: String,
    pub assumptions: Vec<String>,
    pub diagnostics: Vec<String>,
    pub normalized: Option<(String, String)>,
}

pub(crate) fn static_proof(
    l: &Query,
    r: &Query,
    schema: Option<&ProverSchema>,
    opts: &SmtOptions,
) -> StaticProof {
    let plain = static_proof_with(l, r, schema, opts, false);
    if plain.proven {
        return plain;
    }
    // a second reading that also takes the columns a WHERE equality fixes as constants
    let fixed = static_proof_with(l, r, schema, opts, true);
    if fixed.proven {
        fixed
    } else {
        plain
    }
}

fn static_proof_with(
    l: &Query,
    r: &Query,
    schema: Option<&ProverSchema>,
    opts: &SmtOptions,
    propagate_constants: bool,
) -> StaticProof {
    let copts = CanonOptions {
        schema,
        ignore_row_order: opts.ignore_row_order,
        compare_names: opts.compare_names,
        propagate_constants,
        exact_arithmetic: opts.exact_arithmetic,
    };
    let lc = match canonicalize_query(l, &copts) {
        Ok(c) => c,
        Err(e) => {
            return StaticProof {
                reason: format!("the left query could not be normalized conservatively: {e}"),
                unsupported: true,
                ..StaticProof::default()
            }
        }
    };
    let rc = match canonicalize_query(r, &copts) {
        Ok(c) => c,
        Err(e) => {
            return StaticProof {
                reason: format!("the right query could not be normalized conservatively: {e}"),
                unsupported: true,
                ..StaticProof::default()
            }
        }
    };
    let normalized = Some((lc.text.clone(), rc.text.clone()));
    let mut assumptions: Vec<String> =
        crate::util::dedup(lc.assumptions.iter().chain(rc.assumptions.iter()).cloned());
    let mut diagnostics: Vec<String> = Vec::new();
    for s in lc.steps.iter().chain(rc.steps.iter()) {
        let d = format!("step: {s}");
        if !diagnostics.contains(&d) {
            diagnostics.push(d);
        }
    }
    if !opts.ignore_row_order && (l.order_by.is_empty() || r.order_by.is_empty()) {
        return StaticProof {
            reason: "exact sequence comparison requires an explicit ORDER BY on both queries"
                .into(),
            normalized,
            diagnostics,
            ..StaticProof::default()
        };
    }
    if lc.text == rc.text && lc.query == rc.query {
        if !opts.ignore_row_order {
            diagnostics
                .push("rows tied on the ORDER BY keys may come back in a different order".into());
        }
        return StaticProof {
            proven: true,
            reason: "the canonical query structures match".into(),
            method: "canonical".into(),
            assumptions,
            diagnostics,
            normalized,
            unsupported: false,
        };
    }
    if let Some(alignment) = align_with_rows(&lc, &rc, schema) {
        let mut all = true;
        let mut used = Vec::new();
        let mut scoped = false;
        let mut values = false;
        // Pairs the three-valued predicate solver decides need no NaN disclosure: it models NaN
        // (unordered comparison atoms), so only pairs left to row conditions record it.
        let mut beyond_solver = false;
        for (a, b) in &alignment.pairs {
            if a.expr == b.expr {
                continue;
            }
            let is_filter = a.kind != SlotKind::Projection;
            if is_filter {
                match filter_equivalent(&a.expr, &b.expr, &PredicateFacts::default()) {
                    Decision::Holds => continue,
                    _ => {
                        // the facts a query's own types and NOT NULL columns give, no row conditions
                        let plain = a.facts.without_row_axioms();
                        if filter_equivalent(&a.expr, &b.expr, &plain).holds() {
                            used.extend(a.fact_texts.iter().cloned());
                            continue;
                        }
                    }
                }
            }
            // row conditions, select-list values and exact SAFE_DIVIDE
            match crate::row_conditions::prove_pair(&a.expr, &b.expr, is_filter, &a.facts) {
                Some(proof) => {
                    used.extend(a.fact_texts.iter().cloned());
                    used.extend(proof.premises);
                    used.extend(proof.notes);
                    scoped = true;
                    values |= !is_filter;
                    beyond_solver = true;
                }
                None => {
                    diagnostics.extend(a.facts.inapplicable.iter().cloned());
                    all = false;
                    break;
                }
            }
        }
        if all {
            assumptions.extend(used);
            if beyond_solver {
                assumptions.push(crate::canonical::NAN_ASSUMPTION.to_string());
            }
            let reason = match (scoped, values) {
                (_, true) => "the canonical structures match, every differing filter keeps the same rows and every differing select-list expression is the same value in every row it sees (three-valued predicate proof; row conditions listed as assumptions)",
                (true, false) => "the canonical structures match and every differing filter keeps the same rows (three-valued predicate proof; row conditions listed as assumptions)",
                _ => "the canonical structures match and every differing filter keeps the same rows (three-valued predicate proof)",
            };
            return StaticProof {
                proven: true,
                reason: reason.into(),
                method: "canonical + predicate solver".into(),
                assumptions: crate::util::dedup(assumptions),
                diagnostics,
                normalized,
                unsupported: false,
            };
        }
    }
    StaticProof {
        reason: "the normalized query structures differ".into(),
        diagnostics,
        normalized,
        ..StaticProof::default()
    }
}

// ------------------------------------------------------------- filter slots

/// Where a filter slot sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlotKind {
    Where,
    Having,
    Qualify,
    On,
    /// A select-list expression compared value by value (only with row conditions, see
    /// [`align_with_rows`]).
    Projection,
}

#[derive(Debug, Clone)]
pub(crate) struct Slot {
    pub kind: SlotKind,
    pub expr: Expr,
    pub facts: PredicateFacts,
    pub fact_texts: Vec<String>,
    /// The select's FROM aliases with their tables (base tables only carry one).
    pub sources: Vec<(String, Option<String>)>,
}

pub(crate) struct Alignment {
    pub pairs: Vec<(Slot, Slot)>,
}

/// Replace every filter of the canonical forms by a placeholder; when the rest is equal, the
/// pairs of filters.
pub(crate) fn align(
    l: &Canonical,
    r: &Canonical,
    schema: Option<&ProverSchema>,
) -> Option<Alignment> {
    align_impl(l, r, schema, false)
}

/// [`align`] that also reads the schema's row conditions into each slot's facts and turns the
/// per-row expressions of a select list into slots (`SlotKind::Projection`). Only the static
/// proof reads those facts, and it lists every condition it uses.
pub(crate) fn align_with_rows(
    l: &Canonical,
    r: &Canonical,
    schema: Option<&ProverSchema>,
) -> Option<Alignment> {
    align_impl(l, r, schema, true)
}

fn align_impl(
    l: &Canonical,
    r: &Canonical,
    schema: Option<&ProverSchema>,
    rows: bool,
) -> Option<Alignment> {
    let mut lq = l.query.clone();
    let mut rq = r.query.clone();
    let mut ls = Vec::new();
    let mut rs = Vec::new();
    let mut n = 0;
    slots_query(&mut lq, &l.aliases, schema, &mut ls, &mut n, rows);
    let mut m = 0;
    slots_query(&mut rq, &r.aliases, schema, &mut rs, &mut m, rows);
    if ls.len() != rs.len() || lq != rq || query_to_sql_compact(&lq) != query_to_sql_compact(&rq) {
        return None;
    }
    Some(Alignment {
        pairs: ls.into_iter().zip(rs).collect(),
    })
}

fn slots_query(
    q: &mut Query,
    aliases: &IndexMap<String, AliasInfo>,
    schema: Option<&ProverSchema>,
    out: &mut Vec<Slot>,
    n: &mut usize,
    rows: bool,
) {
    slots_set_expr(&mut q.body, aliases, schema, out, n, rows);
}

fn slots_set_expr(
    b: &mut SetExpr,
    aliases: &IndexMap<String, AliasInfo>,
    schema: Option<&ProverSchema>,
    out: &mut Vec<Slot>,
    n: &mut usize,
    rows: bool,
) {
    match b {
        SetExpr::Select(s) => slots_select(s, aliases, schema, out, n, rows),
        SetExpr::Query(q) => slots_query(q, aliases, schema, out, n, rows),
        SetExpr::SetOperation { left, right, .. } => {
            slots_set_expr(left, aliases, schema, out, n, rows);
            slots_set_expr(right, aliases, schema, out, n, rows);
        }
        SetExpr::From(_) => {}
    }
}

fn placeholder(n: &mut usize) -> Expr {
    let e = Expr::Parameter(Parameter::Named(format!("__p{n}")));
    *n += 1;
    e
}

fn facts_for(
    aliases_here: &[String],
    nullable: &HashSet<String>,
    aliases: &IndexMap<String, AliasInfo>,
    schema: Option<&ProverSchema>,
    rows: bool,
) -> (PredicateFacts, Vec<String>) {
    let mut facts = PredicateFacts::default();
    let mut texts = Vec::new();
    let Some(schema) = schema else {
        return (facts, texts);
    };
    for alias in aliases_here {
        let Some(key) = aliases.get(alias).and_then(|a| a.table.clone()) else {
            continue;
        };
        let Some(table) = schema.tables.get(&key) else {
            continue;
        };
        let mut columns: Vec<String> = table.columns.clone();
        for c in table.types.keys().chain(table.not_null.iter()) {
            if !columns.contains(c) {
                columns.push(c.clone());
            }
        }
        for c in columns {
            let term = expr_to_sql(&Expr::CompoundIdentifier(vec![
                Ident::new(alias.clone()),
                Ident::new(c.clone()),
            ]));
            if rows {
                if let Some(t) = table.base_type_of(&c) {
                    facts.types.insert(term.clone(), t);
                }
            }
            if !nullable.contains(alias) && table.is_not_null(&c) {
                facts.not_null.insert(term.clone());
                texts.push(format!("{key}.{c} is NOT NULL (declared)"));
            }
            match table.base_type_of(&c).as_deref() {
                Some("INT64") => {
                    facts.integer.insert(term.clone());
                    facts.exact.insert(term);
                    texts.push(format!("{key}.{c} holds INT64 values (declared type)"));
                }
                Some("NUMERIC") | Some("BIGNUMERIC") => {
                    facts.exact.insert(term);
                    texts.push(format!(
                        "{key}.{c} holds exact NUMERIC values (declared type)"
                    ));
                }
                _ => {}
            }
        }
        if rows {
            crate::row_conditions::add_axioms(
                &mut facts,
                &key,
                alias,
                table,
                nullable.contains(alias),
            );
        }
    }
    (facts, texts)
}

fn slots_select(
    s: &mut Select,
    aliases: &IndexMap<String, AliasInfo>,
    schema: Option<&ProverSchema>,
    out: &mut Vec<Slot>,
    n: &mut usize,
    rows: bool,
) {
    // derived tables first
    fn factors(
        f: &mut TableFactor,
        aliases: &IndexMap<String, AliasInfo>,
        schema: Option<&ProverSchema>,
        out: &mut Vec<Slot>,
        n: &mut usize,
        rows: bool,
    ) {
        match f {
            TableFactor::Derived { subquery, .. } => {
                slots_query(subquery, aliases, schema, out, n, rows)
            }
            TableFactor::Pivot { table, .. } | TableFactor::Unpivot { table, .. } => {
                factors(table, aliases, schema, out, n, rows);
            }
            TableFactor::NestedJoin { table, .. } => {
                factors(&mut table.relation, aliases, schema, out, n, rows);
                for j in &mut table.joins {
                    factors(&mut j.relation, aliases, schema, out, n, rows);
                }
            }
            _ => {}
        }
    }
    for t in &mut s.from {
        factors(&mut t.relation, aliases, schema, out, n, rows);
        for j in &mut t.joins {
            factors(&mut j.relation, aliases, schema, out, n, rows);
        }
    }
    let nullable = null_supplied(s);
    let here = select_aliases(s);
    let sources: Vec<(String, Option<String>)> = here
        .iter()
        .map(|a| (a.clone(), aliases.get(a).and_then(|i| i.table.clone())))
        .collect();
    // ON slots
    for t in &mut s.from {
        let mut seen: Vec<String> = crate::canonical::factor_aliases(&t.relation);
        // An alias an outer join inside a parenthesized join NULL-supplies may be NULL in any ON.
        let mut extended: HashSet<String> = crate::canonical::null_supplied_inside(&t.relation);
        for j in &mut t.joins {
            let right = crate::canonical::factor_aliases(&j.relation);
            extended.extend(crate::canonical::null_supplied_inside(&j.relation));
            let visible: Vec<String> = seen
                .iter()
                .chain(&right)
                .filter(|a| !extended.contains(*a))
                .cloned()
                .collect();
            if let JoinConstraint::On(e) = &mut j.constraint {
                let (facts, texts) = facts_for(&visible, &HashSet::new(), aliases, schema, rows);
                let expr = std::mem::replace(e, placeholder(n));
                out.push(Slot {
                    kind: SlotKind::On,
                    expr,
                    facts,
                    fact_texts: texts,
                    sources: sources.clone(),
                });
            }
            match j.kind {
                JoinKind::Left => extended.extend(right.iter().cloned()),
                JoinKind::Right => extended.extend(seen.iter().cloned()),
                JoinKind::Full => {
                    extended.extend(seen.iter().cloned());
                    extended.extend(right.iter().cloned());
                }
                _ => {}
            }
            seen.extend(right);
        }
    }
    let (facts, texts) = facts_for(&here, &nullable, aliases, schema, rows);
    let w = s
        .where_clause
        .take()
        .unwrap_or_else(|| crate::util::bool_lit(true));
    // the rows a select list sees satisfy the query's own WHERE clause (not an assumption)
    let projection_facts = (rows && !crate::util::is_true_lit(&w)).then(|| {
        let mut f = facts.clone();
        f.row_axioms.push(crate::logic::RowAxiom {
            label: None,
            scope: None,
            predicate: w.clone(),
            unknown_permitted: false,
            present_when: None,
        });
        f
    });
    out.push(Slot {
        kind: SlotKind::Where,
        expr: w,
        facts: facts.clone(),
        fact_texts: texts.clone(),
        sources: sources.clone(),
    });
    s.where_clause = Some(placeholder(n));
    // per-row select-list expressions: not under GROUP BY or aggregation, where a rolled-up or
    // grouped value is not one row of a table
    if rows && s.group_by.is_none() && s.having.is_none() {
        let projection_facts = projection_facts.unwrap_or_else(|| facts.clone());
        for item in &mut s.projection {
            let SelectItem::Expr { expr, .. } = item else {
                continue;
            };
            if !crate::row_conditions::projection_eligible(expr) {
                continue;
            }
            let taken = std::mem::replace(expr, placeholder(n));
            out.push(Slot {
                kind: SlotKind::Projection,
                expr: taken,
                facts: projection_facts.clone(),
                fact_texts: texts.clone(),
                sources: sources.clone(),
            });
        }
    }
    let aggregated = s.group_by.is_some()
        || s.projection.iter().any(
            |i| matches!(i, SelectItem::Expr { expr, .. } if crate::util::contains_aggregate(expr)),
        );
    if aggregated {
        let h = s
            .having
            .take()
            .unwrap_or_else(|| crate::util::bool_lit(true));
        out.push(Slot {
            kind: SlotKind::Having,
            expr: h,
            facts: PredicateFacts::default(),
            fact_texts: Vec::new(),
            sources: sources.clone(),
        });
        s.having = Some(placeholder(n));
    }
    if let Some(q) = s.qualify.take() {
        out.push(Slot {
            kind: SlotKind::Qualify,
            expr: q,
            facts: PredicateFacts::default(),
            fact_texts: Vec::new(),
            sources,
        });
        s.qualify = Some(placeholder(n));
    }
}

// ------------------------------------------------------------- conditions

const MAX_CANDIDATES: usize = 40;

/// Candidate facts from the canonical forms: every column read may be NOT NULL; the columns
/// joined by equality may be unique; joined tables may be linked by a foreign key.
fn candidates(forms: &[&Canonical], schema: Option<&ProverSchema>) -> Vec<Condition> {
    let mut out: Vec<Condition> = Vec::new();
    let push = |c: Condition, out: &mut Vec<Condition>| {
        if out.len() < MAX_CANDIDATES && !out.contains(&c) && !c.declared(schema) {
            out.push(c);
        }
    };
    let column = |e: &Expr, aliases: &IndexMap<String, AliasInfo>| -> Option<(String, String)> {
        let Expr::CompoundIdentifier(parts) = e.unnested() else {
            return None;
        };
        if parts.len() != 2 {
            return None;
        }
        let info = aliases.get(&parts[0].value)?;
        if info.derived {
            return None;
        }
        Some((info.table.clone()?, parts[1].value.clone()))
    };
    for form in forms {
        let mut equalities: Vec<((String, String), (String, String))> = Vec::new();
        form.query.walk_exprs(|e| {
            if let Expr::BinaryOp {
                left,
                op: BinaryOperator::Eq,
                right,
            } = e
            {
                if let (Some(a), Some(b)) =
                    (column(left, &form.aliases), column(right, &form.aliases))
                {
                    equalities.push((a, b));
                }
            }
        });
        // keys and foreign keys of joined columns come first: they enable the strongest rewrites
        for (a, b) in &equalities {
            if a.0 == b.0 {
                continue;
            }
            push(
                Condition::unique(&b.0, std::slice::from_ref(&b.1)),
                &mut out,
            );
            push(
                Condition::unique(&a.0, std::slice::from_ref(&a.1)),
                &mut out,
            );
            push(
                Condition::foreign_key(
                    &a.0,
                    std::slice::from_ref(&a.1),
                    &b.0,
                    std::slice::from_ref(&b.1),
                ),
                &mut out,
            );
            push(
                Condition::foreign_key(
                    &b.0,
                    std::slice::from_ref(&b.1),
                    &a.0,
                    std::slice::from_ref(&a.1),
                ),
                &mut out,
            );
        }
        // a negated ordered comparison the canonicalizer kept because an operand may be NaN
        let mut unordered: Vec<(String, String)> = Vec::new();
        form.query.walk_exprs(|e| {
            if let Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr,
            } = e
            {
                if let Expr::BinaryOp {
                    left,
                    op:
                        BinaryOperator::Lt
                        | BinaryOperator::LtEq
                        | BinaryOperator::Gt
                        | BinaryOperator::GtEq,
                    right,
                } = expr.unnested()
                {
                    for side in [left, right] {
                        if let Some(c) = column(side, &form.aliases) {
                            if !unordered.contains(&c) {
                                unordered.push(c);
                            }
                        }
                    }
                }
            }
        });
        for (t, c) in unordered {
            push(Condition::not_nan(&t, &c), &mut out);
        }
        let mut reads: Vec<(String, String)> = Vec::new();
        form.query.walk_exprs(|e| {
            if let Some(c) = column(e, &form.aliases) {
                if !reads.contains(&c) {
                    reads.push(c);
                }
            }
        });
        for (t, c) in reads {
            push(Condition::not_null(&t, &c), &mut out);
        }
    }
    out
}

fn with_conditions(schema: Option<&ProverSchema>, conditions: &[Condition]) -> ProverSchema {
    let mut s = schema.cloned().unwrap_or_default();
    for c in conditions {
        c.apply(&mut s);
    }
    s
}

/// Conditions under which the pair is proven (minimal for this prover), with the assumptions
/// of the proof that are not conditions; `None` when no such set exists or a counterexample meets
/// the conditions.
fn conditional_proof(
    l: &Query,
    r: &Query,
    opts: &SmtOptions,
    unconditional: Option<&Found>,
) -> Option<(Vec<Condition>, Vec<String>)> {
    let copts = CanonOptions {
        schema: opts.schema,
        ignore_row_order: opts.ignore_row_order,
        compare_names: opts.compare_names,
        exact_arithmetic: opts.exact_arithmetic,
        ..CanonOptions::default()
    };
    let lc = canonicalize_query(l, &copts).ok()?;
    let rc = canonicalize_query(r, &copts).ok()?;
    let all = candidates(&[&lc, &rc], opts.schema);
    if all.is_empty() {
        return None;
    }
    let proves = |conds: &[Condition]| -> Option<StaticProof> {
        let schema = with_conditions(opts.schema, conds);
        let p = static_proof(l, r, Some(&schema), opts);
        p.proven.then_some(p)
    };
    proves(&all)?;
    // drop every condition the proof survives without
    let mut kept = all.clone();
    let mut i = 0;
    while i < kept.len() {
        let mut fewer = kept.clone();
        fewer.remove(i);
        if proves(&fewer).is_some() {
            kept = fewer;
        } else {
            i += 1;
        }
    }
    if kept.is_empty() {
        return None;
    }
    let proof = proves(&kept)?;
    let facts: HashSet<String> = kept.iter().map(Condition::fact_text).collect();
    let extra: Vec<String> = proof
        .assumptions
        .into_iter()
        .filter(|a| {
            !facts.contains(a)
                && !kept
                    .iter()
                    .any(|c| a.starts_with(&format!("{}.{} ", c.table, c.columns[0])))
        })
        .collect();
    // soundness guard: a database meeting the conditions must not refute the pair
    let schema = with_conditions(opts.schema, &kept);
    let (specs, inferred) = infer_specs(&[l, r], Some(&schema)).ok()?;
    if let Some(found) = unconditional {
        if satisfies(&found.database, &specs) {
            return None;
        }
    }
    if opts.counterexamples
        && search(l, r, &specs, inferred, &opts.search, Comparison::Equal).is_some()
    {
        return None;
    }
    Some((kept, extra))
}

#[cfg(test)]
mod lean {
    use super::*;

    // Only the closed suite below is exported. Refuse a new column, table,
    // expression, premise or kind rather than silently abstracting it away.
    fn expr(e: &Expr) -> String {
        match e.unnested() {
            Expr::CompoundIdentifier(parts) if parts.len() == 2 && parts[0].value == "__t0" => {
                match parts[1].value.as_str() {
                    "p" => "(.col 0)".into(),
                    "q" => "(.col 1)".into(),
                    _ => panic!("unexpected column"),
                }
            }
            Expr::Literal(Literal::Bool(true)) => "unconditional".into(),
            Expr::IsBool {
                expr: a,
                value: Some(true),
                negated: false,
            } => format!("(.isTrue {})", expr(a)),
            Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr: a,
            } => format!("(.neg {})", expr(a)),
            Expr::BinaryOp { left, op, right } => {
                let op = match op {
                    BinaryOperator::And => "conj",
                    BinaryOperator::Or => "disj",
                    _ => panic!("unexpected operator"),
                };
                format!("(.{op} {} {})", expr(left), expr(right))
            }
            _ => panic!("unexpected Boolean expression"),
        }
    }

    // Read each canonical SELECT independently of the slot extractor.
    // The residual AST must be precisely the one-table fixture.
    fn select(q: &Query) -> String {
        let mut rest = q.clone();
        let SetExpr::Select(s) = &mut rest.body else {
            panic!("unexpected query shape");
        };
        let condition = match s.where_clause.take() {
            Some(w) => format!("(some {})", expr(&w)),
            None => "none".into(),
        };
        let mut columns = Vec::new();
        for item in s.projection.drain(..) {
            let SelectItem::Expr {
                expr: e,
                alias: Some(name),
            } = item
            else {
                panic!("unexpected projection");
            };
            assert!(matches!(name.value.as_str(), "k" | "j"));
            columns.push(format!("(\"{}\", {})", name.value, expr(&e)));
        }
        s.projection
            .push(SelectItem::expr(crate::util::bool_lit(true), None));
        assert!(rest == kumosql_sql::parse_query("SELECT TRUE FROM t AS __t0").unwrap());
        format!("(Select.mk \"t\" {condition} [{}])", columns.join(", "))
    }

    fn pair((a, b): &(Slot, Slot)) -> String {
        assert_eq!(a.kind, b.kind);
        let kind = match a.kind {
            SlotKind::Projection => ".projection",
            SlotKind::Where => ".whereSlot",
            _ => panic!("unexpected slot"),
        };
        assert!(a.fact_texts.is_empty());
        let same = a.expr == b.expr;
        let free = filter_equivalent(&a.expr, &b.expr, &PredicateFacts::default()).holds();
        let plain = filter_equivalent(&a.expr, &b.expr, &a.facts.without_row_axioms()).holds();
        let row = |filter| {
            let proof = crate::row_conditions::prove_pair(&a.expr, &b.expr, filter, &a.facts);
            if let Some(p) = &proof {
                assert!(p.notes.is_empty() && p.premises.is_empty());
            }
            proof.is_some()
        };
        format!(
            "(observed {kind} {same} {free} {plain} {} {} {} {})",
            row(true),
            row(false),
            expr(&a.expr),
            expr(&b.expr)
        )
    }

    #[test]
    #[ignore = "run with experiments/check_lean.py"]
    fn replay_verdict() {
        let schema = ProverSchema::new().with_table(
            "t",
            TableSchema::new(["p", "q"]).with_types([("p", "BOOL"), ("q", "BOOL")]),
        );
        let opts = CanonOptions {
            schema: Some(&schema),
            ..CanonOptions::default()
        };
        for (i, (left, right, expected)) in [
            (
                "q AS k FROM t WHERE p",
                "q AS k FROM t WHERE p IS TRUE",
                true,
            ),
            ("p AS k FROM t", "p IS TRUE AS k FROM t", false),
            (
                "p AS k FROM t WHERE p",
                "p IS TRUE AS k FROM t WHERE p IS TRUE",
                true,
            ),
            (
                "p AS k, q AS j FROM t WHERE p",
                "p IS TRUE AS k, q IS TRUE AS j FROM t WHERE p",
                false,
            ),
            (
                "p AS k, q AS j FROM t WHERE p AND q",
                "p IS TRUE AS k, q IS TRUE AS j FROM t WHERE p AND q",
                true,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let parse = |s| kumosql_sql::parse_query(&format!("SELECT {s}")).unwrap();
            let (l, r) = (parse(left), parse(right));
            let proof = static_proof_with(&l, &r, opts.schema, &SmtOptions::default(), false);
            assert_eq!(proof.proven, expected, "fixture {i}");
            if proof.proven {
                assert_eq!(proof.method, "canonical + predicate solver");
            }
            let result = match proof.assumptions.as_slice() {
                [] if !proof.proven => "none",
                [] => "(some [])",
                [note] if proof.proven && note == crate::canonical::NAN_ASSUMPTION => {
                    "(some [\"NaN\"])"
                }
                _ => panic!("unexpected assumptions"),
            };
            let canon = |q| canonicalize_query(q, &opts).unwrap();
            let (lc, rc) = (canon(&l), canon(&r));
            let slots = align_with_rows(&lc, &rc, opts.schema).unwrap();
            let (w, cols) = slots.pairs.split_first().unwrap();
            let columns = cols.iter().map(pair).collect::<Vec<_>>().join(", ");
            println!(
                "VERDICT {i} {} {} {} [{columns}] {result}",
                select(&lc.query),
                select(&rc.query),
                pair(w)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::TableSchema;

    // Replay every status with deliberately populated fields. The data
    // is synthetic and settlement only sees the thread-local deadline.
    #[test]
    #[ignore = "emits synthetic observations for experiments/check_lean.py"]
    fn deadline_observations() {
        use crate::deadline;
        use std::time::Duration;

        for (outer, inner) in [(false, false), (false, true), (true, false), (true, true)] {
            let _caller = deadline::scope(outer.then_some(Duration::ZERO));
            let opts = SmtOptions {
                timeout: inner.then_some(Duration::ZERO),
                ..Default::default()
            };
            for status in [
                SmtStatus::Proven,
                SmtStatus::ProvenConditionally,
                SmtStatus::NotEquivalent,
                SmtStatus::Unknown,
            ] {
                let attempt = deadline::scope(opts.timeout);
                let mut v = SmtEquivalenceResult::unknown("synthetic");
                v.status = status;
                v.method = Some("method".into());
                v.conditions.push(Condition::not_null("t", "c"));
                v.assumptions = vec!["a".into(), "b".into()];
                v.counterexample = Some(Counterexample {
                    tables: Default::default(),
                    columns: Default::default(),
                    left_rows: vec![vec![Value::Int(1)]],
                    right_rows: Vec::new(),
                    description: "synthetic".into(),
                });
                let result = settle_deadline(v, &opts);
                let hit = deadline::hit();
                drop(attempt);
                println!(
                    "SETTLED {}",
                    serde_json::json!([
                        outer,
                        inner,
                        status,
                        result.status,
                        result.method,
                        result.counterexample.is_some(),
                        result.assumptions,
                        result.conditions.len(),
                        result.timed_out,
                        result.proven(),
                        hit,
                        deadline::hit()
                    ])
                );
            }
        }
    }

    fn prove(a: &str, b: &str) -> SmtEquivalenceResult {
        prove_equivalent_smt(a, b, &SmtOptions::default())
    }

    #[test]
    fn external_backends_cannot_override_input_refusals() {
        let table = TableSchema::new(["a"]).with_types([("a", "FLOAT64")]);
        let schema = ProverSchema::new()
            .with_table("u", table.clone())
            .with_table("t", table);
        for (sql, reason) in [
            (
                "WITH u AS (SELECT 1 AS x) SELECT t.missing AS x FROM t",
                "absent",
            ),
            ("SELECT SUM(a) FROM t", "aggregation order"),
        ] {
            let query = kumosql_sql::parse_query(sql).unwrap();
            let refusal = external_input_refusal(&query, &query, Some(&schema)).unwrap();
            assert_eq!(refusal.status, SmtStatus::Unknown);
            assert!(refusal.reason.contains(reason), "{refusal:?}");
        }
    }

    #[test]
    fn external_backends_refuse_paths_through_a_range() {
        let base = "SELECT x.a FROM proj.ds.t AS x, t.arr";
        for sql in [
            "SELECT t.a FROM proj.ds.t AS t, t.arr",
            "SELECT t.a FROM proj.ds.t AS t JOIN t.arr ON TRUE",
            "SELECT t.a FROM proj.ds.t, t.arr",
            "SELECT s.a FROM proj.ds.t AS s WHERE EXISTS (SELECT 1 FROM s.arr)",
        ] {
            let query = kumosql_sql::parse_query(sql).unwrap();
            let other = kumosql_sql::parse_query(base).unwrap();
            for (l, r) in [(&query, &other), (&other, &query)] {
                let refusal = external_input_refusal(l, r, None).unwrap_or_else(|| panic!("{sql}"));
                assert_eq!(refusal.status, SmtStatus::Unknown);
                assert!(refusal.reason.contains("implicit UNNEST"), "{refusal:?}");
            }
        }
        // A dataset-qualified table whose dataset is no range stays a table.
        for sql in [
            base,
            "SELECT ds.a FROM proj.ds.t AS ds",
            "SELECT a FROM ds.t, ds.u",
        ] {
            let query = kumosql_sql::parse_query(sql).unwrap();
            assert!(range_path(&query).is_none(), "{sql}");
        }
    }

    #[test]
    fn filter_agreement_is_weaker_than_projected_boolean_equality() {
        // For NULL input the two expressions yield UNKNOWN and FALSE respectively.
        let filter = prove(
            "SELECT a FROM t WHERE a > 0",
            "SELECT a FROM t WHERE a > 0 AND a IS NOT NULL",
        );
        assert_eq!(filter.status, SmtStatus::Proven, "{filter:?}");
        let values = prove(
            "SELECT a > 0 AS k FROM t",
            "SELECT a > 0 AND a IS NOT NULL AS k FROM t",
        );
        assert_eq!(values.status, SmtStatus::NotEquivalent, "{values:?}");
        let restricted = prove(
            "SELECT a > 0 AS k FROM t WHERE a IS NOT NULL",
            "SELECT a > 0 AND a IS NOT NULL AS k FROM t WHERE a IS NOT NULL",
        );
        assert_eq!(restricted.status, SmtStatus::Proven, "{restricted:?}");
    }

    #[test]
    fn predicate_alignment_proves_filters() {
        let r = prove(
            "SELECT a FROM t WHERE a > 1 AND a > 2",
            "SELECT a FROM t WHERE a > 2",
        );
        assert_eq!(r.status, SmtStatus::Proven, "{r:?}");
        assert_eq!(r.method.as_deref(), Some("canonical + predicate solver"));
        let r = prove(
            "SELECT a FROM t WHERE (a = 1 OR a = 2) AND b IS NOT NULL AND b = 3",
            "SELECT a FROM t WHERE a IN (1, 2) AND b = 3",
        );
        assert_eq!(r.status, SmtStatus::Proven, "{r:?}");
    }

    #[test]
    fn counterexamples_for_differences() {
        let r = prove(
            "SELECT a FROM t WHERE a > 5",
            "SELECT a FROM t WHERE a > 10",
        );
        assert_eq!(r.status, SmtStatus::NotEquivalent, "{r:?}");
        let c = r.counterexample.unwrap();
        assert!(!c.left_rows.is_empty() || !c.right_rows.is_empty());
        assert!(c.as_with_clause().starts_with("WITH t AS"));
    }

    #[test]
    fn output_names_and_counts() {
        assert_eq!(
            prove("SELECT a AS x FROM t", "SELECT a AS y FROM t").status,
            SmtStatus::NotEquivalent
        );
        assert_eq!(
            prove("SELECT a, b FROM t", "SELECT a FROM t").status,
            SmtStatus::NotEquivalent
        );
    }

    #[test]
    fn conditional_not_null() {
        let r = prove("SELECT COUNT(c) AS n FROM t", "SELECT COUNT(*) AS n FROM t");
        assert_eq!(r.status, SmtStatus::NotEquivalent, "{r:?}");
        assert_eq!(r.conditions.len(), 1, "{r:?}");
        assert_eq!(r.conditions[0].kind, ConditionKind::NotNull);
        assert!(r.conditions[0].check_sql.contains("IS NULL"));
        // with counterexamples off the conditional verdict stands alone
        let r = prove_equivalent_smt(
            "SELECT COUNT(c) AS n FROM t",
            "SELECT COUNT(*) AS n FROM t",
            &SmtOptions {
                counterexamples: false,
                ..SmtOptions::default()
            },
        );
        assert_eq!(r.status, SmtStatus::ProvenConditionally, "{r:?}");
        assert_eq!(r.conditions[0].text, "t.c is NOT NULL");
    }

    #[test]
    fn conditional_foreign_key() {
        let schema = ProverSchema::new()
            .with_table(
                "orders",
                TableSchema::new(["id", "customer_id"]).with_types([("customer_id", "INT64")]),
            )
            .with_table(
                "customers",
                TableSchema::new(["id", "name"]).with_types([("id", "INT64")]),
            );
        let r = prove_equivalent_smt(
            "SELECT o.id FROM orders o LEFT JOIN customers c ON o.customer_id = c.id",
            "SELECT o.id FROM orders o JOIN customers c ON o.customer_id = c.id",
            &SmtOptions {
                schema: Some(&schema),
                counterexamples: false,
                ..SmtOptions::default()
            },
        );
        assert_eq!(r.status, SmtStatus::ProvenConditionally, "{r:?}");
        let kinds: Vec<ConditionKind> = r.conditions.iter().map(|c| c.kind).collect();
        assert!(kinds.contains(&ConditionKind::ForeignKey), "{kinds:?}");
        assert!(kinds.contains(&ConditionKind::NotNull), "{kinds:?}");
        for c in &r.conditions {
            assert!(
                kumosql_sql::parse_query(&c.check_sql).is_ok(),
                "{}",
                c.check_sql
            );
        }
    }

    #[test]
    fn declared_facts_prove_outright() {
        let schema =
            ProverSchema::new().with_table("t", TableSchema::new(["a", "b"]).with_not_null(["b"]));
        let r = prove_equivalent_smt(
            "SELECT a FROM t WHERE b IS NOT NULL",
            "SELECT a FROM t",
            &SmtOptions {
                schema: Some(&schema),
                ..SmtOptions::default()
            },
        );
        assert_eq!(r.status, SmtStatus::Proven, "{r:?}");
        assert!(
            r.assumptions.iter().any(|a| a.contains("t.b is NOT NULL")),
            "{:?}",
            r.assumptions
        );
    }

    #[test]
    fn volatile_calls_block() {
        let r = prove("SELECT RAND() AS r FROM t", "SELECT RAND() AS r FROM t");
        assert_eq!(r.status, SmtStatus::Unknown);
        assert!(r.diagnostics.iter().any(|d| d.contains("RAND")));
    }
}
