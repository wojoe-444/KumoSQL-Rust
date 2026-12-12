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
//! `INSERT ... SELECT` are equivalent when their headers match and their queries are equivalent.
//! Other statements must be equal.
//!
//! [`build_bag_verifier_sql`] writes BigQuery SQL that compares the two results as bags: an
//! execution check, never a proof. It compares emitted rows by both `TO_JSON_STRING` (capturing
//! column names and values) and `FORMAT('%T', ...)` (capturing BigQuery runtime value types such
//! as `DATE` vs `STRING`), but cannot check declared column schemas on empty or all-`NULL`
//! results.

use std::collections::HashSet;
use std::sync::Arc;

use kumosql_sql::ast::*;
use kumosql_sql::sqlx::{
    dynamic_sentinels, mask_sqlx_by_content, masked_template_problem, split_sqlx_sections,
    SqlxSectionKind,
};
use serde::Serialize;

use crate::schema::ProverSchema;
use crate::search::SearchConfig;
use crate::smt::{prove_queries_for_fallback, Condition, Counterexample, SmtOptions, SmtStatus};
use crate::synthetic::{
    check_result_equivalence_with_runner, QueryRunner, ResultEquivalenceStatus,
};
use crate::util::fingerprint;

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
}

impl EquivalenceResult {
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
        }
    }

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
    /// Replace the entire schema, including any previously supplied inline facts.
    pub fn with_schema(mut self, schema: ProverSchema) -> Self {
        self.schema = Some(schema);
        self
    }

    /// Add an unchecked [unique key](ProverSchema::with_unique_key) to the current schema.
    /// A proof that uses it is conditional on that key holding in the data.
    ///
    /// ```
    /// use kumosql_prover::{prove_equivalent, ProveOptions};
    ///
    /// let opts = ProveOptions::default().with_unique_key("orders", ["id"]);
    /// let result = prove_equivalent("SELECT DISTINCT id FROM orders", "SELECT id FROM orders", &opts);
    /// assert!(result.proven());
    /// assert!(result.assumptions.iter().any(|a| a.contains("(id) is unique in orders")));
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

/// Mask SQLX for parsing. `identical_source` compares the inputs before SQLX block removal.
fn masked_pair(
    left: &str,
    right: &str,
    identical_source: bool,
) -> Result<(String, String, bool), String> {
    if !left.contains("${")
        && !right.contains("${")
        && !left.contains("__sqlx_")
        && !right.contains("__sqlx_")
    {
        return Ok((left.to_string(), right.to_string(), false));
    }
    let l = mask_sqlx_by_content(left).map_err(|e| format!("SQLX: {e}"))?;
    let r = mask_sqlx_by_content(right).map_err(|e| format!("SQLX: {e}"))?;
    if let Some(problem) = masked_template_problem(&[&l, &r]) {
        return Err(problem.to_string());
    }
    let dynamic = !dynamic_sentinels(left)
        .map_err(|e| e.to_string())?
        .is_empty()
        || !dynamic_sentinels(right)
            .map_err(|e| e.to_string())?
            .is_empty();
    // A dynamic expansion can end in a line comment. A newline discarded by the
    // parser can then decide whether the next clause runs.
    if dynamic && !identical_source {
        return Err(
            "a dynamic SQLX expression can change how surrounding SQL is parsed. \
             Compile the SQLX before comparing different sources"
                .into(),
        );
    }
    Ok((l, r, dynamic))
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

/// Prove two queries equivalent.
pub fn prove_equivalent(left: &str, right: &str, opts: &ProveOptions) -> EquivalenceResult {
    let (l_sql, r_sql, dynamic) = match masked_pair(left, right, left == right) {
        Ok(x) => x,
        Err(reason) => return EquivalenceResult::unknown(reason),
    };
    let l = match single_query(&l_sql, "left", opts.extended_syntax) {
        Ok(q) => q,
        Err(e) => return EquivalenceResult::unknown(e),
    };
    let r = match single_query(&r_sql, "right", opts.extended_syntax) {
        Ok(q) => q,
        Err(e) => return EquivalenceResult::unknown(e),
    };
    let mut result = prove_parsed(&l, &r, opts, dynamic);
    if !dynamic && !left.contains("${") && !right.contains("${") {
        result.verifier_sql = build_bag_verifier_sql(left, right);
    }
    result
}

/// For dynamic SQLX, `masked_pair` has already checked that the sources are identical.
fn prove_parsed(l: &Query, r: &Query, opts: &ProveOptions, dynamic: bool) -> EquivalenceResult {
    if dynamic {
        let mut out = if l == r {
            match crate::smt::check_inputs(l, r, &opts.smt()) {
                Ok(assumptions) => {
                    let mut out = EquivalenceResult::unknown("the queries are identical");
                    out.status = EquivalenceStatus::Proven;
                    out.proof_method = Some("identical".into());
                    out.assumptions = assumptions;
                    out.assumptions.push(
                        "a masked Dataform expression compiles to the same SQL on both sides"
                            .into(),
                    );
                    out
                }
                Err(refusal) => {
                    let mut out = EquivalenceResult::unknown(refusal.reason);
                    out.diagnostics = refusal.diagnostics;
                    out
                }
            }
        } else {
            EquivalenceResult::unknown(
                "the queries hold Dataform expressions that can compile to any SQL; only identical queries are proven",
            )
        };
        out.diagnostics.push("masked SQLX expression".into());
        return out;
    }
    let (smt, allow_fallback) = prove_queries_for_fallback(l, r, &opts.smt());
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
    };
    if smt.status == SmtStatus::ProvenConditionally {
        out.reason = format!(
            "not proven unconditionally; {} (see conditions)",
            smt.reason
        );
        out.assumptions.clear();
    }
    if allow_fallback {
        if let Some(oracle) = &opts.oracle {
            consult_oracle(l, r, opts, oracle.as_ref(), &mut out);
        }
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
        (Statement::Query(a), Statement::Query(b)) => prove_parsed(a, b, opts, dynamic),
        _ => match (header(l), header(r)) {
            (Some((lh, lq)), Some((rh, rq))) => {
                if lh != rh {
                    return EquivalenceResult::unknown(
                        "the statements write different objects, or the same object with different options",
                    );
                }
                let mut inner = prove_parsed(&lq, &rq, opts, dynamic);
                if inner.proven() {
                    inner.reason = format!(
                        "both statements write the same object with the same options; {}",
                        inner.reason
                    );
                }
                inner
            }
            _ => {
                if l == r {
                    let mut out = EquivalenceResult::unknown("the statements are identical");
                    out.status = EquivalenceStatus::Proven;
                    out.proof_method = Some("identical".into());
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
pub fn prove_statements(left: &str, right: &str, opts: &ProveOptions) -> EquivalenceResult {
    let sqlx = kumosql_sql::looks_like_sqlx(left) || kumosql_sql::looks_like_sqlx(right);
    let (l_sql, r_sql) = if sqlx {
        let (ls, rs) = match (split_sqlx_sections(left), split_sqlx_sections(right)) {
            (Ok(a), Ok(b)) => (a, b),
            (Err(e), _) | (_, Err(e)) => return EquivalenceResult::unknown(format!("SQLX: {e}")),
        };
        fn blocks(s: &[kumosql_sql::SqlxSection]) -> Vec<(SqlxSectionKind, &str)> {
            s.iter()
                .filter(|x| x.is_block())
                .map(|x| (x.kind.clone(), x.text.trim()))
                .collect()
        }
        if blocks(&ls) != blocks(&rs) {
            return EquivalenceResult::unknown(
                "the SQLX files differ outside their SQL (config, js, pre/post operations)",
            );
        }
        let sql = |s: &[kumosql_sql::SqlxSection]| -> String {
            s.iter()
                .filter(|x| !x.is_block())
                .map(|x| x.text.clone())
                .collect::<Vec<_>>()
                .join("\n")
        };
        (sql(&ls), sql(&rs))
    } else {
        (left.to_string(), right.to_string())
    };
    let (l_sql, r_sql, dynamic) = match masked_pair(&l_sql, &r_sql, left == right) {
        Ok(x) => x,
        Err(reason) => return EquivalenceResult::unknown(reason),
    };
    let parse = statement_parser(opts.extended_syntax);
    let ls = match parse(&l_sql) {
        Ok(s) => s,
        Err(e) => return EquivalenceResult::unknown(format!("the left SQL does not parse: {e}")),
    };
    let rs = match parse(&r_sql) {
        Ok(s) => s,
        Err(e) => return EquivalenceResult::unknown(format!("the right SQL does not parse: {e}")),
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
        let mut out = statement_pair(&ls[0], &rs[0], opts, dynamic);
        if !dynamic
            && !sqlx
            && matches!((&ls[0], &rs[0]), (Statement::Query(_), Statement::Query(_)))
        {
            out.verifier_sql = build_bag_verifier_sql(left, right);
        }
        return out;
    }
    let mut assumptions = Vec::new();
    let mut diagnostics = Vec::new();
    for (i, (a, b)) in ls.iter().zip(&rs).enumerate() {
        let r = statement_pair(a, b, opts, dynamic);
        if !r.proven() {
            let mut out = EquivalenceResult::unknown(format!(
                "statement {} was not proven equivalent: {}",
                i + 1,
                r.reason
            ));
            out.diagnostics = r.diagnostics;
            out.counterexample = r.counterexample;
            out.conditions = r.conditions;
            return out;
        }
        assumptions.extend(r.assumptions);
        diagnostics.extend(r.diagnostics);
    }
    let mut out = EquivalenceResult::unknown(format!(
        "all {} statements are pairwise equivalent",
        ls.len()
    ));
    out.status = EquivalenceStatus::Proven;
    out.proof_method = Some("statement by statement".into());
    out.assumptions = crate::util::dedup(assumptions);
    out.diagnostics = crate::util::dedup(diagnostics);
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

    let left = embedded_query(left)?;
    let right = embedded_query(right)?;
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
