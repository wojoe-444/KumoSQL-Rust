//! The equivalence prover's public entry points.
//!
//! [`prove_equivalent`] proves two queries return the same rows (as bags, or as sequences with
//! `ignore_row_order: false`), refutes them with a checked counterexample, or answers
//! [`EquivalenceStatus::Unknown`]. Unknown is always preferred to wrong: a proof needs every step
//! to be sound under BigQuery's bag semantics and three-valued logic, and every fact or modeling
//! assumption it rests on is listed in [`EquivalenceResult::assumptions`]. Closed-query proofs
//! also require matching inferred output column types, even when both queries return zero rows.
//!
//! [`prove_statements`] does the same for scripts and Dataform SQLX files: blocks other than SQL
//! must be identical, `${...}` interpolations are masked by content (the same interpolation is
//! the same opaque name on both sides). Both entry points require byte-identical source text
//! for interpolations that can expand to arbitrary SQL. `CREATE TABLE/VIEW ... AS` and
//! `INSERT ... SELECT` are equivalent when their headers match, their queries are equivalent and
//! the written columns are shown to agree (types, and names except for `INSERT`); a view's queries
//! are proven without the declared facts, since the view is read on later databases. Other
//! statements must be equal and pass the nondeterminism gate of the query paths. In a script, a
//! statement's proof does not use the declared facts of relations that earlier statements may
//! write. See `statement_premises.rs`.
//!
//! [`build_bag_verifier_sql`] writes BigQuery SQL that compares the two results as bags: an
//! execution check, never a proof. It compares emitted rows by both `TO_JSON_STRING` (capturing
//! column names and values) and `FORMAT('%T', ...)` (capturing BigQuery runtime value types such
//! as `DATE` vs `STRING`), but cannot check declared column schemas on empty or all-`NULL`
//! results.

use std::collections::HashSet;
use std::sync::Arc;

use crate::sqlx::Input;
use kumosql_sql::ast::*;
use serde::Serialize;

use crate::schema::ProverSchema;
use crate::search::SearchConfig;
use crate::smt::{prove_queries_with_keys, Condition, Counterexample, SmtOptions, SmtStatus};
use crate::synthetic::{
    check_result_equivalence_with_runner, QueryRunner, ResultEquivalenceStatus,
};
use crate::util::fingerprint;
use crate::verdict_reason::{derive, Signals, VerdictReason};

/// Outcomes of the prover.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EquivalenceStatus {
    Proven,
    NotEquivalent,
    Unknown,
}

/// A result and the evidence to audit it.
#[derive(Debug, Clone, Serialize)]
pub struct EquivalenceResult {
    pub status: EquivalenceStatus,
    pub reason: String,
    /// `canonical`, `canonical + predicate solver`, `bounded counterexample search`, ...
    pub proof_method: Option<String>,
    /// Facts and modeling assumptions a proof rests on.
    pub assumptions: Vec<String>,
    pub diagnostics: Vec<String>,
    /// SQL comparing the two results as bags on BigQuery.
    pub verifier_sql: Option<String>,
    pub normalized_left: Option<String>,
    pub normalized_right: Option<String>,
    pub left_fingerprint: Option<String>,
    pub right_fingerprint: Option<String>,
    pub counterexample: Option<Counterexample>,
    /// Conditions under which an unproven pair would be equivalent (see [`crate::smt`]).
    pub conditions: Vec<Condition>,
    /// [`ProveOptions::timeout`] passed before the prover finished, so an `Unknown` status means
    /// "not decided in time", not "no proof exists".
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub timed_out: bool,
    /// What a conditional proof rests on besides [`EquivalenceResult::conditions`]. Kept apart
    /// from `assumptions`, which describe only a proof of the question asked.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conditional_assumptions: Vec<String>,
    /// The pair stayed unknown because the prover does not support the input (a construct it
    /// does not model, or text it could not read), not because a search was inconclusive.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unsupported: bool,
    /// For an [`EquivalenceStatus::Unknown`] result: a typed reason code, where the prover
    /// stopped and the smallest input that would settle the pair (see [`crate::verdict_reason`]).
    /// Always set by the public entry points; the free-text `reason` stays for compatibility.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unknown_reason: Option<VerdictReason>,
}

impl EquivalenceResult {
    /// Whether the change may be applied automatically, under `policy`: see [`crate::admission`].
    /// `left`, `right` and `options` must be what produced this result.
    pub fn admission(
        &self,
        left: &str,
        right: &str,
        options: &ProveOptions,
        policy: &crate::admission::AdmissionPolicy,
    ) -> crate::admission::Admission {
        crate::admission::decide(
            &crate::admission::assess(left, right, self, options),
            policy,
        )
    }

    pub fn unknown(reason: impl Into<String>) -> Self {
        EquivalenceResult {
            status: EquivalenceStatus::Unknown,
            reason: reason.into(),
            proof_method: None,
            assumptions: Vec::new(),
            diagnostics: Vec::new(),
            verifier_sql: None,
            normalized_left: None,
            normalized_right: None,
            left_fingerprint: None,
            right_fingerprint: None,
            counterexample: None,
            conditions: Vec::new(),
            timed_out: false,
            conditional_assumptions: Vec::new(),
            unsupported: false,
            unknown_reason: None,
        }
    }

    /// A result for input the prover does not support.
    pub fn unsupported(reason: impl Into<String>) -> Self {
        EquivalenceResult {
            unsupported: true,
            ..EquivalenceResult::unknown(reason)
        }
    }

    /// The status alone: a proof under the recorded premises. Never permission to apply a
    /// change; use [`EquivalenceResult::admission`] for that.
    pub fn proven(&self) -> bool {
        self.status == EquivalenceStatus::Proven
    }
}

/// How to prove.
#[derive(Clone)]
pub struct ProveOptions {
    /// Compare result bags (default). When false, both queries need an equivalent `ORDER BY`.
    pub ignore_row_order: bool,
    /// Output column names are part of the result (default).
    pub compare_names: bool,
    /// Declared facts the proof may use.
    pub schema: Option<ProverSchema>,
    /// Search for a checked counterexample when no proof is found (default).
    pub counterexamples: bool,
    /// Report conditions under which the pair would be equivalent (default).
    pub conditional: bool,
    pub search: SearchConfig,
    /// An executing evaluator (for example `kumosql-eval`) consulted when the static prover
    /// answers Unknown: a disagreement is a counterexample, an agreement only evidence.
    pub oracle: Option<Arc<dyn QueryRunner + Send + Sync>>,
    /// Seeds the oracle runs on.
    pub oracle_seeds: Vec<u64>,
    /// Read Spark/Calcite constructs BigQuery lacks (`LEFT SEMI/ANTI JOIN`, `(VALUES ...)`,
    /// `SUBSTRING(x FROM a FOR b)`, `$` in names) as the BigQuery SQL they desugar to, see
    /// [`kumosql_sql::parse_statements_extended`]. Off by default: the prover then reads
    /// BigQuery only.
    pub extended_syntax: bool,
    /// Stop each proof attempt after this long (see [`SmtOptions::timeout`]); work that is cut
    /// short is never read as a proof or a refutation. `None` (the default) is no limit.
    pub timeout: Option<std::time::Duration>,
    /// Prove pairs whose queries compute tie-dependent constructs (positional windows such as
    /// `ROW_NUMBER`/`LAG`, `ANY_VALUE`, `ARRAY_AGG` without a deciding `ORDER BY`, `LIMIT` inside a
    /// subquery) from the same rows, on the assumption that rows tied on an ordering are broken
    /// the same way in both queries. Every such proof lists the assumption and the site. Off by
    /// default, when these constructs stay unproven unless a declared unique key decides them.
    pub same_tie_breaking: bool,
}

impl Default for ProveOptions {
    fn default() -> Self {
        ProveOptions {
            ignore_row_order: true,
            compare_names: true,
            schema: None,
            counterexamples: true,
            conditional: true,
            search: SearchConfig::default(),
            oracle: None,
            oracle_seeds: (0..8).collect(),
            extended_syntax: false,
            timeout: None,
            same_tie_breaking: false,
        }
    }
}

impl std::fmt::Debug for ProveOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProveOptions")
            .field("ignore_row_order", &self.ignore_row_order)
            .field("compare_names", &self.compare_names)
            .field("schema", &self.schema)
            .field("counterexamples", &self.counterexamples)
            .field("conditional", &self.conditional)
            .field("search", &self.search)
            .field("oracle", &self.oracle.is_some())
            .field("extended_syntax", &self.extended_syntax)
            .field("timeout", &self.timeout)
            .field("same_tie_breaking", &self.same_tie_breaking)
            .finish()
    }
}

impl ProveOptions {
    /// The options of a proof a caller asked for: the settings a caller decides, every other one
    /// at its default. Build from this wherever a caller's inputs reach the prover, so each place
    /// states them all. A further setting a caller decides becomes a parameter here.
    pub fn for_caller(
        schema: Option<ProverSchema>,
        same_tie_breaking: bool,
        search: SearchConfig,
    ) -> Self {
        // every option is listed: a new one does not compile until this decides who sets it
        let Self {
            ignore_row_order,
            compare_names,
            schema: _,
            counterexamples,
            conditional,
            search: _,
            oracle,
            oracle_seeds,
            extended_syntax,
            timeout,
            same_tie_breaking: _,
        } = Self::default();
        Self {
            ignore_row_order,
            compare_names,
            schema,
            counterexamples,
            conditional,
            search,
            oracle,
            oracle_seeds,
            extended_syntax,
            timeout,
            same_tie_breaking,
        }
    }

    /// Replace the entire schema, including any previously supplied inline facts.
    pub fn with_schema(mut self, schema: ProverSchema) -> Self {
        self.schema = Some(schema);
        self
    }

    /// Add an unchecked [unique key](ProverSchema::with_unique_key) to the current schema.
    /// A proof that uses it is conditional on that key holding in the data.
    ///
    /// Dropping `DISTINCT` over the key also depends on how its columns compare: `DISTINCT` groups
    /// `'A'` and `'a'` together under a case-insensitive collation. A key whose type is not
    /// declared proves under the listed premise that it compares by exact value
    /// ([`EXACT_VALUE_PREMISE`](crate::EXACT_VALUE_PREMISE)); a declared exact type such as
    /// `INT64` needs no such premise, and `FLOAT64` or a non-binary collation keeps `DISTINCT`.
    ///
    /// ```
    /// use kumosql_prover::{prove_equivalent, ProveOptions, ProverSchema, TableSchema};
    ///
    /// let opts = ProveOptions::default().with_unique_key("orders", ["id"]);
    /// let result = prove_equivalent("SELECT DISTINCT id FROM orders", "SELECT id FROM orders", &opts);
    /// assert!(result.proven());
    /// assert!(result.assumptions.iter().any(|a| a.contains("(id) is unique in orders")));
    /// assert!(result.assumptions.iter().any(|a| a.starts_with("orders.id compares by exact value")));
    ///
    /// let typed = ProverSchema::new()
    ///     .with_table("orders", TableSchema::default().with_types([("id", "INT64")]));
    /// let opts = ProveOptions::default()
    ///     .with_schema(typed)
    ///     .with_unique_key("orders", ["id"]);
    /// let result = prove_equivalent("SELECT DISTINCT id FROM orders", "SELECT id FROM orders", &opts);
    /// assert!(result.proven());
    /// assert!(!result.assumptions.iter().any(|a| a.contains("exact value")));
    /// ```
    pub fn with_unique_key<I: AsRef<str>>(
        mut self,
        table: &str,
        key: impl IntoIterator<Item = I>,
    ) -> Self {
        let schema = self.schema.take().unwrap_or_default();
        self.with_schema(schema.with_unique_key(table, key))
    }

    /// Add unchecked [NOT NULL assumptions](ProverSchema::with_not_null) to the current schema.
    /// Inspect [`EquivalenceResult::assumptions`] for the facts a proof relies on.
    pub fn with_not_null<I: AsRef<str>>(
        mut self,
        table: &str,
        columns: impl IntoIterator<Item = I>,
    ) -> Self {
        let schema = self.schema.take().unwrap_or_default();
        self.with_schema(schema.with_not_null(table, columns))
    }

    /// Add unchecked [no-NaN assumptions](ProverSchema::with_not_nan) for FLOAT64 columns to the
    /// current schema. A proof that uses one lists it in [`EquivalenceResult::assumptions`].
    pub fn with_not_nan<I: AsRef<str>>(
        mut self,
        table: &str,
        columns: impl IntoIterator<Item = I>,
    ) -> Self {
        let schema = self.schema.take().unwrap_or_default();
        self.with_schema(schema.with_not_nan(table, columns))
    }

    fn smt(&self) -> SmtOptions<'_> {
        SmtOptions {
            schema: self.schema.as_ref(),
            ignore_row_order: self.ignore_row_order,
            compare_names: self.compare_names,
            counterexamples: self.counterexamples,
            conditional: self.conditional,
            search: self.search,
            timeout: self.timeout,
            same_tie_breaking: self.same_tie_breaking,
            ..SmtOptions::default()
        }
    }
}

fn single_query(sql: &str, side: &str, extended: bool) -> Result<Query, String> {
    let statements = statement_parser(extended)(sql)
        .map_err(|e| format!("the {side} query does not parse: {e}"))?;
    match <[Statement; 1]>::try_from(statements) {
        Ok([Statement::Query(q)]) => Ok(*q),
        Ok(_) => Err(format!(
            "the {side} SQL is not a query (use prove_statements)"
        )),
        Err(v) => Err(format!(
            "the {side} SQL holds {} statements (use prove_statements)",
            v.len()
        )),
    }
}

fn statement_parser(extended: bool) -> fn(&str) -> kumosql_sql::Result<Vec<Statement>> {
    if extended {
        kumosql_sql::parse_statements_extended
    } else {
        kumosql_sql::parse_statements
    }
}

fn bound_options(input: &Input, opts: &ProveOptions) -> Option<ProveOptions> {
    let schema = input.schema(opts.schema.as_ref()?)?;
    Some(opts.clone().with_schema(schema))
}

/// Prove two queries equivalent.
///
/// An unknown result always carries an [`EquivalenceResult::unknown_reason`]. Byte-identical
/// sources are not special-cased here; reports apply [`EquivalenceResult::reflexive`] (see
/// [`IDENTICAL_SOURCE_PREMISE`]).
pub fn prove_equivalent(left: &str, right: &str, opts: &ProveOptions) -> EquivalenceResult {
    let result = prove_pair(left, right, opts);
    settle(result, left, right, opts.extended_syntax)
}

fn prove_pair(left: &str, right: &str, opts: &ProveOptions) -> EquivalenceResult {
    let (left, right) = match Input::pair(left, right) {
        Ok(pair) => pair,
        Err(reason) => return EquivalenceResult::unsupported(reason),
    };
    let l = match single_query(&left.sql, "left", opts.extended_syntax) {
        Ok(q) => q,
        Err(e) => return EquivalenceResult::unsupported(e),
    };
    let r = match single_query(&right.sql, "right", opts.extended_syntax) {
        Ok(q) => q,
        Err(e) => return EquivalenceResult::unsupported(e),
    };
    let bound = bound_options(&left, opts);
    let mut result = prove_parsed(
        &l,
        &r,
        bound.as_ref().unwrap_or(opts),
        left.dynamic,
        &left.output_keys(),
    );
    if !left.interpolated() {
        result.verifier_sql = build_bag_verifier_sql(&left.sql, &right.sql);
    }
    left.restore_equivalence(&mut result);
    result
}

/// Prove two parsed queries equivalent. `dynamic`: they hold masked SQLX expressions that can
/// expand to any SQL, so only identical queries are proven.
pub(crate) fn prove_parsed(
    l: &Query,
    r: &Query,
    opts: &ProveOptions,
    dynamic: bool,
    keys: &[crate::tie_determinism::SqlxKey],
) -> EquivalenceResult {
    let (smt, allow_fallback) = if dynamic {
        (crate::smt::dynamic_identity(l, r, &opts.smt()), false)
    } else {
        prove_queries_with_keys(l, r, &opts.smt(), keys)
    };
    let mut out = EquivalenceResult {
        status: match smt.status {
            SmtStatus::Proven => EquivalenceStatus::Proven,
            SmtStatus::NotEquivalent => EquivalenceStatus::NotEquivalent,
            SmtStatus::ProvenConditionally | SmtStatus::Unknown => EquivalenceStatus::Unknown,
        },
        reason: smt.reason.clone(),
        proof_method: smt.method.clone(),
        assumptions: smt.assumptions.clone(),
        diagnostics: smt.diagnostics.clone(),
        verifier_sql: None,
        left_fingerprint: smt.normalized_left.as_deref().map(fingerprint),
        right_fingerprint: smt.normalized_right.as_deref().map(fingerprint),
        normalized_left: smt.normalized_left.clone(),
        normalized_right: smt.normalized_right.clone(),
        counterexample: smt.counterexample.clone(),
        conditions: smt.conditions.clone(),
        timed_out: smt.timed_out,
        conditional_assumptions: Vec::new(),
        unsupported: smt.unsupported,
        unknown_reason: None,
    };
    if smt.status == SmtStatus::ProvenConditionally {
        out.reason = format!(
            "not proven unconditionally; {} (see conditions)",
            smt.reason
        );
        out.conditional_assumptions = std::mem::take(&mut out.assumptions);
    }
    if allow_fallback {
        if let Some(oracle) = &opts.oracle {
            consult_oracle(l, r, opts, oracle.as_ref(), &mut out);
        }
    }
    if out.status == EquivalenceStatus::Unknown {
        out.unknown_reason = Some(reason_of(&out, Some((l, r)), "query"));
    }
    out
}

fn consult_oracle(
    l: &Query,
    r: &Query,
    opts: &ProveOptions,
    oracle: &(dyn QueryRunner + Send + Sync),
    out: &mut EquivalenceResult,
) {
    let schema = match crate::synthetic::synthetic_schema_for(&[l, r], opts.schema.as_ref()) {
        Ok(s) => s,
        Err(e) => {
            out.diagnostics.push(format!("oracle not run: {e}"));
            return;
        }
    };
    let ls = kumosql_sql::query_to_sql(l);
    let rs = kumosql_sql::query_to_sql(r);
    let check = check_result_equivalence_with_runner(
        &ls,
        &rs,
        &schema,
        opts.schema.as_ref(),
        &opts.oracle_seeds,
        oracle,
    );
    match check.status {
        ResultEquivalenceStatus::Different => {
            out.status = EquivalenceStatus::NotEquivalent;
            out.reason = format!(
                "the oracle evaluator returned different rows: {}",
                check.reason
            );
            out.proof_method = Some("oracle execution".into());
            if let Some(cx) = check.counterexample {
                out.counterexample = Some(cx);
            }
        }
        ResultEquivalenceStatus::Equivalent => out.diagnostics.push(format!(
            "the oracle evaluator agreed on {} synthetic datasets (evidence, not proof)",
            check.seeds_checked.len()
        )),
        _ => out.diagnostics.push(format!("oracle: {}", check.reason)),
    }
}

// ------------------------------------------------------------------ statements

/// A statement with its query replaced by `SELECT 1`, for comparing the rest.
fn header(statement: &Statement) -> Option<(Statement, Query)> {
    let placeholder = || {
        Box::new(Query::from_select(Select::new(vec![SelectItem::expr(
            Expr::Literal(Literal::int(1)),
            None,
        )])))
    };
    let mut s = statement.clone();
    let q = match &mut s {
        Statement::CreateTable(c) => {
            let q = c.query.take()?;
            c.query = Some(placeholder());
            *q
        }
        Statement::CreateView(c) => std::mem::replace(&mut c.query, placeholder())
            .as_ref()
            .clone(),
        Statement::Insert(i) => match &mut i.source {
            InsertSource::Query(q) => std::mem::replace(q, placeholder()).as_ref().clone(),
            InsertSource::Values(_) => return None,
        },
        _ => return None,
    };
    Some((s, q))
}

fn statement_pair(
    l: &Statement,
    r: &Statement,
    opts: &ProveOptions,
    dynamic: bool,
) -> EquivalenceResult {
    match (l, r) {
        (Statement::Query(a), Statement::Query(b)) => prove_parsed(a, b, opts, dynamic, &[]),
        _ => match (header(l), header(r)) {
            (Some((lh, lq)), Some((rh, rq))) => {
                if lh != rh {
                    return EquivalenceResult::unknown(
                        "the statements write different objects, or the same object with different options",
                    );
                }
                // A stored view is read on later databases, which need not meet the declared
                // facts: its queries must be equivalent on every database.
                let view = matches!(lh, Statement::CreateView(_));
                let fact_free;
                let inner_opts = if view && opts.schema.is_some() {
                    fact_free = ProveOptions {
                        schema: None,
                        ..opts.clone()
                    };
                    &fact_free
                } else {
                    opts
                };
                let mut inner = prove_parsed(&lq, &rq, inner_opts, dynamic, &[]);
                if !inner.proven() {
                    if view && opts.schema.is_some() {
                        inner.diagnostics.push(VIEW_FACTS_NOTE.to_string());
                    }
                    return inner;
                }
                // The written object stores the output column types, and names unless it is
                // an INSERT (by position), which a bag proof does not certify.
                let names = !matches!(lh, Statement::Insert(_));
                if let Err(why) = crate::statement_premises::columns_agree(
                    &lq,
                    &rq,
                    inner_opts.schema.as_ref(),
                    names,
                ) {
                    let mut out = EquivalenceResult::unknown(format!(
                        "the queries return the same rows, but the written columns are not shown to agree: {why}"
                    ));
                    out.diagnostics = inner.diagnostics;
                    return out;
                }
                // The statement consumes the rows and writes the target's column defaults, which
                // the inner proof does not judge.
                let (blockers, premises) = crate::statement_premises::header_nondeterminism(
                    &lh,
                    &lq,
                    &rq,
                    inner_opts.schema.as_ref(),
                    opts.same_tie_breaking,
                );
                if !blockers.is_empty() {
                    let mut out = EquivalenceResult::unknown(
                        "the queries return the same rows, but the statements' effect was not shown to be deterministic",
                    );
                    out.diagnostics = inner.diagnostics;
                    out.diagnostics.extend(blockers);
                    return out;
                }
                inner.assumptions.extend(premises);
                inner.assumptions = crate::util::dedup(inner.assumptions);
                inner.reason = format!(
                    "both statements write the same object with the same options and columns; {}",
                    inner.reason
                );
                if view && opts.schema.is_some() {
                    inner.diagnostics.push(VIEW_FACTS_NOTE.to_string());
                }
                inner
            }
            _ => {
                if l == r {
                    let (blocking, assumptions) =
                        crate::statement_premises::statement_nondeterminism(
                            l,
                            opts.schema.as_ref(),
                            opts.same_tie_breaking,
                        );
                    if !blocking.is_empty() {
                        let mut out = EquivalenceResult::unknown(
                            "the statements are identical, but their effect was not shown to be deterministic",
                        );
                        out.diagnostics = blocking;
                        return out;
                    }
                    let mut out = EquivalenceResult::unknown("the statements are identical");
                    out.status = EquivalenceStatus::Proven;
                    out.proof_method = Some("identical".into());
                    out.assumptions = assumptions;
                    if dynamic {
                        // As for a dynamic query: identical source says nothing about the SQL
                        // a masked expression compiles to.
                        out.assumptions.push(MASKED_PREMISE.into());
                        out.diagnostics.push("masked SQLX expression".into());
                    }
                    out
                } else {
                    EquivalenceResult::unknown(
                        "the statements differ and are not queries the prover reads",
                    )
                }
            }
        },
    }
}

/// What a proof of two byte-identical sources rests on. Identical text is the same query, so
/// it is equal to itself by reflexivity; this is not a claim that two executions return the same
/// rows. Random or clock values, rows picked among ties, routines and the expansion of a masked
/// template can differ between runs of either query, and the proof says nothing about that.
pub const IDENTICAL_SOURCE_PREMISE: &str = "the two sources are byte-identical, so they are the same query (equal by reflexivity); nondeterministic values, tie-breaking and masked templates can still differ between two executions";

/// What a proof of two sources that differ only in layout rests on: as
/// [`IDENTICAL_SOURCE_PREMISE`], for one query written with other whitespace, comment spacing
/// or keyword case.
pub const LAYOUT_ONLY_SOURCE_PREMISE: &str = "the two sources differ only in layout (whitespace, comment spacing and keyword case), so they are the same query (equal by reflexivity); nondeterministic values, tie-breaking and masked templates can still differ between two executions";

/// The reason an unresolved result stayed open, derived from what it recorded. `pair` holds the
/// parsed queries when both sides are single queries.
fn reason_of(
    result: &EquivalenceResult,
    pair: Option<(&Query, &Query)>,
    scope: &str,
) -> VerdictReason {
    derive(
        &Signals {
            reason: &result.reason,
            diagnostics: &result.diagnostics,
            conditions: &result.conditions,
            timed_out: result.timed_out,
            unsupported: result.unsupported,
        },
        pair,
        scope,
    )
}

fn parse_pair(left: &str, right: &str, extended: bool) -> Option<(Query, Query)> {
    let one = |sql: &str| {
        let input = Input::new(sql).ok()?;
        match statement_parser(extended)(&input.sql).ok()?.as_slice() {
            [Statement::Query(q)] => Some((**q).clone()),
            _ => None,
        }
    };
    Some((one(left)?, one(right)?))
}

/// The last step of every public entry point: an unknown result gets its typed reason. It never
/// changes a status: the prover's verdict contract (pinned by the Lean proof-coverage replay)
/// is unchanged. Byte-identical sources the prover could not prove stay unknown here; callers
/// that report file comparisons apply [`EquivalenceResult::reflexive`] on top.
fn settle(
    mut result: EquivalenceResult,
    left: &str,
    right: &str,
    extended: bool,
) -> EquivalenceResult {
    if result.status == EquivalenceStatus::Unknown && result.unknown_reason.is_none() {
        let pair = parse_pair(left, right, extended);
        result.unknown_reason = Some(reason_of(
            &result,
            pair.as_ref().map(|(l, r)| (l, r)),
            "query",
        ));
    }
    result
}

impl EquivalenceResult {
    /// The report-level verdict for two sources: when `left` and `right` are byte-identical and
    /// `attempt` (the prover's result for them) is not already proven, the pair is proven by
    /// reflexivity under [`IDENTICAL_SOURCE_PREMISE`]. Whatever the prover could not decide
    /// about the text (a masked template, a nondeterministic call, a construct it does not
    /// model) is not about whether the text equals itself, so it stays a note. An expired time
    /// limit and any non-identical pair return `attempt` unchanged.
    ///
    /// This is a reporting step, not a prover rule: [`prove_equivalent`] and
    /// [`prove_statements`] never apply it. The premise is not in the admission registry, so it
    /// fails closed as unrecognized and never permits a change.
    pub fn reflexive(attempt: EquivalenceResult, left: &str, right: &str) -> EquivalenceResult {
        if left != right || attempt.status == EquivalenceStatus::Proven || attempt.timed_out {
            return attempt;
        }
        identical_source(
            attempt,
            "the two sources are identical",
            IDENTICAL_SOURCE_PREMISE,
        )
    }

    /// [`EquivalenceResult::reflexive`] for two sources the caller has checked to differ only in
    /// layout (`kumosql_rewrite::layout_only_change`), which this crate cannot check itself. It
    /// records [`LAYOUT_ONLY_SOURCE_PREMISE`]. Passing the attempt of any other pair claims
    /// what was not shown.
    pub fn reflexive_layout_only(attempt: EquivalenceResult) -> EquivalenceResult {
        if attempt.status == EquivalenceStatus::Proven || attempt.timed_out {
            return attempt;
        }
        identical_source(
            attempt,
            "the two sources differ only in layout",
            LAYOUT_ONLY_SOURCE_PREMISE,
        )
    }
}

fn identical_source(attempt: EquivalenceResult, reason: &str, premise: &str) -> EquivalenceResult {
    let mut out = EquivalenceResult::unknown(reason);
    out.status = EquivalenceStatus::Proven;
    out.proof_method = Some("identical".into());
    out.assumptions = vec![premise.into()];
    out.diagnostics = attempt.diagnostics;
    if !attempt.reason.is_empty() {
        out.diagnostics.push(format!(
            "the full proof attempt before the identity check ended: {}",
            attempt.reason
        ));
    }
    out
}

/// The compilation premise of an identical statement that holds a masked SQLX expression,
/// worded as the dynamic query identity records it.
const MASKED_PREMISE: &str =
    "a masked Dataform expression compiles to the same deterministic SQL on both sides";

/// Why a view's queries are proven without the declared facts.
pub const VIEW_FACTS_NOTE: &str = "a stored view is read on later databases, so its queries were compared without the declared facts";

/// Check script-local routine identity before extracting queries for standalone proofs.
/// Use folded names only to find potential references, including a changed call that
/// would otherwise be resolved as a built-in. Compare the actual spellings exactly.
pub fn script_routine_calls_match(left: &[Statement], right: &[Statement]) -> bool {
    let created: HashSet<_> = left
        .iter()
        .chain(right)
        .filter_map(|s| match s {
            Statement::CreateFunction(f) => Some(f.name.dotted().to_ascii_uppercase()),
            _ => None,
        })
        .collect();
    if created.is_empty() {
        return true;
    }
    let calls = |s: &Statement| {
        let mut names = Vec::new();
        s.walk_exprs(|e| {
            if let Expr::Function(f) = e {
                if created.contains(&f.upper_name()) {
                    names.push(f.name.dotted());
                }
            }
        });
        names
    };
    left.len() == right.len() && left.iter().zip(right).all(|(a, b)| calls(a) == calls(b))
}

/// Prove two scripts (or Dataform SQLX files) equivalent, statement by statement.
///
/// An unknown result always carries an [`EquivalenceResult::unknown_reason`]. Byte-identical
/// sources are not special-cased here; reports apply [`EquivalenceResult::reflexive`] (see
/// [`IDENTICAL_SOURCE_PREMISE`]).
pub fn prove_statements(left: &str, right: &str, opts: &ProveOptions) -> EquivalenceResult {
    let result = prove_statements_inner(left, right, opts);
    settle(result, left, right, opts.extended_syntax)
}

fn prove_statements_inner(left: &str, right: &str, opts: &ProveOptions) -> EquivalenceResult {
    let (left, right) = match Input::pair(left, right) {
        Ok(pair) => pair,
        Err(reason) => return EquivalenceResult::unsupported(reason),
    };
    let bound = bound_options(&left, opts);
    let opts = bound.as_ref().unwrap_or(opts);
    let dynamic = left.dynamic;
    let parse = statement_parser(opts.extended_syntax);
    let ls = match parse(&left.sql) {
        Ok(s) => s,
        Err(e) => {
            return EquivalenceResult::unsupported(format!("the left SQL does not parse: {e}"))
        }
    };
    let rs = match parse(&right.sql) {
        Ok(s) => s,
        Err(e) => {
            return EquivalenceResult::unsupported(format!("the right SQL does not parse: {e}"))
        }
    };
    if ls.len() != rs.len() {
        return EquivalenceResult::unknown(format!(
            "the scripts hold {} and {} statements",
            ls.len(),
            rs.len()
        ));
    }
    if ls.is_empty() {
        return EquivalenceResult::unknown("no statements");
    }
    if !script_routine_calls_match(&ls, &rs) {
        return EquivalenceResult::unknown("a call to a case-sensitive script function changed");
    }
    if ls.len() == 1 {
        let mut out = match (&ls[0], &rs[0]) {
            (Statement::Query(a), Statement::Query(b)) => {
                prove_parsed(a, b, opts, dynamic, &left.output_keys())
            }
            (a, b) => statement_pair(a, b, opts, dynamic),
        };
        if !dynamic
            && !left.interpolated()
            && matches!((&ls[0], &rs[0]), (Statement::Query(_), Statement::Query(_)))
        {
            out.verifier_sql = build_bag_verifier_sql(&left.sql, &right.sql);
        }
        left.restore_equivalence(&mut out);
        return out;
    }
    let mut assumptions = Vec::new();
    let mut diagnostics = Vec::new();
    // Relations the earlier statements may have written: their declared facts may no longer hold.
    let mut writes = crate::statement_premises::Writes::default();
    for (i, (a, b)) in ls.iter().zip(&rs).enumerate() {
        let restricted = opts
            .schema
            .as_ref()
            .map(|schema| {
                crate::statement_premises::restrict(schema, &left.aliased_writes(&writes))
            })
            .filter(|restricted| Some(restricted) != opts.schema.as_ref());
        let pair_opts = restricted.map(|schema| ProveOptions {
            schema: Some(schema),
            ..opts.clone()
        });
        let mut r = statement_pair(a, b, pair_opts.as_ref().unwrap_or(opts), dynamic);
        if !r.proven() {
            let inner = r
                .unknown_reason
                .clone()
                .unwrap_or_else(|| reason_of(&r, None, "query"));
            if pair_opts.is_some() {
                r.diagnostics.push(format!(
                    "declared facts of relations that earlier statements write ({}) were not used",
                    writes.names().join(", ")
                ));
            }
            let mut out = EquivalenceResult::unknown(format!(
                "statement {} was not proven equivalent: {}",
                i + 1,
                r.reason
            ));
            // The witness, if any, is for this statement in isolation. A script
            // prefix can change the database, so keep the script unresolved.
            diagnostics.extend(r.diagnostics);
            out.diagnostics = crate::util::dedup(diagnostics);
            out.counterexample = r.counterexample;
            out.conditions = r.conditions;
            out.unsupported = r.unsupported;
            out.timed_out = r.timed_out;
            out.unknown_reason = Some(inner.within(&format!("statement {}", i + 1)));
            assumptions.extend(r.conditional_assumptions);
            out.conditional_assumptions = crate::util::dedup(assumptions);
            left.restore_equivalence(&mut out);
            return out;
        }
        assumptions.extend(r.assumptions);
        diagnostics.extend(r.diagnostics);
        writes.extend(crate::statement_premises::written(a));
        writes.extend(crate::statement_premises::written(b));
    }
    let mut out = EquivalenceResult::unknown(format!(
        "all {} statements are pairwise equivalent",
        ls.len()
    ));
    out.status = EquivalenceStatus::Proven;
    out.proof_method = Some("statement by statement".into());
    out.assumptions = crate::util::dedup(assumptions);
    out.diagnostics = crate::util::dedup(diagnostics);
    left.restore_equivalence(&mut out);
    out
}

/// BigQuery SQL comparing two query results as bags (`equivalent` is TRUE when every row occurs
/// equally often in both). `None` unless both are single read-only queries.
///
/// Rows are grouped by both `TO_JSON_STRING(row)` (which preserves column/field names and values)
/// and `FORMAT('%T', row)` (which preserves BigQuery runtime types for non-`NULL` values,
/// distinguishing e.g. `DATE` from `STRING` and `INT64` from `FLOAT64`). Because this is a
/// runtime bag check over emitted rows, empty results and columns whose values are all `NULL`
/// (`FORMAT('%T', ...)` prints untyped `NULL`) do not verify declared output schemas; callers who
/// need strict schema compatibility on empty or all-`NULL` results should compare schemas
/// separately (for example via BigQuery dry-run metadata or `kumosql-types`).
pub fn build_bag_verifier_sql(left: &str, right: &str) -> Option<String> {
    fn embedded_query(sql: &str) -> Option<String> {
        let sql = sql.trim();
        if sql.contains("${") {
            return None;
        }
        kumosql_sql::validate_readonly_query(sql).ok()?;
        single_query(sql, "verified", false).ok()?;
        // Remove only real statement delimiters. A comment can follow the last
        // delimiter, and both strings and comments can themselves contain ';'.
        let mut query = sql.to_owned();
        for token in kumosql_sql::tokenize(sql).ok()?.iter().rev() {
            if token.text == ";" {
                query.replace_range(token.span.start..token.span.end, " ");
            }
        }
        Some(query)
    }

    let (left, right) = Input::pair(left, right).ok()?;
    if left.interpolated() {
        return None;
    }
    let left = embedded_query(&left.sql)?;
    let right = embedded_query(&right.sql)?;
    // Sibling derived tables keep each histogram out of the other input's
    // namespace. A preceding WITH left_counts would shadow a real table.
    Some(format!(
        "SELECT COUNTIF(COALESCE(left_counts.row_count, 0) != COALESCE(right_counts.row_count, 0)) = 0 AS equivalent
FROM (
  SELECT TO_JSON_STRING(left_row) AS row_signature, FORMAT('%T', left_row) AS row_typed, COUNT(*) AS row_count
  FROM (
    {left}
  ) AS left_row
  GROUP BY row_signature, row_typed
) AS left_counts
FULL OUTER JOIN (
  SELECT TO_JSON_STRING(right_row) AS row_signature, FORMAT('%T', right_row) AS row_typed, COUNT(*) AS row_count
  FROM (
    {right}
  ) AS right_row
  GROUP BY row_signature, row_typed
) AS right_counts
USING (row_signature, row_typed)"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prove(a: &str, b: &str) -> EquivalenceResult {
        prove_equivalent(a, b, &ProveOptions::default())
    }

    #[test]
    fn verifier_sql_is_valid_bigquery() {
        let sql = build_bag_verifier_sql("SELECT a FROM t", "SELECT a FROM u;").unwrap();
        assert!(kumosql_sql::parse_query(&sql).is_ok(), "{sql}");
        assert!(build_bag_verifier_sql("DELETE FROM t WHERE TRUE", "SELECT 1").is_none());
    }

    #[test]
    fn verifier_inputs_cannot_see_the_other_histogram() {
        for table in [
            "left_counts",
            "`LEFT_COUNTS`",
            "left_counts_1",
            "right_counts",
        ] {
            let input = format!("SELECT 1 AS x FROM {table}");
            for (left, right) in [
                ("SELECT 1 AS x", input.as_str()),
                (input.as_str(), "SELECT 1 AS x"),
            ] {
                let sql = build_bag_verifier_sql(left, right).unwrap();
                let parsed = kumosql_sql::parse_query(&sql).unwrap();
                assert!(parsed.with.is_none(), "{sql}");
                assert!(sql.contains(&input), "{sql}");
            }
        }
    }

    #[test]
    fn verifier_keeps_comments_and_literal_semicolons_on_both_sides() {
        for comment in ["-- note;", "# note;", "/* note; */"] {
            let input = format!("SELECT 'λ;' AS x; {comment}");
            let sql = build_bag_verifier_sql(&input, &input).unwrap();
            kumosql_sql::parse_query(&sql).unwrap();
            assert_eq!(sql.matches(comment).count(), 2);
            assert_eq!(sql.matches("'λ;'").count(), 2);
            assert!(!sql.contains("AS x;"));
        }
        assert!(build_bag_verifier_sql("SELECT 1; -- note\nSELECT 2", "SELECT 1").is_none());
    }

    #[test]
    fn verifier_sql_distinguishes_date_and_string_via_typed_signature() {
        let left = "SELECT DATE '2026-01-01' AS x";
        let right = "SELECT '2026-01-01' AS x";
        let sql = build_bag_verifier_sql(left, right).unwrap();
        assert!(kumosql_sql::parse_query(&sql).is_ok(), "{sql}");
        assert!(sql.contains("TO_JSON_STRING(left_row)"), "{sql}");
        assert!(sql.contains("FORMAT('%T', left_row)"), "{sql}");
        assert!(sql.contains("FORMAT('%T', right_row)"), "{sql}");
        assert!(sql.contains("USING (row_signature, row_typed)"), "{sql}");

        let eq = prove(left, right);
        assert_eq!(eq.status, EquivalenceStatus::NotEquivalent, "{eq:#?}");
    }

    #[test]
    fn row_order() {
        let r = prove_equivalent(
            "SELECT a FROM t ORDER BY a",
            "SELECT a FROM t",
            &ProveOptions {
                ignore_row_order: false,
                ..ProveOptions::default()
            },
        );
        assert_ne!(r.status, EquivalenceStatus::Proven);
        let r = prove_equivalent(
            "SELECT a, b FROM t WHERE b = 1 AND a = 2 ORDER BY a",
            "SELECT a, b FROM t WHERE a = 2 AND b = 1 ORDER BY a",
            &ProveOptions {
                ignore_row_order: false,
                ..ProveOptions::default()
            },
        );
        assert_eq!(r.status, EquivalenceStatus::Proven, "{r:?}");
        assert!(prove("SELECT a FROM t ORDER BY a", "SELECT a FROM t").proven());
    }

    #[test]
    fn statements_and_sqlx() {
        let r = prove_statements(
            "CREATE OR REPLACE TABLE d.x AS SELECT a FROM t WHERE b = 1 AND c = 2",
            "CREATE OR REPLACE TABLE d.x AS SELECT a FROM t WHERE c = 2 AND b = 1",
            &ProveOptions::default(),
        );
        assert!(r.proven(), "{r:?}");
        let r = prove_statements(
            "CREATE OR REPLACE TABLE d.x AS SELECT a FROM t",
            "CREATE OR REPLACE TABLE d.y AS SELECT a FROM t",
            &ProveOptions::default(),
        );
        assert!(!r.proven());
        let left = "config { type: \"table\" }\nSELECT a FROM ${ref(\"t\")} WHERE b = 1 AND c = 2";
        let right = "config { type: \"table\" }\nSELECT a FROM ${ref(\"t\")} WHERE c = 2 AND b = 1";
        let r = prove_statements(left, right, &ProveOptions::default());
        assert!(r.proven(), "{r:?}");
        let other = "config { type: \"view\" }\nSELECT a FROM ${ref(\"t\")} WHERE c = 2 AND b = 1";
        assert!(!prove_statements(left, other, &ProveOptions::default()).proven());
        // a dynamic expression is only equal to itself
        let a = "SELECT a FROM t ${when(incremental(), \"WHERE x > 1\")}";
        let b = "SELECT a FROM t ${when(incremental(), \"WHERE x > 2\")}";
        assert!(!prove(a, b).proven());
        assert!(prove(a, a).proven());
        let r = prove_statements(
            "SELECT 1 AS x; SELECT a FROM t",
            "SELECT 1 AS x; SELECT t.a FROM t",
            &ProveOptions::default(),
        );
        assert!(r.proven(), "{r:?}");
    }

    #[test]
    fn struct_of_result() {
        let r = prove(
            "SELECT a FROM t WHERE a = 1 AND b = 2",
            "SELECT a FROM t WHERE b = 2 AND a = 1",
        );
        assert!(r.proven());
        assert!(r.verifier_sql.is_some());
        assert_eq!(r.left_fingerprint, r.right_fingerprint);
        assert!(r.assumptions.iter().any(|a| a.contains("runtime errors")));
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["status"], "proven");
    }
}
