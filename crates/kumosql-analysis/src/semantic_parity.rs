//! Semantic information parity oracle.
//!
//! Given a legacy SQL query `L` and a replacement representation `N` (either a single
//! table/view/cube query or a star schema of a fact query left-joined to dimensions),
//! [`check_semantic_parity`] determines whether `L` (optionally restricted to a
//! downstream `column_mask`) can be reconstructed from `N` via a BI-expressible
//! derivation query `V(N)`.
//!
//! Candidate synthesis covers seven derivation classes:
//! 1. Renames and compatible casts
//! 2. Filtered atomic measures (`SUM(CASE WHEN ... THEN x END)`, `COUNTIF(...)`)
//! 3. Ratios and averages recomputed from preserved additive parts
//! 4. Categorical <-> one-hot indicator encodings
//! 5. Discriminator / `ROW_FAMILY` slicing and pivoting
//! 6. Coarser-grain rollups over decomposable aggregates (reusing [`crate::rollups::DECOMPOSABLE`])
//! 7. Scope filtering (narrowing a broader `N` with `WHERE` predicates)
//!
//! Every candidate `V(N)` is checked by [`kumosql_prover::prove_equivalent`] and
//! [`kumosql_prover::admission`]. `ParityStatus::Equivalent` is returned only when
//! `prove_equivalent` proves `V(N) ≡ L`, admission permits it under the default
//! policy, and no unverified structural assumptions remain. Every generated fallback
//! reconciliation query and assumption-check query is validated by
//! [`kumosql_sql::validate_readonly_query`].
//!
//! The structural comparison reads through CTEs and subqueries in `FROM` when both queries then
//! read one table. `ParityStatus::Broken` needs a demonstrated difference: a counterexample
//! database, or a structural finding about queries the comparison reads completely. Before it is
//! said, the two queries are proved directly; a suspected difference that neither shows is
//! `ParityStatus::Unproven`.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_prover::admission::ProofOutcome;
use kumosql_prover::util::quote_ident;
use kumosql_prover::wildcard::{declared_table_columns, expand_select_wildcards, WildcardError};
use kumosql_prover::{
    assess_assumptions, canonicalize_query, classify_text, prove_by_congruence, prove_equivalent,
    Assumption, AssumptionCategory, AssumptionPolicy, CanonOptions, CongruenceOptions,
    EquivalenceStatus, ErrorPreservation, ProveOptions, ProverSchema, Resolution, ResolutionKind,
    UnknownReasonCode, VerdictReason,
};
use kumosql_sql::ast::*;
use kumosql_sql::printer::{data_type_to_sql, expr_to_sql, query_to_sql_compact};
use serde::{Deserialize, Serialize};

use crate::rollups::DECOMPOSABLE;
use crate::sqlutil;

const TARGET_ALIAS: &str = "__kumo_parity_target";
const FACT_ALIAS: &str = "__kumo_parity_fact";
const LEGACY_ALIAS: &str = "__kumo_parity_legacy";

/// One dimension table in a [`ParityTarget::Star`] target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StarDimension {
    pub name: String,
    pub sql: String,
    /// Pairs of `(fact_column, dimension_column)` equated by the `LEFT JOIN`.
    pub join_keys: Vec<(String, String)>,
    /// Whether the dimension join is declared many-to-one (`join_one`).
    #[serde(default)]
    pub join_one: bool,
}

/// The replacement representation `N` against which legacy SQL `L` is checked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ParityTarget {
    /// A single table, view, cube, or query.
    Single { name: String, sql: String },
    /// A fact query left-joined to zero or more dimension queries.
    Star {
        fact_name: String,
        fact_sql: String,
        #[serde(default)]
        dimensions: Vec<StarDimension>,
    },
}

/// Inputs to [`check_semantic_parity`].
#[derive(Debug, Clone)]
pub struct ParityRequest {
    pub legacy_sql: String,
    pub target: ParityTarget,
    /// Optional set of legacy output column names actually consumed downstream.
    /// Legacy columns outside this mask are recorded in `ignored_columns`.
    pub column_mask: Option<Vec<String>>,
    /// Optional schema facts passed to the prover.
    pub schema: Option<ProverSchema>,
    /// Whether to assume ties are broken identically on both sides.
    pub same_tie_breaking: bool,
    /// Prove by congruence when the query pair has a changed subtree and an identical context
    /// ([`kumosql_prover::prove_by_congruence`]); otherwise the whole-query proof is used, and
    /// [`ParityReport::congruence`] says why.
    pub congruence: bool,
    /// With `congruence`: state the shared-choice assumption
    /// ([`kumosql_prover::SHARED_CHOICE_ASSUMPTION`]) so an unchanged nondeterministic clause
    /// does not block the proof.
    pub shared_choice: bool,
    /// Which assumptions the admission decision may rely on. The default admits none.
    pub admission: AssumptionPolicy,
    /// Snapshot pin, key and numeric tolerance for `reconciliation_sql`
    /// ([`kumosql_prover::build_reconcile_sql`]). `None` keeps the default text.
    pub reconcile: Option<kumosql_prover::ReconcileOptions>,
}

/// Class of BI-expressible derivation transformation used in candidate `V(N)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DerivationKind {
    RenameOrCast,
    FilteredAtomicMeasure,
    RatioFromAdditiveParts,
    OneHot,
    RowFamilySlice,
    CoarserGrainRollup,
    ScopeFilter,
}

/// One derivation step applied when synthesizing candidate `V(N)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DerivationStep {
    pub kind: DerivationKind,
    pub column: Option<String>,
    pub source_columns: Vec<String>,
    pub expression: String,
    pub detail: String,
}

/// Typed semantic information loss detected between `L` and `N`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParityBreakKind {
    LostGrain,
    NonAdditiveMeasure,
    LostRows,
    FormulaDrift,
    MissingColumn,
}

/// One detected semantic break.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParityBreak {
    pub kind: ParityBreakKind,
    pub column: Option<String>,
    pub detail: String,
}

/// Read-only BigQuery SQL query checking a declared parity assumption.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssumptionCheck {
    pub assumption: String,
    pub sql: String,
    pub validated_readonly: bool,
}

/// Overall semantic parity verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParityStatus {
    /// `prove_equivalent` proved `V(N) ≡ L`, admission permitted it, and no extra assumptions remain.
    Equivalent,
    /// Candidate `V(N)` exists, or proof is conditional / relies on declared assumptions.
    ParityWithAssumptions,
    /// One or more typed breaks were detected, or a checked counterexample refuted parity.
    Broken,
    /// The pair differs, but only inside documented known differences (see
    /// [`crate::known_differences`]); the entry ids are in [`ParityReport::known_differences`].
    /// Never equivalent: nothing is admitted on its strength.
    KnownDifference,
    /// A difference is suspected (see [`ParityReport::breaks`]) but none is demonstrated:
    /// `reconciliation_sql` settles it.
    Unproven,
    /// Parity could neither be proven nor refuted without guessing.
    Unknown,
}

/// Output report returned by [`check_semantic_parity`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParityReport {
    pub status: ParityStatus,
    pub derivation_sql: Option<String>,
    pub derivations: Vec<DerivationStep>,
    pub masked_columns: Vec<String>,
    pub ignored_columns: Vec<String>,
    pub breaks: Vec<ParityBreak>,
    pub proof_status: Option<String>,
    pub proof_reason: Option<String>,
    pub admission_permitted: Option<bool>,
    /// The rules that admitted or refused (for example `proof.unconditional`,
    /// `admit.universal`, `data.require_check_sql`).
    #[serde(default)]
    pub admission_rules: Vec<String>,
    pub assumptions: Vec<String>,
    /// Each of `assumptions` typed: category, code, subject, text and how it stands.
    #[serde(default)]
    pub assumption_details: Vec<Assumption>,
    /// Whether the replacement and the legacy query fail on the same inputs, and why not.
    #[serde(default)]
    pub error_preservation: Option<ErrorPreservation>,
    pub reconciliation_sql: Option<String>,
    pub assumption_sql: Vec<AssumptionCheck>,
    pub unknown: Vec<String>,
    /// For `broken`: a database on which the two sides return different rows, when the prover
    /// found one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counterexample: Option<serde_json::Value>,
    /// For `unknown` and `unproven`: a typed reason, where, and what would settle it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown_reason: Option<VerdictReason>,
    /// How the congruence mode fared (present only when it was requested).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub congruence: Option<ParityCongruence>,
    /// What a known-differences file did to the verdict (present only when one was given).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_differences: Option<crate::known_differences::KnownDifferenceReport>,
    /// The legacy side as it was compared, when it was taken from a model by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left: Option<ParitySide>,
    /// The replacement side as it was compared, when it was taken from a model by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right: Option<ParitySide>,
}

/// One side of a comparison taken from a model of a project: what was compared and where it came
/// from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParitySide {
    /// The model's key in its project.
    pub model: String,
    /// The project-relative file the model is defined in (forward slashes), when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// The SQL that was compared: the model's query with `ref()` resolved to table names, and
    /// with the `inlined` models folded in as `WITH` tables.
    pub sql: String,
    /// The git revision the side was read from, when it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// The intermediate models folded into `sql`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inlined: Vec<String>,
}

/// One subtree a congruence proof compared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParitySubtree {
    pub path: String,
    pub kind: String,
    pub changed: Vec<String>,
    pub status: String,
    pub proof_method: Option<String>,
    pub assumptions: Vec<String>,
    pub reason: String,
}

/// An unstable clause both queries share, reported as a data-quality finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParityUnstableClause {
    pub location: String,
    pub function: String,
    pub clause: String,
    /// Output columns whose values can change from run to run.
    pub columns: Vec<String>,
    /// A deterministic tiebreak.
    pub suggestion: String,
}

/// The congruence section of a [`ParityReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParityCongruence {
    /// The proof was reached by congruence (method `proven by congruence`).
    pub applied: bool,
    /// Why the whole-query proof was used instead.
    pub fallback_reason: Option<String>,
    pub subtrees: Vec<ParitySubtree>,
    pub shared_nondeterminism: Vec<ParityUnstableClause>,
}

impl ParityCongruence {
    fn of(result: &kumosql_prover::CongruenceResult) -> Self {
        ParityCongruence {
            applied: result.congruence,
            fallback_reason: result.fallback_reason.clone(),
            subtrees: result
                .subtrees
                .iter()
                .map(|s| ParitySubtree {
                    path: s.path.clone(),
                    kind: serde_json::to_value(s.kind)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_string))
                        .unwrap_or_default(),
                    changed: s.changed.clone(),
                    status: s.status.clone(),
                    proof_method: s.proof_method.clone(),
                    assumptions: s.assumptions.clone(),
                    reason: s.reason.clone(),
                })
                .collect(),
            shared_nondeterminism: result
                .shared_nondeterminism
                .iter()
                .map(|f| ParityUnstableClause {
                    location: f.location.clone(),
                    function: f.function.clone(),
                    clause: f.clause.clone(),
                    columns: f.columns.clone(),
                    suggestion: f.suggestion.clone(),
                })
                .collect(),
        }
    }
}

/// The reason a derivation could not be synthesized or proved: the parity rules, not the prover,
/// are what lacks the rule.
fn synthesis_reason(detail: &str) -> VerdictReason {
    let mut reason = VerdictReason::from_text(detail, "semantic parity");
    if reason.code == UnknownReasonCode::MissingRule {
        reason.resolution.rule_family = Some("semantic parity derivation synthesis".into());
        reason.resolution.detail =
            "no parity rule derives the replacement model's columns from the legacy model's columns here"
                .into();
    }
    reason
}

/// An input the parity analysis cannot model, with the typed reason it is reported under. The
/// text and the reason name tables and columns at most; they never echo SQL.
#[derive(Debug, Clone)]
struct Unmodeled {
    text: String,
    reason: Box<VerdictReason>,
}

impl Unmodeled {
    fn new(text: impl Into<String>, reason: VerdictReason) -> Self {
        Unmodeled {
            text: text.into(),
            reason: Box::new(reason),
        }
    }

    /// A construct the analysis does not model (`unsupported_syntax`).
    fn unsupported(scope: &str, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        Unmodeled::new(
            detail.clone(),
            VerdictReason::unsupported_syntax(scope, detail),
        )
    }

    /// An input that cannot be compared as given (`invalid_request`).
    fn invalid(scope: &str, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        Unmodeled::new(
            detail.clone(),
            VerdictReason::invalid_request(scope, detail),
        )
    }

    /// A unit that is not one query, or is another kind of statement (`statement_mismatch`).
    fn mismatch(scope: &str, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        Unmodeled::new(
            detail.clone(),
            VerdictReason::statement_mismatch(scope, detail),
        )
    }

    /// SQL that does not parse (`parse_error`); `message` is the parser's own.
    fn parse_error(message: &str) -> Self {
        Unmodeled::new(
            format!("parse error: {message}"),
            VerdictReason::new(
                UnknownReasonCode::ParseError,
                "query",
                Resolution {
                    kind: ResolutionKind::ReviseInput,
                    detail: "fix the SQL so it parses as GoogleSQL".into(),
                    rule_family: None,
                },
            ),
        )
    }

    /// Say which input this is about (`legacy SQL`, `replacement target`).
    fn within(mut self, side: &str) -> Self {
        self.text = format!("{side}: {}", self.text);
        self.reason = Box::new(self.reason.within(side));
        self
    }
}

/// The reason no derivation query could be built, from the first note recorded: a bad column
/// mask is an invalid request; anything else lacks a parity rule.
fn unsynthesized_reason(first_note: Option<&String>) -> VerdictReason {
    match first_note {
        Some(note) if note.starts_with("column_mask column") => VerdictReason::invalid_request(
            "column mask",
            "name only columns that the legacy query outputs",
        ),
        Some(note) => synthesis_reason(note),
        None => synthesis_reason("could not synthesize a derivation query over the replacement"),
    }
}

impl ParityReport {
    fn unknown_with(problem: Unmodeled) -> Self {
        let mut report = ParityReport::unknown_only(problem.text);
        report.unknown_reason = Some(*problem.reason);
        report
    }

    fn unknown_only(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        ParityReport {
            status: ParityStatus::Unknown,
            derivation_sql: None,
            derivations: Vec::new(),
            masked_columns: Vec::new(),
            ignored_columns: Vec::new(),
            breaks: Vec::new(),
            proof_status: None,
            proof_reason: None,
            admission_permitted: None,
            admission_rules: Vec::new(),
            assumptions: Vec::new(),
            assumption_details: Vec::new(),
            error_preservation: None,
            reconciliation_sql: None,
            assumption_sql: Vec::new(),
            unknown_reason: Some(synthesis_reason(&reason)),
            unknown: vec![reason],
            counterexample: None,
            congruence: None,
            known_differences: None,
            left: None,
            right: None,
        }
    }
}

// ================================================================================ internal model

const NON_ADDITIVE_AGGREGATES: &[&str] = &[
    "MEDIAN",
    "PERCENTILE_CONT",
    "PERCENTILE_DISC",
    "APPROX_QUANTILES",
    "APPROX_COUNT_DISTINCT",
    "STDDEV",
    "STDDEV_POP",
    "STDDEV_SAMP",
    "VARIANCE",
    "VAR_POP",
    "VAR_SAMP",
    "CORR",
    "COVAR_POP",
    "COVAR_SAMP",
    "STRING_AGG",
    "ARRAY_AGG",
    "ARRAY_CONCAT_AGG",
    "ANY_VALUE",
    "MIN_BY",
    "MAX_BY",
];

#[derive(Debug, Clone)]
struct LegacyCol {
    name: String,
    norm_expr: Expr,
}

#[derive(Debug, Clone)]
struct AggInfo {
    func: String,
    distinct: bool,
    arg: Option<Expr>,
    filter: Option<Expr>,
    else_expr: Option<Expr>,
}

#[derive(Debug, Clone)]
struct OneHotDef {
    /// Normalized source categorical expression (e.g. `channel`).
    source_expr: Expr,
    source_key: String,
    /// Literal value matched by the indicator (e.g. `'web'`).
    literal: Expr,
    /// True for boolean indicator (`channel = 'web'`), false for numeric (`1` / `0`).
    is_bool: bool,
}

#[derive(Debug, Clone)]
struct PivotDef {
    discriminator_expr: Expr,
    literal_key: String,
    func: String,
    measure_expr: Option<Expr>,
}

#[derive(Debug, Clone)]
struct TargetCol {
    /// Output column name on effective target `N` (lowercased).
    name: String,
    /// Normalized underlying expression inside the target query.
    norm_expr: Expr,
    norm_key: String,
    agg: Option<AggInfo>,
    is_group_key: bool,
    is_one_hot: Option<OneHotDef>,
    pivot: Option<PivotDef>,
    /// Underlying base table name (lowercased short name), when single-table source is known.
    source_table: Option<String>,
    /// Original unqualified column name in its source query.
    source_col: String,
}

#[derive(Debug, Clone)]
struct TargetModel {
    display_from: String,
    inlined_from: String,
    inlined_target_sql: String,
    cols: Vec<TargetCol>,
    is_aggregated: bool,
    group_key_strs: BTreeSet<String>,
    where_conjuncts: Vec<Expr>,
    /// Columns grouped by `is_one_hot.source_key`.
    one_hot_groups: BTreeMap<String, Vec<usize>>,
    /// Pending `join_one` assumptions for star dimensions.
    join_one_dims: Vec<(usize, String, Vec<String>, AssumptionCheck)>,
}

impl TargetModel {
    fn col_by_key(&self, key: &str) -> Option<&TargetCol> {
        if let Some(found) = self.cols.iter().find(|c| c.norm_key == key) {
            return Some(found);
        }
        // Match `table.col` (from multi-table legacy queries) against `(source_table, norm_key)`.
        if let Some((tbl, col)) = key.split_once('.') {
            if let Some(found) = self
                .cols
                .iter()
                .find(|c| c.source_table.as_deref() == Some(tbl) && c.norm_key == col)
            {
                return Some(found);
            }
        }
        None
    }

    fn col_by_name(&self, name: &str) -> Option<&TargetCol> {
        self.cols.iter().find(|c| c.name == name)
    }

    fn raw_col_for_key(&self, key: &str) -> Option<&TargetCol> {
        self.cols
            .iter()
            .find(|c| c.norm_key == key && c.agg.is_none())
    }

    fn agg_col_for(&self, func: &str, distinct: bool, arg_key: Option<&str>) -> Option<&TargetCol> {
        self.cols.iter().find(|c| {
            let Some(a) = &c.agg else {
                return false;
            };
            if a.func != func || a.distinct != distinct || a.filter.is_some() {
                return false;
            }
            match (&a.arg, arg_key) {
                (None, None) => true,
                (Some(e), Some(k)) => expr_key(e) == k,
                _ => false,
            }
        })
    }

    fn filtered_agg_col(
        &self,
        func: &str,
        pred_key: &str,
        arg_key: Option<&str>,
    ) -> Option<&TargetCol> {
        self.cols.iter().find(|c| {
            let Some(a) = &c.agg else {
                return false;
            };
            if a.func != func || a.distinct {
                return false;
            }
            let Some(f) = &a.filter else {
                return false;
            };
            if expr_key(f) != pred_key {
                return false;
            }
            match (&a.arg, arg_key) {
                (None, None) => true,
                (Some(e), Some(k)) => expr_key(e) == k,
                _ => false,
            }
        })
    }
}

struct SynthCtx<'a> {
    target: &'a TargetModel,
    same_grain: bool,
    /// Map of discriminator literal equality (when `L` filters `WHERE disc = lit` and `N` pivoted).
    active_pivot_filter: Option<(String, String)>,
    derivations: Vec<DerivationStep>,
    breaks: Vec<ParityBreak>,
    assumptions: Vec<String>,
    assumption_sql: Vec<AssumptionCheck>,
    unknown: Vec<String>,
    used_onehot_assumptions: BTreeSet<String>,
    /// Reconstructed one-hot categorical domains `(source_col, allowed_literals)` for
    /// checking whether a prover counterexample merely violates the exhaustiveness assumption.
    used_onehot_domains: Vec<(String, Vec<Expr>)>,
}

impl<'a> SynthCtx<'a> {
    fn record_derivation(
        &mut self,
        kind: DerivationKind,
        column: Option<String>,
        source_columns: Vec<String>,
        expression: String,
        detail: impl Into<String>,
    ) {
        let mut src = source_columns;
        src.sort();
        src.dedup();
        self.derivations.push(DerivationStep {
            kind,
            column,
            source_columns: src,
            expression,
            detail: detail.into(),
        });
    }

    fn record_break(
        &mut self,
        kind: ParityBreakKind,
        column: Option<String>,
        detail: impl Into<String>,
    ) {
        let detail = detail.into();
        if !self
            .breaks
            .iter()
            .any(|b| b.kind == kind && b.column == column && b.detail == detail)
        {
            self.breaks.push(ParityBreak {
                kind,
                column,
                detail,
            });
        }
    }

    fn add_assumption(&mut self, text: impl Into<String>) {
        let text = text.into();
        if !self.assumptions.contains(&text) {
            self.assumptions.push(text);
        }
    }

    fn add_assumption_check(&mut self, check: AssumptionCheck) {
        if !self
            .assumption_sql
            .iter()
            .any(|existing| existing.assumption == check.assumption && existing.sql == check.sql)
        {
            self.assumption_sql.push(check);
        }
    }
}

/// Type every assumption text of a report: the proof's own classification when it has one, the
/// parity analysis's notes by their shape, the prover's classification otherwise.
fn parity_details(texts: &[String], assessed: &[Assumption]) -> Vec<Assumption> {
    let mut out: Vec<Assumption> = Vec::new();
    for text in texts {
        let item = if let Some(found) = assessed.iter().find(|a| a.text == *text) {
            found.clone()
        } else if let Some(rest) = text.strip_prefix("join_one dimension '") {
            let name = rest.split('\'').next().unwrap_or_default().to_string();
            Assumption::declared(
                AssumptionCategory::Data,
                "join_one_unique",
                Some(name),
                text,
            )
        } else if text.starts_with("pivoted slice for ") {
            Assumption::declared(AssumptionCategory::Data, "pivot_non_null", None, text)
        } else if text.starts_with("one-hot indicator columns") {
            Assumption::declared(AssumptionCategory::Data, "one_hot_exclusive", None, text)
        } else if text.starts_with("candidate derivation was synthesized") {
            Assumption::declared(
                AssumptionCategory::User,
                "unverified_derivation",
                None,
                text,
            )
        } else {
            classify_text(text)
        };
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

// ================================================================================ public entrypoint

/// Check whether legacy query `request.legacy_sql` can be faithfully reconstructed from
/// `request.target` using a BI-expressible derivation query `V(N)`.
pub fn check_semantic_parity(request: &ParityRequest) -> ParityReport {
    let mut report = compare_parity(request);
    // An undecided pair of queries still gets the query that would settle it.
    let invalid = report
        .unknown_reason
        .as_ref()
        .is_some_and(|r| r.code == UnknownReasonCode::InvalidRequest);
    if report.status == ParityStatus::Unknown && !invalid && report.reconciliation_sql.is_none() {
        let sides = match &request.target {
            ParityTarget::Single { sql, .. } => (parse_single_query(&request.legacy_sql).is_ok()
                && parse_single_query(sql).is_ok())
            .then(|| {
                (
                    trim_sql(&request.legacy_sql).to_string(),
                    trim_sql(sql).to_string(),
                )
            }),
            ParityTarget::Star {
                fact_sql,
                dimensions,
                ..
            } => star_sides(request, fact_sql, dimensions, &mut report.unknown),
        };
        if let Some((legacy, replacement)) = sides {
            report.reconciliation_sql = build_reconciliation_sql(
                &legacy,
                &replacement,
                &[],
                &[],
                request.reconcile.as_ref(),
                &mut report.unknown,
            );
        }
    }
    report
}

/// The legacy query and the star joined on its declared keys, each on the legacy output columns the
/// star has, for a star the comparison could not read. `None` when a query does not parse, its
/// output columns are not named, or none is shared.
fn star_sides(
    request: &ParityRequest,
    fact_sql: &str,
    dimensions: &[StarDimension],
    unknown: &mut Vec<String>,
) -> Option<(String, String)> {
    let read = |sql: &str| {
        let (query, text) = parse_and_expand(sql, request.schema.as_ref()).ok()?;
        Some((query.output_names()?, text))
    };
    let (wanted, legacy) = read(&request.legacy_sql)?;
    let (fact_names, fact) = read(fact_sql)?;
    let mut from = format!("({fact}) AS {FACT_ALIAS}");
    let mut tables = vec![(FACT_ALIAS.to_string(), fact_names)];
    for (i, dim) in dimensions.iter().enumerate() {
        let (names, sql) = read(&dim.sql)?;
        let alias = format!("__kumo_dim_{i}");
        let on: Vec<String> = dim
            .join_keys
            .iter()
            .map(|(f, d)| {
                format!(
                    "{FACT_ALIAS}.{} = {alias}.{}",
                    quote_ident(f),
                    quote_ident(d)
                )
            })
            .collect();
        if on.is_empty() {
            return None;
        }
        from.push_str(&format!(
            " LEFT JOIN ({sql}) AS {alias} ON {}",
            on.join(" AND ")
        ));
        tables.push((alias, names));
    }
    let (mut left, mut right, mut absent) = (Vec::new(), Vec::new(), Vec::new());
    for name in &wanted {
        let owner = tables
            .iter()
            .find(|(_, names)| names.iter().any(|n| n.eq_ignore_ascii_case(name)));
        match owner {
            Some((alias, _)) => {
                left.push(quote_ident(name));
                right.push(format!("{alias}.{0} AS {0}", quote_ident(name)));
            }
            None => absent.push(name.as_str()),
        }
    }
    if left.is_empty() {
        return None;
    }
    let mut note = "reconciliation SQL compares the legacy rows with the star's rows as they are; where the legacy query is coarser, aggregate the star side first".to_string();
    if !absent.is_empty() {
        note.push_str(&format!("; not compared: {}", absent.join(", ")));
    }
    unknown.push(note);
    Some((
        format!(
            "SELECT {} FROM ({legacy}) AS {LEGACY_ALIAS}",
            left.join(", ")
        ),
        format!("SELECT {} FROM {from}", right.join(", ")),
    ))
}

fn compare_parity(request: &ParityRequest) -> ParityReport {
    // Wildcards are expanded to explicit column lists first, so everything below (the column
    // mask, the synthesis, the proof and the reconciliation SQL) sees named columns only.
    let (legacy_query, legacy_text) =
        match parse_and_expand(&request.legacy_sql, request.schema.as_ref()) {
            Ok(parsed) => parsed,
            Err(problem) => return ParityReport::unknown_with(problem.within("legacy SQL")),
        };
    let legacy_trimmed = legacy_text.as_str();

    // A single-query replacement that is the legacy query itself needs no derivation: decide it
    // before the projection, the mask and the synthesis are built. The replacement is parsed once;
    // a parse failure is left for `build_target_model`, which reports it as before.
    let parsed_single = match &request.target {
        ParityTarget::Single { sql, .. } => parse_and_expand(sql, request.schema.as_ref()).ok(),
        ParityTarget::Star { .. } => None,
    };
    if let (ParityTarget::Single { name, .. }, Some((target_query, target_text))) =
        (&request.target, &parsed_single)
    {
        if let Some(report) = identical_report(
            request,
            name,
            (&legacy_query, legacy_trimmed),
            (target_query, target_text),
        ) {
            return report;
        }
    }

    // The structural analysis may read a flattened form of the queries; the proofs and the
    // generated SQL use them as written.
    let flat = flattened_pair(&legacy_query, parsed_single.as_ref().map(|(q, _)| q));
    let (legacy_view, parsed_single) = match flat {
        Some((legacy, target)) => (
            legacy,
            parsed_single.map(|(q, text)| (target.unwrap_or(q), text)),
        ),
        None => (legacy_query.clone(), parsed_single),
    };
    let target_shape = TargetShape::of(&request.target, parsed_single.as_ref().map(|(q, _)| q));

    let target_model =
        match build_target_model(&request.target, request.schema.as_ref(), parsed_single) {
            Ok(t) => t,
            Err(problem) => {
                return ParityReport::unknown_with(problem.within("replacement target"))
            }
        };

    let legacy_select = match outer_select(&legacy_view) {
        Some(s) => s,
        None => {
            return ParityReport::unknown_with(
                Unmodeled::unsupported(
                    "legacy SQL",
                    "legacy SQL uses a set operation or pipe shape not directly decomposed; compare each branch as its own query",
                )
                .within("legacy SQL"),
            )
        }
    };

    if legacy_select.qualify.is_some() || legacy_view.limit.is_some() {
        return ParityReport::unknown_with(Unmodeled::unsupported(
            "legacy SQL: QUALIFY or LIMIT",
            "legacy SQL uses QUALIFY or LIMIT; parity synthesis requires an unclipped SELECT",
        ));
    }

    let legacy_single_alias = single_table_alias(legacy_select);
    let legacy_aliases = table_alias_map(legacy_select);
    let legacy_cols = match extract_legacy_columns(
        legacy_select,
        legacy_single_alias.as_deref(),
        &legacy_aliases,
    ) {
        Ok(cols) => cols,
        Err(problem) => return ParityReport::unknown_with(problem.within("legacy SQL")),
    };

    // Apply column mask.
    let (required_cols, masked_columns, ignored_columns, mask_unknown) =
        apply_column_mask(&legacy_cols, request.column_mask.as_deref());

    if required_cols.is_empty() {
        let mut report = ParityReport::unknown_with(Unmodeled::invalid(
            "column mask",
            "column_mask selected no legacy output columns; name at least one column the legacy query outputs",
        ));
        report.ignored_columns = ignored_columns;
        report.unknown.extend(mask_unknown);
        return report;
    }

    // Build masked legacy SQL for proving and reconciliation.
    let projected_legacy_sql = build_projected_legacy_sql(
        &legacy_query,
        legacy_trimmed,
        &required_cols,
        &ignored_columns,
    );

    let legacy_has_agg =
        legacy_select.group_by.is_some() || legacy_cols.iter().any(|c| contains_agg(&c.norm_expr));
    let legacy_group_keys = extract_group_keys(
        legacy_select,
        &legacy_cols,
        legacy_single_alias.as_deref(),
        &legacy_aliases,
    );
    let legacy_group_key_strs: BTreeSet<String> = legacy_group_keys.iter().map(expr_key).collect();

    let legacy_where: Vec<Expr> = legacy_select
        .where_clause
        .as_ref()
        .map(|w| {
            w.split_conjuncts()
                .into_iter()
                .map(|e| {
                    normalize_expr_with_aliases(e, legacy_single_alias.as_deref(), &legacy_aliases)
                })
                .collect()
        })
        .unwrap_or_default();

    let comparison = Comparison {
        projected_legacy_sql,
        required: required_cols.iter().map(|c| c.name.clone()).collect(),
        masked_columns,
        ignored_columns,
        mask_notes: mask_unknown.clone(),
        legacy_group_keys,
        legacy_cols: required_cols.clone(),
        legacy_shape: Shape::of(&legacy_view),
        target_shape,
    };

    let same_grain = (legacy_has_agg == target_model.is_aggregated && !target_model.is_aggregated)
        || (legacy_has_agg
            && target_model.is_aggregated
            && legacy_group_key_strs == target_model.group_key_strs);

    let mut ctx = SynthCtx {
        target: &target_model,
        same_grain,
        active_pivot_filter: None,
        derivations: Vec::new(),
        breaks: Vec::new(),
        assumptions: Vec::new(),
        assumption_sql: Vec::new(),
        unknown: mask_unknown,
        used_onehot_assumptions: BTreeSet::new(),
        used_onehot_domains: Vec::new(),
    };

    // Always emit uniqueness assumption-check SQL for every join_one dimension in a Star target.
    for (_idx, _name, _keys, check) in &target_model.join_one_dims {
        ctx.add_assumption_check(check.clone());
    }

    // Check target row scope vs legacy row scope and collect residual WHERE filters.
    let residual_filters = reconcile_filters(&mut ctx, &legacy_where, &required_cols);

    // Check grain compatibility when target is aggregated.
    if target_model.is_aggregated && !legacy_has_agg {
        ctx.record_break(
            ParityBreakKind::LostGrain,
            None,
            "replacement aggregates rows while legacy query returns row-level output",
        );
    }

    // Synthesize GROUP BY expressions if legacy query aggregates.
    let mut group_by_exprs: Vec<String> = Vec::new();
    let needs_group_by = legacy_has_agg
        && !comparison.legacy_group_keys.is_empty()
        && (!target_model.is_aggregated
            || target_model.group_key_strs != legacy_group_key_strs
            || !same_grain);

    let mut synthesized_group_keys: BTreeMap<String, String> = BTreeMap::new();
    if legacy_has_agg && !comparison.legacy_group_keys.is_empty() {
        for gk in &comparison.legacy_group_keys {
            let key_str = expr_key(gk);
            match synthesize_expr(&mut ctx, gk, None, false, false) {
                Some((expr_sql, _sources, _kinds)) => {
                    synthesized_group_keys.insert(key_str, expr_sql.clone());
                    group_by_exprs.push(expr_sql);
                }
                None => {
                    if target_model.is_aggregated {
                        ctx.record_break(
                            ParityBreakKind::LostGrain,
                            gk.implicit_name().map(|s| s.to_lowercase()),
                            format!(
                                "legacy GROUP BY key '{}' cannot be reconstructed from replacement columns",
                                expr_to_sql(gk)
                            ),
                        );
                    }
                }
            }
        }
    }

    // Synthesize each required legacy column.
    let mut select_items: Vec<String> = Vec::new();
    let mut all_synthesized = true;
    let mut used_agg_in_v = false;
    for col in &required_cols {
        let col_key = expr_key(&col.norm_expr);
        // Reuse synthesized group key expression directly when column is a group key.
        if let Some(gk_sql) = synthesized_group_keys.get(&col_key) {
            if let Some(tc) = target_model.col_by_key(&col_key) {
                let step_kind = if !same_grain && target_model.is_aggregated {
                    DerivationKind::CoarserGrainRollup
                } else {
                    DerivationKind::RenameOrCast
                };
                ctx.record_derivation(
                    step_kind,
                    Some(col.name.clone()),
                    vec![tc.name.clone()],
                    gk_sql.clone(),
                    if tc.name == col.name {
                        format!("preserved group key '{}'", col.name)
                    } else {
                        format!("renamed group key '{}' -> '{}'", tc.name, col.name)
                    },
                );
            }
            select_items.push(format_select_item(gk_sql, &col.name));
            continue;
        }

        let is_global_agg = legacy_has_agg && comparison.legacy_group_keys.is_empty();
        match synthesize_expr(
            &mut ctx,
            &col.norm_expr,
            Some(&col.name),
            true,
            is_global_agg,
        ) {
            Some((expr_sql, sources, kinds)) => {
                if expr_contains_agg_text(&expr_sql) {
                    used_agg_in_v = true;
                }
                for kind in kinds {
                    ctx.record_derivation(
                        kind,
                        Some(col.name.clone()),
                        sources.clone(),
                        expr_sql.clone(),
                        derivation_detail(kind, &col.name, &sources),
                    );
                }
                select_items.push(format_select_item(&expr_sql, &col.name));
            }
            None => {
                all_synthesized = false;
                classify_missing_column(&mut ctx, col);
            }
        }
    }

    // If a Star target joins any join_one dimension, record the uniqueness assumption.
    for (_idx, name, keys, _check) in &target_model.join_one_dims {
        ctx.add_assumption(format!(
            "join_one dimension '{name}' is unique on ({})",
            keys.join(", ")
        ));
    }

    // Deduplicate group_by_exprs while preserving order.
    let mut dedup_group_by = Vec::new();
    for g in group_by_exprs {
        if !dedup_group_by.contains(&g) {
            dedup_group_by.push(g);
        }
    }
    let emit_group_by = needs_group_by || (used_agg_in_v && !dedup_group_by.is_empty());

    // Build candidate derivation SQL V(N) (both display form and inlined form for proving).
    let (derivation_sql, inlined_v) = if all_synthesized && !select_items.is_empty() {
        let proj = select_items.join(", ");
        let where_sql = if residual_filters.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", residual_filters.join(" AND "))
        };
        let group_sql = if emit_group_by && !dedup_group_by.is_empty() {
            format!(" GROUP BY {}", dedup_group_by.join(", "))
        } else {
            String::new()
        };
        let having_sql = match &legacy_select.having {
            Some(having) => {
                let norm_h = normalize_expr_with_aliases(
                    having,
                    legacy_single_alias.as_deref(),
                    &legacy_aliases,
                );
                match synthesize_expr(
                    &mut ctx,
                    &norm_h,
                    None,
                    true,
                    comparison.legacy_group_keys.is_empty(),
                ) {
                    Some((h_sql, _, _)) => format!(" HAVING {h_sql}"),
                    None => {
                        ctx.record_break(
                            ParityBreakKind::FormulaDrift,
                            None,
                            format!(
                                "legacy HAVING predicate '{}' cannot be expressed over replacement",
                                expr_to_sql(&norm_h)
                            ),
                        );
                        String::new()
                    }
                }
            }
            None => String::new(),
        };
        let distinct_kw = if legacy_select.distinct {
            "DISTINCT "
        } else {
            ""
        };
        let display = format!(
            "SELECT {distinct_kw}{proj} FROM {}{where_sql}{group_sql}{having_sql}",
            target_model.display_from
        );
        let inlined = format!(
            "SELECT {distinct_kw}{proj} FROM {}{where_sql}{group_sql}{having_sql}",
            target_model.inlined_from
        );
        (Some(display), Some(inlined))
    } else {
        (None, None)
    };

    // Hard breaks detected during synthesis: broken, when a difference is demonstrated.
    if !ctx.breaks.is_empty() {
        let recon_sql = inlined_v.as_deref().and_then(|v| {
            build_reconciliation_sql(
                &comparison.projected_legacy_sql,
                v,
                &comparison.masked_columns,
                &comparison.legacy_group_keys,
                request.reconcile.as_ref(),
                &mut ctx.unknown,
            )
        });
        let report = ParityReport {
            status: ParityStatus::Broken,
            derivation_sql,
            derivations: ctx.derivations,
            masked_columns: comparison.masked_columns.clone(),
            ignored_columns: comparison.ignored_columns.clone(),
            breaks: ctx.breaks,
            proof_status: None,
            proof_reason: None,
            admission_permitted: Some(false),
            admission_rules: vec!["check.refused".to_string()],
            assumption_details: parity_details(&ctx.assumptions, &[]),
            error_preservation: None,
            assumptions: ctx.assumptions,
            reconciliation_sql: recon_sql,
            assumption_sql: ctx.assumption_sql,
            unknown_reason: None,
            unknown: ctx.unknown,
            counterexample: None,
            congruence: None,
            known_differences: None,
            left: None,
            right: None,
        };
        return demonstrate(request, &comparison, &target_model, report);
    }

    let Some(inlined_v_sql) = inlined_v else {
        return ParityReport {
            status: ParityStatus::Unknown,
            derivation_sql: None,
            derivations: ctx.derivations,
            masked_columns: comparison.masked_columns,
            ignored_columns: comparison.ignored_columns,
            breaks: ctx.breaks,
            proof_status: None,
            proof_reason: None,
            admission_permitted: None,
            admission_rules: Vec::new(),
            assumption_details: parity_details(&ctx.assumptions, &[]),
            error_preservation: None,
            assumptions: ctx.assumptions,
            reconciliation_sql: None,
            assumption_sql: ctx.assumption_sql,
            unknown_reason: Some(unsynthesized_reason(ctx.unknown.first())),
            unknown: if ctx.unknown.is_empty() {
                vec!["could not synthesize a derivation query over the replacement".into()]
            } else {
                ctx.unknown
            },
            counterexample: None,
            congruence: None,
            known_differences: None,
            left: None,
            right: None,
        };
    };

    let report = prove_candidate(request, &comparison, ctx, derivation_sql, inlined_v_sql);
    demonstrate(request, &comparison, &target_model, report)
}

/// Prove the candidate `V(N)` against the projected legacy query and report the verdict.
fn prove_candidate(
    request: &ParityRequest,
    comparison: &Comparison,
    mut ctx: SynthCtx<'_>,
    derivation_sql: Option<String>,
    inlined_v_sql: String,
) -> ParityReport {
    let projected_legacy_sql = &comparison.projected_legacy_sql;
    // Run formal equivalence prover on V(N) vs projected L.
    // every prover option is listed: a new one does not compile until it is placed
    let ProveOptions {
        ignore_row_order: _,
        compare_names: _,
        schema: _,
        counterexamples,
        conditional,
        search,
        oracle,
        oracle_seeds,
        extended_syntax,
        timeout,
        same_tie_breaking: _,
    } = ProveOptions::default();
    let prove_options = ProveOptions {
        ignore_row_order: true,
        compare_names: true,
        schema: request.schema.clone(),
        counterexamples,
        conditional,
        search,
        oracle,
        oracle_seeds,
        extended_syntax,
        timeout,
        same_tie_breaking: request.same_tie_breaking,
    };
    // Congruence mode proves a changed subtree and an identical context; when it does not apply
    // its result is the whole-query proof, so the proof below is made once either way.
    let (eq_result, congruence) = if request.congruence {
        let c = prove_by_congruence(
            &inlined_v_sql,
            projected_legacy_sql,
            &CongruenceOptions::new(prove_options.clone())
                .with_shared_choice(request.shared_choice),
        );
        let report = ParityCongruence::of(&c);
        (c.result, Some(report))
    } else {
        (
            prove_equivalent(&inlined_v_sql, projected_legacy_sql, &prove_options),
            None,
        )
    };
    let report = assess_assumptions(
        &inlined_v_sql,
        projected_legacy_sql,
        &eq_result,
        &prove_options,
    );
    let assessment = &report.assessment;
    let decision = report.decide(&request.admission);
    let admission = decision.admission.clone();

    let proof_status = Some(
        match assessment.outcome {
            ProofOutcome::Unconditional | ProofOutcome::Scoped | ProofOutcome::Conditional => {
                "proven"
            }
            ProofOutcome::WitnessedDifference => "not_equivalent",
            ProofOutcome::Unresolved => match eq_result.status {
                EquivalenceStatus::NotEquivalent => "not_equivalent",
                _ => "unknown",
            },
        }
        .to_string(),
    );
    let proof_reason = Some(eq_result.reason.clone());
    let admission_permitted = Some(admission.permitted);

    // Collect prover assumptions and conditional check SQL. A runtime-error caveat that the
    // error-preservation analysis proved moot is not an assumption of this report.
    let caveat_dropped = report.error_caveat_dropped();
    for a in &eq_result.assumptions {
        if caveat_dropped && a == kumosql_prover::canonical::ERRORS_ASSUMPTION {
            continue;
        }
        ctx.add_assumption(a.clone());
    }
    for cond in &eq_result.conditions {
        ctx.add_assumption(cond.text.clone());
        let validated = kumosql_sql::validate_readonly_query(&cond.check_sql).is_ok();
        if validated {
            ctx.add_assumption_check(AssumptionCheck {
                assumption: cond.text.clone(),
                sql: cond.check_sql.clone(),
                validated_readonly: true,
            });
        } else {
            ctx.unknown.push(format!(
                "condition check SQL for '{}' failed read-only validation",
                cond.text
            ));
        }
    }

    let has_structural_assumptions = !ctx.used_onehot_assumptions.is_empty()
        || !ctx.target.join_one_dims.is_empty()
        || ctx
            .assumptions
            .iter()
            .any(|a| !eq_result.assumptions.contains(a));

    let has_recognized_derivation = ctx.derivations.iter().any(|d| {
        matches!(
            d.kind,
            DerivationKind::CoarserGrainRollup
                | DerivationKind::FilteredAtomicMeasure
                | DerivationKind::RatioFromAdditiveParts
                | DerivationKind::RowFamilySlice
                | DerivationKind::ScopeFilter
                | DerivationKind::OneHot
        )
    });

    let one_hot_cx_violated = eq_result
        .counterexample
        .as_ref()
        .is_some_and(|cx| counterexample_violates_one_hot(cx, &ctx.used_onehot_domains));

    let pivot_cx_null_only = ctx.active_pivot_filter.is_some()
        && eq_result
            .counterexample
            .as_ref()
            .is_some_and(pivot_cx_only_null_group_diff);

    let status = match assessment.outcome {
        ProofOutcome::Unconditional | ProofOutcome::Scoped | ProofOutcome::Conditional
            if admission.permitted && !has_structural_assumptions && ctx.breaks.is_empty() =>
        {
            ParityStatus::Equivalent
        }
        ProofOutcome::Unconditional | ProofOutcome::Scoped | ProofOutcome::Conditional => {
            ParityStatus::ParityWithAssumptions
        }
        ProofOutcome::WitnessedDifference if one_hot_cx_violated || pivot_cx_null_only => {
            ParityStatus::ParityWithAssumptions
        }
        ProofOutcome::WitnessedDifference => {
            ctx.record_break(
                ParityBreakKind::FormulaDrift,
                None,
                format!("prover refuted candidate derivation: {}", eq_result.reason),
            );
            ParityStatus::Broken
        }
        ProofOutcome::Unresolved if eq_result.status == EquivalenceStatus::NotEquivalent => {
            if one_hot_cx_violated || pivot_cx_null_only {
                ParityStatus::ParityWithAssumptions
            } else {
                ctx.record_break(
                    ParityBreakKind::FormulaDrift,
                    None,
                    format!("prover refuted candidate derivation: {}", eq_result.reason),
                );
                ParityStatus::Broken
            }
        }
        ProofOutcome::Unresolved => {
            if !eq_result.conditions.is_empty() || has_structural_assumptions {
                ParityStatus::ParityWithAssumptions
            } else if has_recognized_derivation {
                ctx.add_assumption(
                    "candidate derivation was synthesized from structural parity rules but was not formally proved by the static prover; verify with reconciliation_sql",
                );
                ParityStatus::ParityWithAssumptions
            } else {
                ctx.unknown
                    .push(format!("prover inconclusive: {}", eq_result.reason));
                ParityStatus::Unknown
            }
        }
    };

    let reconciliation_sql = if status != ParityStatus::Equivalent {
        build_reconciliation_sql(
            projected_legacy_sql,
            &inlined_v_sql,
            &comparison.masked_columns,
            &comparison.legacy_group_keys,
            request.reconcile.as_ref(),
            &mut ctx.unknown,
        )
    } else {
        None
    };

    ParityReport {
        status,
        derivation_sql,
        derivations: ctx.derivations,
        masked_columns: comparison.masked_columns.clone(),
        ignored_columns: comparison.ignored_columns.clone(),
        breaks: ctx.breaks,
        proof_status,
        proof_reason,
        admission_permitted,
        admission_rules: decision.rules,
        assumption_details: parity_details(&ctx.assumptions, &report.assumptions()),
        error_preservation: Some(report.error_preservation.clone()),
        assumptions: ctx.assumptions,
        reconciliation_sql,
        assumption_sql: ctx.assumption_sql,
        unknown_reason: (status == ParityStatus::Unknown)
            .then(|| eq_result.unknown_reason.clone())
            .flatten()
            .or_else(|| {
                (status == ParityStatus::Unknown)
                    .then(|| VerdictReason::from_text(&eq_result.reason, "semantic parity"))
            }),
        unknown: ctx.unknown,
        counterexample: eq_result
            .counterexample
            .as_ref()
            .filter(|_| status == ParityStatus::Broken)
            .and_then(|cx| serde_json::to_value(cx).ok()),
        congruence,
        known_differences: None,
        left: None,
        right: None,
    }
}

// ================================================================================ demonstration

/// What the two sides are compared on, shared by the derived and the direct candidate.
struct Comparison {
    projected_legacy_sql: String,
    /// The legacy output columns that must be read back, in order.
    required: Vec<String>,
    masked_columns: Vec<String>,
    ignored_columns: Vec<String>,
    /// Notes on `column_mask` names the legacy query does not output.
    mask_notes: Vec<String>,
    legacy_group_keys: Vec<Expr>,
    legacy_cols: Vec<LegacyCol>,
    legacy_shape: Shape,
    target_shape: TargetShape,
}

/// How much of a query the structural analysis sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Shape {
    /// A CTE, a subquery, a window, a set operation or another source it does not read through.
    Nested,
    /// One SELECT over joined tables.
    Joined,
    /// One SELECT over at most one table: everything it does is visible.
    Plain,
}

impl Shape {
    fn of(query: &Query) -> Shape {
        let SetExpr::Select(select) = &query.body else {
            return Shape::Nested;
        };
        if query.with.is_some()
            || !query.pipes.is_empty()
            || query.limit.is_some()
            || select.qualify.is_some()
            || !select.window.is_empty()
        {
            return Shape::Nested;
        }
        let tables_only = select.from.iter().all(|item| {
            std::iter::once(&item.relation)
                .chain(item.joins.iter().map(|j| &j.relation))
                .all(|f| matches!(f, TableFactor::Table { .. }))
        });
        let group_exprs = match &select.group_by {
            Some(GroupBy::Items(items)) => items.as_slice(),
            _ => &[],
        };
        let mut exprs = select
            .projection
            .iter()
            .filter_map(|item| match item {
                SelectItem::Expr { expr, .. } => Some(expr),
                _ => None,
            })
            .chain(&select.where_clause)
            .chain(&select.having)
            .chain(group_exprs.iter().filter_map(|item| match item {
                GroupByItem::Expr(e) => Some(e),
                _ => None,
            }));
        // ROLLUP, CUBE and grouping sets are skipped by the structural analysis.
        let plain_groups = group_exprs
            .iter()
            .all(|item| matches!(item, GroupByItem::Expr(_)));
        if !tables_only
            || !plain_groups
            || exprs.any(|e| sqlutil::has_subquery(e) || sqlutil::has_window(e))
        {
            Shape::Nested
        } else if select.from.len() > 1 || select.from.iter().any(|t| !t.joins.is_empty()) {
            Shape::Joined
        } else {
            Shape::Plain
        }
    }
}

/// The least visible of the replacement's queries.
struct TargetShape(Shape);

impl TargetShape {
    fn of(target: &ParityTarget, single: Option<&Query>) -> TargetShape {
        let of_sql = |sql: &str| parse_single_query(sql).map_or(Shape::Nested, |q| Shape::of(&q));
        TargetShape(match target {
            ParityTarget::Single { .. } => single.map_or(Shape::Nested, Shape::of),
            ParityTarget::Star {
                fact_sql,
                dimensions,
                ..
            } => dimensions
                .iter()
                .map(|d| of_sql(&d.sql))
                .fold(of_sql(fact_sql), Shape::min),
        })
    }
}

/// The queries as the structural analysis reads them when either has a CTE or a subquery: the
/// prover's canonical form, which folds those into one SELECT. `None` keeps them as written, which
/// is also the answer unless every side then reads one table and keeps its output names.
fn flattened_pair(legacy: &Query, target: Option<&Query>) -> Option<(Query, Option<Query>)> {
    // An outer QUALIFY or LIMIT is left for the analysis to decline.
    let clipped =
        |q: &Query| q.limit.is_some() || outer_select(q).is_some_and(|s| s.qualify.is_some());
    let folds = |q: &Query| {
        q.with.is_some()
            || outer_select(q).is_some_and(|s| {
                s.from.iter().any(|item| {
                    std::iter::once(&item.relation)
                        .chain(item.joins.iter().map(|j| &j.relation))
                        .any(|f| matches!(f, TableFactor::Derived { .. }))
                })
            })
    };
    let sides = || std::iter::once(legacy).chain(target);
    if sides().any(clipped) || !sides().any(folds) {
        return None;
    }
    let names = |q: &Query| {
        q.output_names()
            .map(|n| n.iter().map(|n| n.to_lowercase()).collect::<Vec<_>>())
    };
    let flat = |q: &Query| {
        let canonical = canonicalize_query(q, &CanonOptions::default()).ok()?.query;
        (Shape::of(&canonical) == Shape::Plain && names(&canonical) == names(q))
            .then_some(canonical)
    };
    let legacy = flat(legacy)?;
    let target = match target {
        Some(t) => Some(flat(t)?),
        None => None,
    };
    Some((legacy, target))
}

/// The bare names of the columns `exprs` read.
fn columns_read<'e>(exprs: impl IntoIterator<Item = &'e Expr>) -> BTreeSet<String> {
    exprs
        .into_iter()
        .flat_map(sqlutil::columns_of)
        .filter_map(|c| c.implicit_name().map(|n| n.to_lowercase()))
        .collect()
}

/// Whether a structural finding establishes a difference by itself: the analysis sees everything
/// it speaks about, and no other way of writing the same query would produce it.
fn structurally_certain(brk: &ParityBreak, c: &Comparison, target: &TargetModel) -> bool {
    if c.legacy_shape == Shape::Nested || c.target_shape.0 == Shape::Nested {
        return false;
    }
    let exposed = columns_read(
        target
            .cols
            .iter()
            .filter(|t| t.agg.is_none())
            .map(|t| &t.norm_expr),
    );
    // The column reads data the replacement does not output in any form.
    let absent = |col: &LegacyCol| !columns_read([&col.norm_expr]).is_subset(&exposed);
    match (brk.kind, brk.column.as_deref()) {
        (ParityBreakKind::MissingColumn, Some(name)) => c.legacy_cols.iter().any(|col| {
            col.name == name
                && (absent(col) || (target.is_aggregated && contains_agg(&col.norm_expr)))
        }),
        // A grouping column of the legacy output that the replacement neither has nor can rebuild.
        (ParityBreakKind::LostGrain, _) => c.legacy_cols.iter().any(|col| {
            !contains_agg(&col.norm_expr) && absent(col) && target.col_by_name(&col.name).is_none()
        }),
        // Conditions, grains and formulas written differently can still be equal: only a
        // counterexample settles those.
        _ => false,
    }
}

/// `SELECT <required columns> FROM <replacement>`, as display and as inlined SQL, when the
/// replacement outputs every required column.
fn direct_candidate(c: &Comparison, target: &TargetModel) -> Option<(String, String)> {
    let proj = c
        .required
        .iter()
        .map(|n| quote_ident(n))
        .collect::<Vec<_>>()
        .join(", ");
    let display = format!("SELECT {proj} FROM {}", target.display_from);
    let names = target.cols.iter().map(|t| &t.name);
    if c.ignored_columns.is_empty() && names.eq(c.required.iter()) {
        return Some((display, target.inlined_target_sql.clone()));
    }
    c.required
        .iter()
        .all(|n| !n.starts_with("_col_") && target.col_by_name(n).is_some())
        .then(|| {
            let inlined = format!("SELECT {proj} FROM {}", target.inlined_from);
            (display, inlined)
        })
}

/// Read the columns straight from the replacement and prove that against the legacy query.
fn prove_directly(
    request: &ParityRequest,
    c: &Comparison,
    target: &TargetModel,
) -> Option<ParityReport> {
    let (display, inlined) = direct_candidate(c, target)?;
    let ctx = SynthCtx {
        target,
        same_grain: true,
        active_pivot_filter: None,
        derivations: c
            .required
            .iter()
            .map(|name| DerivationStep {
                kind: DerivationKind::RenameOrCast,
                column: Some(name.clone()),
                source_columns: vec![name.clone()],
                expression: quote_ident(name),
                detail: format!("column '{name}' is read unchanged from the replacement"),
            })
            .collect(),
        breaks: Vec::new(),
        assumptions: target
            .join_one_dims
            .iter()
            .map(|(_, name, keys, _)| {
                format!(
                    "join_one dimension '{name}' is unique on ({})",
                    keys.join(", ")
                )
            })
            .collect(),
        assumption_sql: target
            .join_one_dims
            .iter()
            .map(|(_, _, _, check)| check.clone())
            .collect(),
        unknown: c.mask_notes.clone(),
        used_onehot_assumptions: BTreeSet::new(),
        used_onehot_domains: Vec::new(),
    };
    Some(prove_candidate(request, c, ctx, Some(display), inlined))
}

/// A check for a pair no candidate was built for: the two queries, on the columns both output.
fn direct_reconciliation_sql(
    request: &ParityRequest,
    c: &Comparison,
    target: &TargetModel,
    unknown: &mut Vec<String>,
) -> Option<String> {
    let (shared, absent): (Vec<&String>, Vec<&String>) = c
        .required
        .iter()
        .partition(|n| !n.starts_with("_col_") && target.col_by_name(n).is_some());
    let (legacy, replacement) = match direct_candidate(c, target) {
        Some((_, inlined)) => (c.projected_legacy_sql.clone(), inlined),
        None if !shared.is_empty() => {
            let proj = shared
                .iter()
                .map(|n| quote_ident(n))
                .collect::<Vec<_>>()
                .join(", ");
            unknown.push(format!(
                "reconciliation SQL compares only the columns both sides output; not compared: {}",
                absent
                    .iter()
                    .map(|n| n.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            (
                format!(
                    "SELECT {proj} FROM ({}) AS {LEGACY_ALIAS}",
                    c.projected_legacy_sql
                ),
                format!("SELECT {proj} FROM {}", target.inlined_from),
            )
        }
        None => (
            c.projected_legacy_sql.clone(),
            target.inlined_target_sql.clone(),
        ),
    };
    build_reconciliation_sql(
        &legacy,
        &replacement,
        &[],
        &[],
        request.reconcile.as_ref(),
        unknown,
    )
}

/// Let a `broken` verdict stand only on a demonstrated difference. Queries the prover proves equal
/// take that verdict; a difference that stays a suspicion is `unproven`, with the findings kept.
fn demonstrate(
    request: &ParityRequest,
    c: &Comparison,
    target: &TargetModel,
    mut report: ParityReport,
) -> ParityReport {
    if report.status != ParityStatus::Broken {
        return report;
    }
    if let Some(direct) = prove_directly(request, c, target) {
        if direct.proof_status.as_deref() == Some("proven") {
            return direct;
        }
        // A database that breaks a declared join_one says nothing about the replacement.
        if direct.counterexample.is_some() && target.join_one_dims.is_empty() {
            report.counterexample = direct.counterexample;
            report.proof_status = direct.proof_status;
            report.proof_reason = direct.proof_reason;
        }
    }
    let certain = report
        .breaks
        .iter()
        .any(|b| structurally_certain(b, c, target));
    if report.reconciliation_sql.is_none() {
        report.reconciliation_sql =
            direct_reconciliation_sql(request, c, target, &mut report.unknown);
    }
    if report.counterexample.is_none() && !certain {
        report.status = ParityStatus::Unproven;
        report.proof_status = Some("unknown".to_string());
        report.admission_permitted = Some(false);
        report.admission_rules = vec!["check.refused".to_string()];
        let note = "unproven: the findings in `breaks` are suspected, not demonstrated; run `reconciliation_sql` to settle them";
        report.unknown_reason = Some(synthesis_reason(note));
        report.unknown.push(note.to_string());
    }
    report
}

// ================================================================================ identical inputs

/// Why a pair of identical queries is `proven`: the replacement query is the legacy query, so
/// reading it back returns the legacy result however the query is written.
const IDENTICAL_TEXT_REASON: &str =
    "the two sources are identical: the replacement query is the legacy query";
const IDENTICAL_AST_REASON: &str = "the two sources are identical after parsing: the replacement query is the legacy query up to layout, comments and keyword case";
const IDENTICAL_ERRORS_REASON: &str =
    "the two queries are the same query, so they fail on exactly the same inputs";
const IDENTICAL_CONGRUENCE_NOTE: &str = "the two queries are identical, so no subtree differs";

/// The verdict for a single-query replacement that is the legacy query, or `None` when the full
/// derivation has to decide.
///
/// Identity is read from the parsed queries after wildcard expansion, which also covers equal
/// text (equal text parses and expands to equal queries, with or without a schema). Layout,
/// comments and keyword case are not part of a parsed query, so they never matter; identifier
/// and literal spellings do. Equal queries are the same function of the database, so reading the
/// replacement back through `SELECT <columns> FROM <replacement>` returns the legacy result, and
/// a column mask only chooses which of those columns to read.
///
/// Wildcards are expanded first, as everywhere else in this module, so a `SELECT *` that cannot
/// be expanded (no schema declares its columns) is not decided here: the report needs named
/// columns, and the full path says which schema is missing.
///
/// This returns `None`, and the full path runs unchanged, wherever the shortcut would claim more
/// than the full path models:
/// * a set operation, pipe shape, `QUALIFY` or `LIMIT` (the full path declines these);
/// * a query whose result is not fixed by its inputs: per-row volatile calls, values that differ
///   between runs (`CURRENT_TIMESTAMP`), order-dependent aggregates and windows, sampling, routine
///   calls and inner `LIMIT`s. The prover proves byte-identical text of this kind only through its
///   reporting step ([`kumosql_prover::EquivalenceResult::reflexive`]), under a premise that
///   admission never accepts; this shortcut claims nothing beyond what the proof path says;
/// * an output column without a name of its own, or a name that repeats;
/// * a `column_mask` that names a column the query does not output, or selects none.
fn identical_report(
    request: &ParityRequest,
    target_name: &str,
    legacy: (&Query, &str),
    target: (&Query, &str),
) -> Option<ParityReport> {
    let (legacy_query, legacy_text) = legacy;
    let (target_query, target_text) = target;
    if !legacy_query.pipes.is_empty()
        || (legacy_query != target_query && !same_after_function_case(legacy_query, target_query))
    {
        return None;
    }
    let select = outer_select(legacy_query)?;
    if select.qualify.is_some() || legacy_query.limit.is_some() {
        return None;
    }
    if kumosql_prover::volatile::scan_query(legacy_query)
        != kumosql_prover::volatile::Nondeterminism::default()
    {
        return None;
    }
    let named = select.projection.iter().all(|item| match item {
        SelectItem::Expr { expr, alias } => alias.is_some() || expr.implicit_name().is_some(),
        _ => false,
    });
    if !named {
        return None;
    }
    let single_alias = single_table_alias(select);
    let aliases = table_alias_map(select);
    let columns = extract_legacy_columns(select, single_alias.as_deref(), &aliases).ok()?;
    let distinct: BTreeSet<&str> = columns.iter().map(|c| c.name.as_str()).collect();
    if distinct.len() != columns.len() {
        return None;
    }
    let (required, masked_columns, ignored_columns, mask_unknown) =
        apply_column_mask(&columns, request.column_mask.as_deref());
    if required.is_empty() || !mask_unknown.is_empty() {
        return None;
    }

    let projection = required
        .iter()
        .map(|c| quote_ident(&c.name))
        .collect::<Vec<_>>()
        .join(", ");
    let derivation_sql = format!(
        "SELECT {projection} FROM {}",
        quote_table_display(target_name)
    );
    let derivations = required
        .iter()
        .map(|c| DerivationStep {
            kind: DerivationKind::RenameOrCast,
            column: Some(c.name.clone()),
            source_columns: vec![c.name.clone()],
            expression: quote_ident(&c.name),
            detail: format!(
                "column '{}' is read unchanged from the identical replacement",
                c.name
            ),
        })
        .collect();
    let reason = if legacy_text == target_text {
        IDENTICAL_TEXT_REASON
    } else {
        IDENTICAL_AST_REASON
    };
    Some(ParityReport {
        status: ParityStatus::Equivalent,
        derivation_sql: Some(derivation_sql),
        derivations,
        masked_columns,
        ignored_columns,
        breaks: Vec::new(),
        proof_status: Some("proven".to_string()),
        proof_reason: Some(reason.to_string()),
        admission_permitted: Some(true),
        admission_rules: vec!["proof.unconditional".to_string()],
        assumptions: Vec::new(),
        assumption_details: Vec::new(),
        error_preservation: Some(kumosql_prover::ErrorPreservation {
            preserved: true,
            reason: IDENTICAL_ERRORS_REASON.to_string(),
        }),
        reconciliation_sql: None,
        assumption_sql: Vec::new(),
        unknown: Vec::new(),
        counterexample: None,
        unknown_reason: None,
        congruence: request.congruence.then(|| ParityCongruence {
            applied: false,
            fallback_reason: Some(IDENTICAL_CONGRUENCE_NOTE.to_string()),
            subtrees: Vec::new(),
            shared_nondeterminism: Vec::new(),
        }),
        known_differences: None,
        left: None,
        right: None,
    })
}

/// Whether two parsed queries are equal once the case of every unqualified function name is set
/// aside (`sum(x)` and `SUM(x)` name the same function). A qualified name (`NET.HOST`,
/// `project.dataset.routine`) keeps its spelling: its parts can name case-sensitive objects.
fn same_after_function_case(a: &Query, b: &Query) -> bool {
    fn folded(query: &Query) -> Query {
        let mut query = query.clone();
        walk_query_exprs_mut(&mut query, &mut |e| {
            if let Expr::Function(f) = e {
                if let [part] = f.name.0.as_mut_slice() {
                    part.value.make_ascii_uppercase();
                }
            }
        });
        query
    }
    folded(a) == folded(b)
}

// ================================================================================ parsing & target building

fn trim_sql(sql: &str) -> &str {
    sql.trim().trim_end_matches(';').trim()
}

fn parse_single_query(sql: &str) -> Result<Query, Unmodeled> {
    let trimmed = trim_sql(sql);
    if trimmed.is_empty() {
        return Err(Unmodeled::invalid(
            "query",
            "the query is empty; give one SELECT query",
        ));
    }
    let stmts = kumosql_sql::parse_statements(trimmed)
        .map_err(|e| Unmodeled::parse_error(&e.to_string()))?;
    let count = stmts.len();
    match <[Statement; 1]>::try_from(stmts) {
        Ok([Statement::Query(q)]) => Ok(*q),
        Ok(_) => Err(Unmodeled::mismatch(
            "query",
            "expected a SELECT query, found another kind of statement",
        )),
        Err(_) => Err(Unmodeled::mismatch(
            "query",
            format!("expected exactly one SELECT query, found {count} statements"),
        )),
    }
}

/// Parse one query and expand the wildcards of its outer SELECT. The text is the query as it is
/// compared: the trimmed source when no wildcard was expanded, the printed expansion otherwise.
fn parse_and_expand(
    sql: &str,
    schema: Option<&ProverSchema>,
) -> Result<(Query, String), Unmodeled> {
    let trimmed = trim_sql(sql);
    let mut query = parse_single_query(trimmed)?;
    if expand_outer_wildcards(&mut query, schema)? {
        let text = query_to_sql_compact(&query);
        Ok((query, text))
    } else {
        Ok((query, trimmed.to_string()))
    }
}

fn outer_select(query: &Query) -> Option<&Select> {
    match &query.body {
        SetExpr::Select(s) => Some(s),
        SetExpr::Query(inner) => outer_select(inner),
        _ => None,
    }
}

fn single_table_alias(select: &Select) -> Option<String> {
    if select.from.len() != 1 || !select.from[0].joins.is_empty() {
        return None;
    }
    match &select.from[0].relation {
        TableFactor::Table { name, alias, .. } => Some(
            alias
                .as_ref()
                .map(|a| a.value.to_lowercase())
                .unwrap_or_else(|| name.base_name().to_lowercase()),
        ),
        TableFactor::Derived { alias: Some(a), .. } => Some(a.value.to_lowercase()),
        _ => None,
    }
}

fn single_table_name(select: &Select) -> Option<String> {
    if select.from.len() != 1 || !select.from[0].joins.is_empty() {
        return None;
    }
    match &select.from[0].relation {
        TableFactor::Table { name, .. } => Some(name.base_name().to_lowercase()),
        _ => None,
    }
}

fn table_alias_map(select: &Select) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for item in &select.from {
        for factor in std::iter::once(&item.relation).chain(item.joins.iter().map(|j| &j.relation))
        {
            if let TableFactor::Table { name, alias, .. } = factor {
                let base = name.base_name().to_lowercase();
                if let Some(a) = alias {
                    map.insert(a.value.to_lowercase(), base.clone());
                }
                map.insert(base.clone(), base);
            }
        }
    }
    map
}

fn format_select_item(expr_sql: &str, name: &str) -> String {
    let q = quote_ident(name);
    if expr_sql == q {
        q
    } else {
        format!("{expr_sql} AS {q}")
    }
}

fn counterexample_violates_one_hot(
    cx: &kumosql_prover::Counterexample,
    domains: &[(String, Vec<Expr>)],
) -> bool {
    if domains.is_empty() {
        return false;
    }
    for (col_name, allowed_lits) in domains {
        let allowed_strs: BTreeSet<String> = allowed_lits
            .iter()
            .filter_map(|e| match e.unnested() {
                Expr::Literal(Literal::String(s)) => Some(s.value.clone()),
                _ => None,
            })
            .collect();
        let allowed_ints: BTreeSet<i64> = allowed_lits
            .iter()
            .filter_map(|e| match e.unnested() {
                Expr::Literal(Literal::Int(s)) => s.parse().ok(),
                _ => None,
            })
            .collect();
        for rows in cx.tables.values() {
            for row in rows {
                if let Some(val) = row
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(col_name))
                    .map(|(_, v)| v)
                {
                    let outside = match val {
                        kumosql_prover::Value::Null => false,
                        kumosql_prover::Value::Str(s) => !allowed_strs.contains(s),
                        kumosql_prover::Value::Int(i) => !allowed_ints.contains(i),
                        _ => true,
                    };
                    if outside {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn pivot_cx_only_null_group_diff(cx: &kumosql_prover::Counterexample) -> bool {
    let mut left_extra: Vec<&Vec<kumosql_prover::Value>> = Vec::new();
    let mut right_extra: Vec<&Vec<kumosql_prover::Value>> = Vec::new();
    let mut unmatched_right: Vec<bool> = vec![true; cx.right_rows.len()];
    for lr in &cx.left_rows {
        if let Some(pos) = cx
            .right_rows
            .iter()
            .enumerate()
            .position(|(i, rr)| unmatched_right[i] && rr == lr)
        {
            unmatched_right[pos] = false;
        } else {
            left_extra.push(lr);
        }
    }
    for (i, rr) in cx.right_rows.iter().enumerate() {
        if unmatched_right[i] {
            right_extra.push(rr);
        }
    }
    let diffs = left_extra.len() + right_extra.len();
    diffs > 0
        && left_extra
            .into_iter()
            .chain(right_extra)
            .all(|row| row.iter().any(kumosql_prover::Value::is_null))
}

fn quote_table_display(name: &str) -> String {
    if name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        && !name.is_empty()
    {
        name.to_string()
    } else {
        format!("`{}`", name.replace('`', ""))
    }
}

fn extract_legacy_columns(
    select: &Select,
    single_alias: Option<&str>,
    aliases: &BTreeMap<String, String>,
) -> Result<Vec<LegacyCol>, Unmodeled> {
    let mut out = Vec::new();
    for (idx, item) in select.projection.iter().enumerate() {
        match item {
            SelectItem::Expr { expr, alias } => {
                let name = alias
                    .as_ref()
                    .map(|a| a.value.to_lowercase())
                    .or_else(|| expr.implicit_name().map(|s| s.to_lowercase()))
                    .unwrap_or_else(|| format!("_col_{idx}"));
                out.push(LegacyCol {
                    name,
                    norm_expr: normalize_expr_with_aliases(expr, single_alias, aliases),
                });
            }
            // Wildcards of the outer SELECT are expanded before this point.
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard { .. } => {
                return Err(Unmodeled::unsupported(
                    "SELECT list",
                    "a wildcard remains after expansion; list the columns explicitly",
                ));
            }
        }
    }
    Ok(out)
}

// ================================================================================ wildcards

/// The outer SELECT of `query`, mutably (the counterpart of [`outer_select`]).
fn outer_select_mut(query: &mut Query) -> Option<&mut Select> {
    match &mut query.body {
        SetExpr::Select(s) => Some(s),
        SetExpr::Query(inner) => outer_select_mut(inner),
        _ => None,
    }
}

impl From<WildcardError> for Unmodeled {
    fn from(error: WildcardError) -> Self {
        Unmodeled {
            text: error.text,
            reason: error.reason,
        }
    }
}

/// Replace every wildcard of the outer SELECT (`*`, `t.*`, each with `EXCEPT` and `REPLACE`) by
/// the explicit columns it stands for, in the schema's column order. Returns whether anything was
/// expanded. Nothing is guessed: a wildcard whose source columns are not declared, or whose
/// `EXCEPT`/`REPLACE` names a column the source lacks, is an [`Unmodeled`] with its own reason.
/// The expansion is [`kumosql_prover::wildcard`]'s; here only declared tables are sources.
fn expand_outer_wildcards(
    query: &mut Query,
    schema: Option<&ProverSchema>,
) -> Result<bool, Unmodeled> {
    let Some(select) = outer_select_mut(query) else {
        return Ok(false);
    };
    Ok(expand_select_wildcards(select, &|_, factor| {
        match factor {
        TableFactor::Table { name, .. } => declared_table_columns(schema, name),
        _ => Err(WildcardError::unsupported(
            "wildcard over a derived source",
            "a wildcard over a subquery or other non-table source is not expanded; list the columns",
        )),
    }
    })?)
}

/// `single_parsed` is the already parsed and expanded query of a [`ParityTarget::Single`], when
/// the caller has it; it is read instead of parsing the target again.
fn build_target_model(
    target: &ParityTarget,
    schema: Option<&ProverSchema>,
    single_parsed: Option<(Query, String)>,
) -> Result<TargetModel, Unmodeled> {
    match target {
        ParityTarget::Single { name, sql } => {
            let (q, trimmed) = match single_parsed {
                Some(parsed) => parsed,
                None => parse_and_expand(sql, schema)?,
            };
            let trimmed = trimmed.as_str();
            let select = outer_select(&q).ok_or_else(|| {
                Unmodeled::unsupported(
                    "target query",
                    "the replacement query is a set operation or pipe shape; give a single SELECT",
                )
            })?;
            let single_alias = single_table_alias(select);
            let source_table = single_table_name(select);
            let mut cols =
                extract_target_cols(select, single_alias.as_deref(), source_table.as_deref())?;
            let group_keys = extract_group_keys_from_target(select, &cols, single_alias.as_deref());
            let is_aggregated = select.group_by.is_some() || cols.iter().any(|c| c.agg.is_some());
            let group_key_strs: BTreeSet<String> = group_keys.iter().map(expr_key).collect();
            for c in &mut cols {
                c.is_group_key = group_key_strs.contains(&c.norm_key);
            }
            let where_conjuncts = select
                .where_clause
                .as_ref()
                .map(|w| {
                    w.split_conjuncts()
                        .into_iter()
                        .map(|e| normalize_expr(e, single_alias.as_deref()))
                        .collect()
                })
                .unwrap_or_default();
            let one_hot_groups = group_one_hot_cols(&cols);
            Ok(TargetModel {
                display_from: quote_table_display(name),
                inlined_from: format!("({trimmed}) AS {TARGET_ALIAS}"),
                inlined_target_sql: trimmed.to_string(),
                cols,
                is_aggregated,
                group_key_strs,
                where_conjuncts,
                one_hot_groups,
                join_one_dims: Vec::new(),
            })
        }
        ParityTarget::Star {
            fact_name,
            fact_sql,
            dimensions,
        } => {
            let (fq, fact_text) =
                parse_and_expand(fact_sql, schema).map_err(|p| p.within("star fact query"))?;
            let fact_trimmed = fact_text.as_str();
            let f_select = outer_select(&fq).ok_or_else(|| {
                Unmodeled::unsupported(
                    "star fact query",
                    "the star fact query is a set operation or pipe shape; give a single SELECT",
                )
                .within("star fact query")
            })?;
            let f_alias = single_table_alias(f_select);
            let f_table = single_table_name(f_select).or_else(|| {
                Some(
                    fact_name
                        .rsplit('.')
                        .next()
                        .unwrap_or(fact_name)
                        .to_lowercase(),
                )
            });
            let mut cols = extract_target_cols(f_select, f_alias.as_deref(), f_table.as_deref())?;
            let group_keys = extract_group_keys_from_target(f_select, &cols, f_alias.as_deref());
            let is_aggregated = f_select.group_by.is_some() || cols.iter().any(|c| c.agg.is_some());
            let group_key_strs: BTreeSet<String> = group_keys.iter().map(expr_key).collect();
            for c in &mut cols {
                c.is_group_key = group_key_strs.contains(&c.norm_key);
            }
            let where_conjuncts = f_select
                .where_clause
                .as_ref()
                .map(|w| {
                    w.split_conjuncts()
                        .into_iter()
                        .map(|e| normalize_expr(e, f_alias.as_deref()))
                        .collect()
                })
                .unwrap_or_default();

            let mut used_names: BTreeSet<String> = cols.iter().map(|c| c.name.clone()).collect();
            let mut display_from = format!("{} AS {FACT_ALIAS}", quote_table_display(fact_name));
            let mut inlined_from = format!("({fact_trimmed}) AS {FACT_ALIAS}");
            let mut star_proj: Vec<String> = cols
                .iter()
                .map(|c| {
                    format!(
                        "{FACT_ALIAS}.{} AS {}",
                        quote_ident(&c.source_col),
                        quote_ident(&c.name)
                    )
                })
                .collect();
            let mut join_one_dims = Vec::new();

            for (idx, dim) in dimensions.iter().enumerate() {
                let dim_scope = format!("star dimension '{}'", dim.name);
                if dim.join_keys.is_empty() {
                    return Err(Unmodeled::invalid(
                        &dim_scope,
                        format!("star dimension '{}' has no join_keys", dim.name),
                    ));
                }
                let (dq, dim_text) =
                    parse_and_expand(&dim.sql, schema).map_err(|p| p.within(&dim_scope))?;
                let dim_trimmed = dim_text.as_str();
                let d_select = outer_select(&dq).ok_or_else(|| {
                    Unmodeled::unsupported(
                        &dim_scope,
                        format!(
                            "star dimension '{}' must be a single SELECT, not a set operation or pipe shape",
                            dim.name
                        ),
                    )
                })?;
                let d_alias_inner = single_table_alias(d_select);
                let d_table = single_table_name(d_select).or_else(|| {
                    Some(
                        dim.name
                            .rsplit('.')
                            .next()
                            .unwrap_or(&dim.name)
                            .to_lowercase(),
                    )
                });
                let d_alias = format!("__kumo_dim_{idx}");
                let d_cols =
                    extract_target_cols(d_select, d_alias_inner.as_deref(), d_table.as_deref())?;
                let on_clauses: Vec<String> = dim
                    .join_keys
                    .iter()
                    .map(|(fk, dk)| {
                        format!(
                            "{FACT_ALIAS}.{} = {d_alias}.{}",
                            quote_ident(&fk.to_lowercase()),
                            quote_ident(&dk.to_lowercase())
                        )
                    })
                    .collect();
                let on_sql = on_clauses.join(" AND ");
                display_from.push_str(&format!(
                    " LEFT JOIN {} AS {d_alias} ON {on_sql}",
                    quote_table_display(&dim.name)
                ));
                inlined_from.push_str(&format!(
                    " LEFT JOIN ({dim_trimmed}) AS {d_alias} ON {on_sql}"
                ));

                for mut dc in d_cols {
                    let is_join_key = dim
                        .join_keys
                        .iter()
                        .any(|(_, dk)| dk.eq_ignore_ascii_case(&dc.source_col));
                    if is_join_key && used_names.contains(&dc.name) {
                        continue;
                    }
                    if used_names.contains(&dc.name) {
                        dc.name = format!("{}_{}", dim.name.to_lowercase(), dc.name);
                    }
                    used_names.insert(dc.name.clone());
                    star_proj.push(format!(
                        "{d_alias}.{} AS {}",
                        quote_ident(&dc.source_col),
                        quote_ident(&dc.name)
                    ));
                    cols.push(dc);
                }

                if dim.join_one {
                    let dim_keys: Vec<String> = dim
                        .join_keys
                        .iter()
                        .map(|(_, dk)| dk.to_lowercase())
                        .collect();
                    let quoted_keys: Vec<String> =
                        dim_keys.iter().map(|k| quote_ident(k)).collect();
                    let key_list = quoted_keys.join(", ");
                    let check_sql = format!(
                        "SELECT {key_list}, COUNT(*) AS duplicate_count FROM ({dim_trimmed}) AS __kumo_dim_check GROUP BY {key_list} HAVING COUNT(*) > 1"
                    );
                    let validated = kumosql_sql::validate_readonly_query(&check_sql).is_ok();
                    let assumption = format!(
                        "join_one dimension '{}' is unique on ({})",
                        dim.name,
                        dim_keys.join(", ")
                    );
                    join_one_dims.push((
                        idx,
                        dim.name.clone(),
                        dim_keys,
                        AssumptionCheck {
                            assumption,
                            sql: check_sql,
                            validated_readonly: validated,
                        },
                    ));
                }
            }

            let inlined_star_sql = format!("SELECT {} FROM {inlined_from}", star_proj.join(", "));
            let wrapped_inlined_from = format!("({inlined_star_sql}) AS {TARGET_ALIAS}");
            let wrapped_display_from = if dimensions.is_empty() {
                quote_table_display(fact_name)
            } else {
                format!(
                    "(SELECT {} FROM {display_from}) AS {TARGET_ALIAS}",
                    star_proj.join(", ")
                )
            };
            let one_hot_groups = group_one_hot_cols(&cols);

            Ok(TargetModel {
                display_from: wrapped_display_from,
                inlined_from: wrapped_inlined_from,
                inlined_target_sql: inlined_star_sql,
                cols,
                is_aggregated,
                group_key_strs,
                where_conjuncts,
                one_hot_groups,
                join_one_dims,
            })
        }
    }
}

fn extract_target_cols(
    select: &Select,
    single_alias: Option<&str>,
    source_table: Option<&str>,
) -> Result<Vec<TargetCol>, Unmodeled> {
    let mut out = Vec::new();
    for (idx, item) in select.projection.iter().enumerate() {
        match item {
            SelectItem::Expr { expr, alias } => {
                let name = alias
                    .as_ref()
                    .map(|a| a.value.to_lowercase())
                    .or_else(|| expr.implicit_name().map(|s| s.to_lowercase()))
                    .unwrap_or_else(|| format!("_col_{idx}"));
                let norm = normalize_expr(expr, single_alias);
                let norm_key = expr_key(&norm);
                let agg = parse_agg_info(&norm);
                let is_one_hot = parse_one_hot_def(&norm);
                let pivot = parse_pivot_def(&norm);
                out.push(TargetCol {
                    source_col: name.clone(),
                    name,
                    norm_expr: norm,
                    norm_key,
                    agg,
                    is_group_key: false,
                    is_one_hot,
                    pivot,
                    source_table: source_table.map(str::to_string),
                });
            }
            // Wildcards of the outer SELECT are expanded before this point.
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard { .. } => {
                return Err(Unmodeled::unsupported(
                    "target SELECT list",
                    "a wildcard remains after expansion; list the columns explicitly",
                ));
            }
        }
    }
    Ok(out)
}

fn group_one_hot_cols(cols: &[TargetCol]) -> BTreeMap<String, Vec<usize>> {
    let mut map: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, c) in cols.iter().enumerate() {
        if let Some(oh) = &c.is_one_hot {
            map.entry(oh.source_key.clone()).or_default().push(i);
        }
    }
    map
}

fn extract_group_keys(
    select: &Select,
    cols: &[LegacyCol],
    single_alias: Option<&str>,
    aliases: &BTreeMap<String, String>,
) -> Vec<Expr> {
    let Some(gb) = &select.group_by else {
        return Vec::new();
    };
    match gb {
        GroupBy::All => cols
            .iter()
            .filter(|c| !contains_agg(&c.norm_expr))
            .map(|c| c.norm_expr.clone())
            .collect(),
        GroupBy::Items(items) => {
            let mut out = Vec::new();
            for item in items {
                if let GroupByItem::Expr(e) = item {
                    let resolved = resolve_group_expr(e, cols, single_alias, aliases);
                    out.push(resolved);
                }
            }
            out
        }
    }
}

fn resolve_group_expr(
    e: &Expr,
    cols: &[LegacyCol],
    single_alias: Option<&str>,
    aliases: &BTreeMap<String, String>,
) -> Expr {
    if let Expr::Literal(Literal::Int(n)) = e.unnested() {
        if let Ok(idx) = n.parse::<usize>() {
            if idx >= 1 && idx <= cols.len() {
                return cols[idx - 1].norm_expr.clone();
            }
        }
    }
    if let Expr::Identifier(id) = e.unnested() {
        let lower = id.value.to_lowercase();
        if let Some(col) = cols.iter().find(|c| c.name == lower) {
            return col.norm_expr.clone();
        }
    }
    normalize_expr_with_aliases(e, single_alias, aliases)
}

fn extract_group_keys_from_target(
    select: &Select,
    cols: &[TargetCol],
    single_alias: Option<&str>,
) -> Vec<Expr> {
    let Some(gb) = &select.group_by else {
        return Vec::new();
    };
    match gb {
        GroupBy::All => cols
            .iter()
            .filter(|c| c.agg.is_none())
            .map(|c| c.norm_expr.clone())
            .collect(),
        GroupBy::Items(items) => {
            let mut out = Vec::new();
            for item in items {
                if let GroupByItem::Expr(e) = item {
                    if let Expr::Literal(Literal::Int(n)) = e.unnested() {
                        if let Ok(idx) = n.parse::<usize>() {
                            if idx >= 1 && idx <= cols.len() {
                                out.push(cols[idx - 1].norm_expr.clone());
                                continue;
                            }
                        }
                    }
                    if let Expr::Identifier(id) = e.unnested() {
                        let lower = id.value.to_lowercase();
                        if let Some(col) = cols.iter().find(|c| c.name == lower) {
                            out.push(col.norm_expr.clone());
                            continue;
                        }
                    }
                    out.push(normalize_expr(e, single_alias));
                }
            }
            out
        }
    }
}

fn apply_column_mask(
    legacy_cols: &[LegacyCol],
    mask: Option<&[String]>,
) -> (Vec<LegacyCol>, Vec<String>, Vec<String>, Vec<String>) {
    let Some(mask) = mask else {
        let names: Vec<String> = legacy_cols.iter().map(|c| c.name.clone()).collect();
        return (legacy_cols.to_vec(), names, Vec::new(), Vec::new());
    };
    let mask_set: BTreeSet<String> = mask
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let mut required = Vec::new();
    let mut masked_names = Vec::new();
    let mut ignored = Vec::new();
    let mut legacy_names = BTreeSet::new();
    for col in legacy_cols {
        legacy_names.insert(col.name.clone());
        if mask_set.contains(&col.name) {
            required.push(col.clone());
            masked_names.push(col.name.clone());
        } else {
            ignored.push(col.name.clone());
        }
    }
    let unknown: Vec<String> = mask_set
        .into_iter()
        .filter(|m| !legacy_names.contains(m))
        .map(|m| format!("column_mask column '{m}' is not present in legacy query output"))
        .collect();
    (required, masked_names, ignored, unknown)
}

fn build_projected_legacy_sql(
    legacy_query: &Query,
    legacy_trimmed: &str,
    required_cols: &[LegacyCol],
    ignored_columns: &[String],
) -> String {
    if ignored_columns.is_empty() {
        return legacy_trimmed.to_string();
    }
    // Check if we can project directly without wrapping in a derived table.
    let safe_direct = if let SetExpr::Select(s) = &legacy_query.body {
        let dropped: BTreeSet<&str> = ignored_columns.iter().map(String::as_str).collect();
        let having_uses_dropped = s
            .having
            .as_ref()
            .is_some_and(|h| expr_mentions_any_ident(h, &dropped));
        let order_uses_dropped = legacy_query
            .order_by
            .iter()
            .any(|o| expr_mentions_any_ident(&o.expr, &dropped));
        !s.distinct && s.qualify.is_none() && !having_uses_dropped && !order_uses_dropped
    } else {
        false
    };
    if safe_direct {
        if let SetExpr::Select(s) = &legacy_query.body {
            let mut q = legacy_query.clone();
            let req_set: BTreeSet<&str> = required_cols.iter().map(|c| c.name.as_str()).collect();
            let new_proj: Vec<SelectItem> = s
                .projection
                .iter()
                .filter(|item| {
                    item.output_name()
                        .is_some_and(|n| req_set.contains(n.to_lowercase().as_str()))
                })
                .cloned()
                .collect();
            if !new_proj.is_empty() {
                if let SetExpr::Select(ref mut new_s) = q.body {
                    new_s.projection = new_proj;
                }
                return query_to_sql_compact(&q);
            }
        }
    }
    let cols = required_cols
        .iter()
        .map(|c| quote_ident(&c.name))
        .collect::<Vec<_>>()
        .join(", ");
    format!("SELECT {cols} FROM ({legacy_trimmed}) AS {LEGACY_ALIAS}")
}

fn expr_mentions_any_ident(e: &Expr, names: &BTreeSet<&str>) -> bool {
    let mut found = false;
    walk_expr_read(e, &mut |sub| {
        if let Expr::Identifier(id) = sub {
            if names.contains(id.value.to_lowercase().as_str()) {
                found = true;
            }
        }
    });
    found
}

fn walk_expr_read(e: &Expr, f: &mut impl FnMut(&Expr)) {
    f(e);
    match e {
        Expr::Nested(x)
        | Expr::UnaryOp { expr: x, .. }
        | Expr::IsNull { expr: x, .. }
        | Expr::IsBool { expr: x, .. }
        | Expr::Cast { expr: x, .. }
        | Expr::FieldAccess { expr: x, .. } => walk_expr_read(x, f),
        Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            walk_expr_read(left, f);
            walk_expr_read(right, f);
        }
        Expr::InList { expr, list, .. } => {
            walk_expr_read(expr, f);
            for item in list {
                walk_expr_read(item, f);
            }
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            walk_expr_read(expr, f);
            walk_expr_read(low, f);
            walk_expr_read(high, f);
        }
        Expr::Like { expr, pattern, .. } => {
            walk_expr_read(expr, f);
            walk_expr_read(pattern, f);
        }
        Expr::Case {
            operand,
            branches,
            else_result,
        } => {
            if let Some(op) = operand {
                walk_expr_read(op, f);
            }
            for b in branches {
                walk_expr_read(&b.condition, f);
                walk_expr_read(&b.result, f);
            }
            if let Some(el) = else_result {
                walk_expr_read(el, f);
            }
        }
        Expr::Function(fun) => {
            for arg in &fun.args {
                if let FunctionArg::Expr(a) = arg {
                    walk_expr_read(a, f);
                }
            }
        }
        Expr::Extract { expr, .. } => walk_expr_read(expr, f),
        _ => {}
    }
}

// ================================================================================ expression normalization

fn normalize_expr(expr: &Expr, strip_alias: Option<&str>) -> Expr {
    let empty = BTreeMap::new();
    normalize_expr_with_aliases(expr, strip_alias, &empty)
}

fn normalize_expr_with_aliases(
    expr: &Expr,
    strip_alias: Option<&str>,
    aliases: &BTreeMap<String, String>,
) -> Expr {
    match expr {
        Expr::Nested(inner) => normalize_expr_with_aliases(inner, strip_alias, aliases),
        Expr::Identifier(id) => Expr::Identifier(Ident::new(id.value.to_lowercase())),
        Expr::CompoundIdentifier(parts) => {
            let mut lowered: Vec<Ident> = parts
                .iter()
                .map(|p| Ident::new(p.value.to_lowercase()))
                .collect();
            if lowered.len() == 2 {
                if let Some(alias) = strip_alias {
                    if lowered[0].value == alias {
                        return Expr::Identifier(lowered[1].clone());
                    }
                }
                if let Some(tbl) = aliases.get(&lowered[0].value) {
                    lowered[0] = Ident::new(tbl.clone());
                }
            }
            Expr::CompoundIdentifier(lowered)
        }
        Expr::UnaryOp { op, expr: inner } => Expr::UnaryOp {
            op: *op,
            expr: Box::new(normalize_expr_with_aliases(inner, strip_alias, aliases)),
        },
        Expr::BinaryOp { left, op, right } => Expr::BinaryOp {
            left: Box::new(normalize_expr_with_aliases(left, strip_alias, aliases)),
            op: *op,
            right: Box::new(normalize_expr_with_aliases(right, strip_alias, aliases)),
        },
        Expr::IsNull {
            expr: inner,
            negated,
        } => Expr::IsNull {
            expr: Box::new(normalize_expr_with_aliases(inner, strip_alias, aliases)),
            negated: *negated,
        },
        Expr::IsBool {
            expr: inner,
            value,
            negated,
        } => Expr::IsBool {
            expr: Box::new(normalize_expr_with_aliases(inner, strip_alias, aliases)),
            value: *value,
            negated: *negated,
        },
        Expr::IsDistinctFrom {
            left,
            right,
            negated,
        } => Expr::IsDistinctFrom {
            left: Box::new(normalize_expr_with_aliases(left, strip_alias, aliases)),
            right: Box::new(normalize_expr_with_aliases(right, strip_alias, aliases)),
            negated: *negated,
        },
        Expr::InList {
            expr: inner,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(normalize_expr_with_aliases(inner, strip_alias, aliases)),
            list: list
                .iter()
                .map(|i| normalize_expr_with_aliases(i, strip_alias, aliases))
                .collect(),
            negated: *negated,
        },
        Expr::Between {
            expr: inner,
            negated,
            low,
            high,
        } => Expr::Between {
            expr: Box::new(normalize_expr_with_aliases(inner, strip_alias, aliases)),
            negated: *negated,
            low: Box::new(normalize_expr_with_aliases(low, strip_alias, aliases)),
            high: Box::new(normalize_expr_with_aliases(high, strip_alias, aliases)),
        },
        Expr::Like {
            expr: inner,
            negated,
            pattern,
        } => Expr::Like {
            expr: Box::new(normalize_expr_with_aliases(inner, strip_alias, aliases)),
            negated: *negated,
            pattern: Box::new(normalize_expr_with_aliases(pattern, strip_alias, aliases)),
        },
        Expr::Case {
            operand,
            branches,
            else_result,
        } => Expr::Case {
            operand: operand
                .as_ref()
                .map(|o| Box::new(normalize_expr_with_aliases(o, strip_alias, aliases))),
            branches: branches
                .iter()
                .map(|b| CaseWhen {
                    condition: normalize_expr_with_aliases(&b.condition, strip_alias, aliases),
                    result: normalize_expr_with_aliases(&b.result, strip_alias, aliases),
                })
                .collect(),
            else_result: else_result
                .as_ref()
                .map(|e| Box::new(normalize_expr_with_aliases(e, strip_alias, aliases))),
        },
        Expr::Cast {
            expr: inner,
            data_type,
            safe,
            format,
            time_zone,
        } => Expr::Cast {
            expr: Box::new(normalize_expr_with_aliases(inner, strip_alias, aliases)),
            data_type: data_type.clone(),
            safe: *safe,
            format: format
                .as_ref()
                .map(|f| Box::new(normalize_expr_with_aliases(f, strip_alias, aliases))),
            time_zone: time_zone
                .as_ref()
                .map(|tz| Box::new(normalize_expr_with_aliases(tz, strip_alias, aliases))),
        },
        Expr::Function(f) => {
            let mut nf = f.as_ref().clone();
            for p in &mut nf.name.0 {
                p.value = p.value.to_ascii_uppercase();
            }
            nf.args = nf
                .args
                .into_iter()
                .map(|a| match a {
                    FunctionArg::Expr(e) => {
                        FunctionArg::Expr(normalize_expr_with_aliases(&e, strip_alias, aliases))
                    }
                    other => other,
                })
                .collect();
            Expr::Function(Box::new(nf))
        }
        Expr::Extract {
            part,
            expr: inner,
            time_zone,
        } => Expr::Extract {
            part: part.clone(),
            expr: Box::new(normalize_expr_with_aliases(inner, strip_alias, aliases)),
            time_zone: time_zone
                .as_ref()
                .map(|tz| Box::new(normalize_expr_with_aliases(tz, strip_alias, aliases))),
        },
        other => other.clone(),
    }
}

fn expr_key(expr: &Expr) -> String {
    match expr.unnested() {
        Expr::BinaryOp { left, op, right }
            if matches!(
                op,
                BinaryOperator::Eq
                    | BinaryOperator::NotEq
                    | BinaryOperator::Plus
                    | BinaryOperator::Multiply
                    | BinaryOperator::And
                    | BinaryOperator::Or
            ) =>
        {
            let lk = expr_key(left);
            let rk = expr_key(right);
            let (a, b) = if lk <= rk { (lk, rk) } else { (rk, lk) };
            format!("({a} {} {b})", op.as_str())
        }
        other => expr_to_sql(other),
    }
}

fn is_agg_name(name: &str) -> bool {
    DECOMPOSABLE.contains(&name)
        || matches!(name, "AVG" | "COUNTIF")
        || NON_ADDITIVE_AGGREGATES.contains(&name)
}

fn contains_agg(expr: &Expr) -> bool {
    let mut found = false;
    walk_expr_read(expr, &mut |sub| {
        if let Expr::Function(f) = sub {
            if f.over.is_none() && is_agg_name(&f.upper_name()) {
                found = true;
            }
        }
    });
    found
}

fn expr_contains_agg_text(sql: &str) -> bool {
    kumosql_sql::parse_expr(sql)
        .ok()
        .is_some_and(|e| contains_agg(&e))
}

fn is_literal_one(expr: &Expr) -> bool {
    matches!(expr.unnested(), Expr::Literal(Literal::Int(s)) if s == "1")
}

fn is_literal_zero(expr: &Expr) -> bool {
    matches!(expr.unnested(), Expr::Literal(Literal::Int(s)) if s == "0")
}

fn is_literal_null(expr: &Expr) -> bool {
    matches!(expr.unnested(), Expr::Literal(Literal::Null))
}

fn is_simple_lit(expr: &Expr) -> bool {
    matches!(
        expr.unnested(),
        Expr::Literal(
            Literal::String(_)
                | Literal::Int(_)
                | Literal::Float(_)
                | Literal::Bool(_)
                | Literal::Date(_)
        )
    )
}

fn extract_eq_col_lit(expr: &Expr) -> Option<(Expr, Expr)> {
    let Expr::BinaryOp {
        left,
        op: BinaryOperator::Eq,
        right,
    } = expr.unnested()
    else {
        return None;
    };
    let l = left.unnested();
    let r = right.unnested();
    if matches!(l, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) && is_simple_lit(r) {
        Some((l.clone(), r.clone()))
    } else if matches!(r, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) && is_simple_lit(l) {
        Some((r.clone(), l.clone()))
    } else {
        None
    }
}

fn is_discriminator_name(name: &str) -> bool {
    let n = name.to_lowercase();
    n == "row_family"
        || n.ends_with("_family")
        || n == "family"
        || n == "discriminator"
        || n == "record_type"
        || n == "row_type"
        || n == "entity_type"
        || n == "metric_family"
        || n == "source_family"
}

fn is_discriminator_pred(expr: &Expr) -> bool {
    match expr.unnested() {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } => {
            (left
                .implicit_name()
                .is_some_and(|n| is_discriminator_name(&n))
                && is_simple_lit(right))
                || (right
                    .implicit_name()
                    .is_some_and(|n| is_discriminator_name(&n))
                    && is_simple_lit(left))
        }
        Expr::InList { expr: inner, .. } => inner
            .implicit_name()
            .is_some_and(|n| is_discriminator_name(&n)),
        _ => false,
    }
}

fn parse_one_hot_def(expr: &Expr) -> Option<OneHotDef> {
    match expr.unnested() {
        Expr::BinaryOp {
            op: BinaryOperator::Eq,
            ..
        } => {
            let (col, lit) = extract_eq_col_lit(expr)?;
            let source_key = expr_key(&col);
            Some(OneHotDef {
                source_expr: col,
                source_key,
                literal: lit,
                is_bool: true,
            })
        }
        Expr::Function(f) if f.upper_name() == "IF" && f.args.len() == 3 => {
            let (FunctionArg::Expr(cond), FunctionArg::Expr(t), FunctionArg::Expr(e)) =
                (&f.args[0], &f.args[1], &f.args[2])
            else {
                return None;
            };
            if is_literal_one(t) && (is_literal_zero(e) || is_literal_null(e)) {
                let (col, lit) = extract_eq_col_lit(cond)?;
                Some(OneHotDef {
                    source_key: expr_key(&col),
                    source_expr: col,
                    literal: lit,
                    is_bool: false,
                })
            } else {
                None
            }
        }
        Expr::Case {
            operand: None,
            branches,
            else_result,
        } if branches.len() == 1 => {
            let b = &branches[0];
            let ok_else = else_result
                .as_deref()
                .is_none_or(|e| is_literal_zero(e) || is_literal_null(e));
            if is_literal_one(&b.result) && ok_else {
                let (col, lit) = extract_eq_col_lit(&b.condition)?;
                Some(OneHotDef {
                    source_key: expr_key(&col),
                    source_expr: col,
                    literal: lit,
                    is_bool: false,
                })
            } else {
                None
            }
        }
        Expr::Cast {
            expr: inner,
            data_type,
            ..
        } if data_type_to_sql(data_type).eq_ignore_ascii_case("INT64") => {
            let (col, lit) = extract_eq_col_lit(inner)?;
            Some(OneHotDef {
                source_key: expr_key(&col),
                source_expr: col,
                literal: lit,
                is_bool: false,
            })
        }
        _ => None,
    }
}

fn parse_filtered_expr(expr: &Expr) -> Option<(Expr, Expr, Option<Expr>)> {
    match expr.unnested() {
        Expr::Case {
            operand: None,
            branches,
            else_result,
        } if branches.len() == 1 => Some((
            branches[0].condition.clone(),
            branches[0].result.clone(),
            else_result.as_deref().cloned(),
        )),
        Expr::Function(f) if f.upper_name() == "IF" && f.args.len() == 3 => {
            let (FunctionArg::Expr(cond), FunctionArg::Expr(t), FunctionArg::Expr(e)) =
                (&f.args[0], &f.args[1], &f.args[2])
            else {
                return None;
            };
            Some((cond.clone(), t.clone(), Some(e.clone())))
        }
        _ => None,
    }
}

fn parse_agg_info(expr: &Expr) -> Option<AggInfo> {
    let Expr::Function(f) = expr.unnested() else {
        return None;
    };
    if f.over.is_some() {
        return None;
    }
    let name = f.upper_name();
    if name == "COUNTIF" && f.args.len() == 1 {
        if let FunctionArg::Expr(pred) = &f.args[0] {
            return Some(AggInfo {
                func: "COUNT".into(),
                distinct: false,
                arg: None,
                filter: Some(pred.clone()),
                else_expr: Some(Expr::Literal(Literal::int(0))),
            });
        }
    }
    if !is_agg_name(&name) {
        return None;
    }
    if f.args.len() != 1 {
        return Some(AggInfo {
            func: name,
            distinct: f.distinct,
            arg: None,
            filter: None,
            else_expr: None,
        });
    }
    match &f.args[0] {
        FunctionArg::Wildcard => Some(AggInfo {
            func: name,
            distinct: f.distinct,
            arg: None,
            filter: None,
            else_expr: None,
        }),
        FunctionArg::Expr(inner) => {
            if !f.distinct && matches!(name.as_str(), "SUM" | "COUNT" | "MIN" | "MAX") {
                if let Some((pred, val, else_e)) = parse_filtered_expr(inner) {
                    let is_count_one = name == "COUNT" && is_literal_one(&val);
                    let else_zero_or_null = else_e
                        .as_ref()
                        .is_none_or(|e| is_literal_zero(e) || is_literal_null(e));
                    if else_zero_or_null {
                        return Some(AggInfo {
                            func: name,
                            distinct: false,
                            arg: if is_count_one { None } else { Some(val) },
                            filter: Some(pred),
                            else_expr: else_e,
                        });
                    }
                }
            }
            if name == "COUNT" && !f.distinct && is_literal_one(inner) {
                return Some(AggInfo {
                    func: name,
                    distinct: false,
                    arg: None,
                    filter: None,
                    else_expr: None,
                });
            }
            Some(AggInfo {
                func: name,
                distinct: f.distinct,
                arg: Some(inner.clone()),
                filter: None,
                else_expr: None,
            })
        }
        _ => None,
    }
}

fn parse_pivot_def(expr: &Expr) -> Option<PivotDef> {
    let agg = parse_agg_info(expr)?;
    let filter = agg.filter?;
    let (disc_expr, lit) = extract_eq_col_lit(&filter)?;
    let _ = disc_expr.implicit_name()?;
    Some(PivotDef {
        discriminator_expr: disc_expr,
        literal_key: expr_key(&lit),
        func: agg.func,
        measure_expr: agg.arg,
    })
}

// ================================================================================ filter reconciliation

fn reconcile_filters(
    ctx: &mut SynthCtx<'_>,
    legacy_where: &[Expr],
    required_cols: &[LegacyCol],
) -> Vec<String> {
    // Check for pivoted discriminator pattern: legacy has `WHERE disc = lit`,
    // target omits `disc` column and `WHERE disc = lit`, but holds pivoted columns for `lit`.
    if legacy_where.len() == 1 && ctx.target.where_conjuncts.is_empty() {
        if let Some((disc_expr, lit_expr)) = extract_eq_col_lit(&legacy_where[0]) {
            let disc_key = expr_key(&disc_expr);
            let lit_key = expr_key(&lit_expr);
            if ctx.target.col_by_key(&disc_key).is_none()
                && target_has_pivot_for(ctx.target, &disc_key, &lit_key, required_cols)
            {
                ctx.active_pivot_filter = Some((disc_key.clone(), lit_key.clone()));
                ctx.record_derivation(
                    DerivationKind::RowFamilySlice,
                    None,
                    ctx.target
                        .cols
                        .iter()
                        .filter_map(|c| {
                            c.pivot
                                .as_ref()
                                .filter(|p| p.literal_key == lit_key)
                                .map(|_| c.name.clone())
                        })
                        .collect(),
                    expr_to_sql(&legacy_where[0]),
                    format!(
                        "sliced pivoted target columns for {} = {}",
                        expr_to_sql(&disc_expr),
                        expr_to_sql(&lit_expr)
                    ),
                );
                // If target holds a COUNTIF(disc = lit) row-count column, filter on it for exact empty-group parity.
                let family_count_col = ctx
                    .target
                    .cols
                    .iter()
                    .find(|c| {
                        c.pivot.as_ref().is_some_and(|p| {
                            p.literal_key == lit_key
                                && p.func == "COUNT"
                                && p.measure_expr.is_none()
                        })
                    })
                    .map(|c| c.name.clone());
                if let Some(count_col) = family_count_col {
                    return vec![format!("{} > 0", quote_ident(&count_col))];
                }
                ctx.add_assumption(format!(
                    "pivoted slice for {} = {} assumes groups with matching rows have non-NULL measures (no family row-count column found)",
                    expr_to_sql(&disc_expr),
                    expr_to_sql(&lit_expr)
                ));
                let pivot_measure = required_cols.iter().find_map(|rc| {
                    let agg = parse_agg_info(&rc.norm_expr)?;
                    let arg_key = agg.arg.as_ref().map(expr_key);
                    ctx.target
                        .cols
                        .iter()
                        .find(|tc| {
                            tc.pivot.as_ref().is_some_and(|p| {
                                expr_key(&p.discriminator_expr) == disc_key
                                    && p.literal_key == lit_key
                                    && p.func == agg.func
                                    && p.measure_expr.as_ref().map(expr_key) == arg_key
                            })
                        })
                        .map(|tc| tc.name.clone())
                });
                return pivot_measure
                    .map(|m| vec![format!("{} IS NOT NULL", quote_ident(&m))])
                    .unwrap_or_default();
            }
        }
    }

    // Check every target WHERE conjunct is implied by legacy WHERE conjuncts.
    for tc in &ctx.target.where_conjuncts {
        if !legacy_where.iter().any(|lc| pred_implies(lc, tc)) {
            ctx.record_break(
                ParityBreakKind::LostRows,
                None,
                format!(
                    "replacement restricts rows with '{}' which is not implied by legacy WHERE scope",
                    expr_to_sql(tc)
                ),
            );
        }
    }

    // Collect residual legacy predicates not already implied by target WHERE conjuncts.
    let mut residuals = Vec::new();
    for lc in legacy_where {
        if ctx
            .target
            .where_conjuncts
            .iter()
            .any(|tc| pred_implies(tc, lc))
        {
            continue;
        }
        match synthesize_expr(ctx, lc, None, false, false) {
            Some((pred_sql, sources, _)) => {
                let kind = if is_discriminator_pred(lc) {
                    DerivationKind::RowFamilySlice
                } else {
                    DerivationKind::ScopeFilter
                };
                ctx.record_derivation(
                    kind,
                    None,
                    sources,
                    pred_sql.clone(),
                    format!("applied residual filter '{pred_sql}' to narrow replacement scope"),
                );
                residuals.push(pred_sql);
            }
            None => {
                ctx.record_break(
                    ParityBreakKind::MissingColumn,
                    None,
                    format!(
                        "cannot apply legacy WHERE filter '{}' because required column is missing from replacement",
                        expr_to_sql(lc)
                    ),
                );
            }
        }
    }
    residuals
}

fn target_has_pivot_for(
    target: &TargetModel,
    disc_key: &str,
    lit_key: &str,
    required_cols: &[LegacyCol],
) -> bool {
    let any_pivot = target.cols.iter().any(|c| {
        c.pivot.as_ref().is_some_and(|p| {
            expr_key(&p.discriminator_expr) == disc_key && p.literal_key == lit_key
        })
    });
    if !any_pivot {
        return false;
    }
    required_cols.iter().any(|col| {
        if let Some(agg) = parse_agg_info(&col.norm_expr) {
            let arg_key = agg.arg.as_ref().map(expr_key);
            target.cols.iter().any(|tc| {
                tc.pivot.as_ref().is_some_and(|p| {
                    expr_key(&p.discriminator_expr) == disc_key
                        && p.literal_key == lit_key
                        && p.func == agg.func
                        && p.measure_expr.as_ref().map(expr_key) == arg_key
                })
            })
        } else {
            false
        }
    })
}

/// Conservative predicate implication: returns `true` only when `a => b` unconditionally.
fn pred_implies(a: &Expr, b: &Expr) -> bool {
    if expr_key(a) == expr_key(b) {
        return true;
    }
    // `col = lit` implies `col IN (..., lit, ...)`
    if let (
        Some((ac, al)),
        Expr::InList {
            expr: bc,
            list,
            negated: false,
        },
    ) = (extract_eq_col_lit(a), b.unnested())
    {
        if expr_key(&ac) == expr_key(bc) {
            let al_k = expr_key(&al);
            return list.iter().any(|item| expr_key(item) == al_k);
        }
    }
    // `col IN (S1)` implies `col IN (S2)` when S1 ⊆ S2
    if let (
        Expr::InList {
            expr: ac,
            list: al,
            negated: false,
        },
        Expr::InList {
            expr: bc,
            list: bl,
            negated: false,
        },
    ) = (a.unnested(), b.unnested())
    {
        if expr_key(ac) == expr_key(bc) {
            let b_set: BTreeSet<String> = bl.iter().map(expr_key).collect();
            return al.iter().all(|item| b_set.contains(&expr_key(item)));
        }
    }
    // Numeric bound implications: `col > 10` => `col > 5` or `col >= 10`
    if let (
        Expr::BinaryOp {
            left: al,
            op: aop,
            right: ar,
        },
        Expr::BinaryOp {
            left: bl,
            op: bop,
            right: br,
        },
    ) = (a.unnested(), b.unnested())
    {
        if expr_key(al) == expr_key(bl) {
            if let (Some(av), Some(bv)) = (parse_num_lit(ar), parse_num_lit(br)) {
                return match (aop, bop) {
                    (BinaryOperator::Gt, BinaryOperator::Gt) => av >= bv,
                    (BinaryOperator::Gt, BinaryOperator::GtEq) => av >= bv,
                    (BinaryOperator::GtEq, BinaryOperator::GtEq) => av >= bv,
                    (BinaryOperator::GtEq, BinaryOperator::Gt) => av > bv,
                    (BinaryOperator::Lt, BinaryOperator::Lt) => av <= bv,
                    (BinaryOperator::Lt, BinaryOperator::LtEq) => av <= bv,
                    (BinaryOperator::LtEq, BinaryOperator::LtEq) => av <= bv,
                    (BinaryOperator::LtEq, BinaryOperator::Lt) => av < bv,
                    (BinaryOperator::Eq, BinaryOperator::Gt) => av > bv,
                    (BinaryOperator::Eq, BinaryOperator::GtEq) => av >= bv,
                    (BinaryOperator::Eq, BinaryOperator::Lt) => av < bv,
                    (BinaryOperator::Eq, BinaryOperator::LtEq) => av <= bv,
                    _ => false,
                };
            }
        }
    }
    false
}

fn parse_num_lit(expr: &Expr) -> Option<f64> {
    match expr.unnested() {
        Expr::Literal(Literal::Int(s)) | Expr::Literal(Literal::Float(s)) => s.parse().ok(),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr: inner,
        } => parse_num_lit(inner).map(|v| -v),
        _ => None,
    }
}

// ================================================================================ synthesis

type SynthOut = (String, Vec<String>, Vec<DerivationKind>);

fn synthesize_expr(
    ctx: &mut SynthCtx<'_>,
    expr: &Expr,
    out_col: Option<&str>,
    allow_agg: bool,
    is_global_agg: bool,
) -> Option<SynthOut> {
    let e = expr.unnested();
    let key = expr_key(e);

    // 1. Direct match on target column (raw or matching aggregate when same grain).
    if let Some(tc) = ctx.target.col_by_key(&key).cloned() {
        if tc.agg.is_none() || (ctx.same_grain && allow_agg) {
            let sql = quote_ident(&tc.name);
            return Some((sql, vec![tc.name], vec![DerivationKind::RenameOrCast]));
        }
    }

    // 2. Pivoted discriminator match (e.g. L: WHERE row_family = 'retail' + SUM(net_sales)).
    if allow_agg {
        if let Some((disc_key, lit_key)) = ctx.active_pivot_filter.clone() {
            if let Some(agg) = parse_agg_info(e) {
                let arg_key = agg.arg.as_ref().map(expr_key);
                if let Some(tc) = ctx
                    .target
                    .cols
                    .iter()
                    .find(|c| {
                        c.pivot.as_ref().is_some_and(|p| {
                            expr_key(&p.discriminator_expr) == disc_key
                                && p.literal_key == lit_key
                                && p.func == agg.func
                                && p.measure_expr.as_ref().map(expr_key) == arg_key
                        })
                    })
                    .cloned()
                {
                    let sql = if ctx.same_grain {
                        quote_ident(&tc.name)
                    } else if DECOMPOSABLE.contains(&agg.func.as_str()) {
                        let rollup_fn = if agg.func == "COUNT" {
                            "SUM"
                        } else {
                            agg.func.as_str()
                        };
                        format!("{rollup_fn}({})", quote_ident(&tc.name))
                    } else {
                        return None;
                    };
                    return Some((sql, vec![tc.name], vec![DerivationKind::RowFamilySlice]));
                }
            }
        }
    }

    // 3. One-hot -> categorical reconstruction (requires mutual-exclusivity assumption).
    if let Some(indices) = ctx.target.one_hot_groups.get(&key).cloned() {
        if indices.len() >= 2 {
            let mut branches = Vec::new();
            let mut sources = Vec::new();
            let mut sum_terms = Vec::new();
            let mut allowed_lits = Vec::new();
            let mut source_col_name = None;
            for idx in indices {
                let tc = &ctx.target.cols[idx].clone();
                let oh = tc.is_one_hot.as_ref().unwrap();
                if source_col_name.is_none() {
                    source_col_name = oh.source_expr.implicit_name().map(|s| s.to_lowercase());
                }
                allowed_lits.push(oh.literal.clone());
                let col_sql = quote_ident(&tc.name);
                let lit_sql = expr_to_sql(&oh.literal);
                if oh.is_bool {
                    branches.push(format!("WHEN {col_sql} THEN {lit_sql}"));
                    sum_terms.push(format!("IF(COALESCE({col_sql}, FALSE), 1, 0)"));
                } else {
                    branches.push(format!("WHEN {col_sql} = 1 THEN {lit_sql}"));
                    sum_terms.push(format!("COALESCE({col_sql}, 0)"));
                }
                sources.push(tc.name.clone());
            }
            sources.sort();
            sources.dedup();
            let case_sql = format!("CASE {} ELSE NULL END", branches.join(" "));
            if ctx.used_onehot_assumptions.insert(key.clone()) {
                let label = out_col
                    .map(str::to_string)
                    .unwrap_or_else(|| expr_to_sql(e));
                if let Some(col_name) =
                    source_col_name.or_else(|| out_col.map(|s| s.to_lowercase()))
                {
                    ctx.used_onehot_domains.push((col_name, allowed_lits));
                }
                let assumption = format!(
                    "one-hot indicator columns ({}) for '{label}' are mutually exclusive and exhaustive",
                    sources.join(", ")
                );
                let sum_expr = sum_terms.join(" + ");
                let check_sql = format!(
                    "SELECT overlapping_rows, uncovered_rows FROM (SELECT COUNTIF({sum_expr} > 1) AS overlapping_rows, COUNTIF({sum_expr} = 0) AS uncovered_rows FROM ({}) AS __kumo_onehot_check) AS __kumo_onehot_summary WHERE overlapping_rows > 0 OR uncovered_rows > 0",
                    ctx.target.inlined_target_sql
                );
                let validated = kumosql_sql::validate_readonly_query(&check_sql).is_ok();
                ctx.add_assumption(assumption.clone());
                ctx.add_assumption_check(AssumptionCheck {
                    assumption,
                    sql: check_sql,
                    validated_readonly: validated,
                });
            }
            return Some((case_sql, sources, vec![DerivationKind::OneHot]));
        }
    }

    // 4. Categorical -> one-hot indicator encoding (exact when N exposes the categorical column).
    if let Some(oh) = parse_one_hot_def(e) {
        if let Some((src_sql, mut sources, _)) =
            synthesize_expr(ctx, &oh.source_expr, None, false, false)
        {
            let lit_sql = expr_to_sql(&oh.literal);
            let ind_sql = match e {
                Expr::BinaryOp { .. } => format!("{src_sql} = {lit_sql}"),
                Expr::Function(f) if f.upper_name() == "IF" => {
                    let else_sql = match &f.args[2] {
                        FunctionArg::Expr(x) => expr_to_sql(x),
                        _ => "0".into(),
                    };
                    format!("IF({src_sql} = {lit_sql}, 1, {else_sql})")
                }
                Expr::Case { else_result, .. } => match else_result.as_deref() {
                    Some(er) => format!(
                        "CASE WHEN {src_sql} = {lit_sql} THEN 1 ELSE {} END",
                        expr_to_sql(er)
                    ),
                    None => format!("CASE WHEN {src_sql} = {lit_sql} THEN 1 END"),
                },
                Expr::Cast {
                    data_type, safe, ..
                } => {
                    let cast_kw = if *safe { "SAFE_CAST" } else { "CAST" };
                    format!(
                        "{cast_kw}({src_sql} = {lit_sql} AS {})",
                        data_type_to_sql(data_type)
                    )
                }
                _ => format!("IF({src_sql} = {lit_sql}, 1, 0)"),
            };
            sources.sort();
            sources.dedup();
            return Some((ind_sql, sources, vec![DerivationKind::OneHot]));
        }
    }

    // 5. Compatible cast wrapper: CAST(inner AS T) / SAFE_CAST(inner AS T).
    if let Expr::Cast {
        expr: inner,
        data_type,
        safe,
        format,
        time_zone,
    } = e
    {
        if format.is_none() && time_zone.is_none() {
            if let Some((inner_sql, sources, mut kinds)) =
                synthesize_expr(ctx, inner, out_col, allow_agg, is_global_agg)
            {
                let kw = if *safe { "SAFE_CAST" } else { "CAST" };
                let sql = format!("{kw}({inner_sql} AS {})", data_type_to_sql(data_type));
                if !kinds.contains(&DerivationKind::RenameOrCast) {
                    kinds.push(DerivationKind::RenameOrCast);
                }
                return Some((sql, sources, kinds));
            }
        }
    }

    // 6. Aggregates: filtered atomic measures, coarser-grain rollups, AVG from parts, COUNT(DISTINCT).
    if allow_agg {
        if let Some(agg) = parse_agg_info(e) {
            return synthesize_agg(ctx, e, &agg, out_col, is_global_agg);
        }
    }

    // 7. Ratio / division: num / NULLIF(den, 0), SAFE_DIVIDE(num, den), num / den.
    if let Some((num_expr, den_expr, style)) = parse_ratio(e) {
        let num = synthesize_expr(ctx, &num_expr, None, allow_agg, is_global_agg)?;
        let den = synthesize_expr(ctx, &den_expr, None, allow_agg, is_global_agg)?;
        let sql = match style {
            RatioStyle::Slash => format!("{} / {}", num.0, den.0),
            RatioStyle::SlashNullIfZero => format!("{} / NULLIF({}, 0)", num.0, den.0),
            RatioStyle::SafeDivide => format!("SAFE_DIVIDE({}, {})", num.0, den.0),
        };
        let mut sources = num.1;
        sources.extend(den.1);
        sources.sort();
        sources.dedup();
        let mut kinds = vec![DerivationKind::RatioFromAdditiveParts];
        for k in num.2.into_iter().chain(den.2) {
            if k != DerivationKind::RenameOrCast && !kinds.contains(&k) {
                kinds.push(k);
            }
        }
        return Some((sql, sources, kinds));
    }

    // 8. Recursive scalar expressions (comparisons, boolean ops, arithmetic, scalar functions).
    synthesize_scalar_recursive(ctx, e, allow_agg, is_global_agg)
}

#[derive(Clone, Copy)]
enum RatioStyle {
    Slash,
    SlashNullIfZero,
    SafeDivide,
}

fn parse_ratio(expr: &Expr) -> Option<(Expr, Expr, RatioStyle)> {
    match expr.unnested() {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Divide,
            right,
        } => {
            if let Expr::Function(f) = right.unnested() {
                if f.upper_name() == "NULLIF" && f.args.len() == 2 {
                    if let (FunctionArg::Expr(den), FunctionArg::Expr(z)) = (&f.args[0], &f.args[1])
                    {
                        if is_literal_zero(z) {
                            return Some((
                                left.as_ref().clone(),
                                den.clone(),
                                RatioStyle::SlashNullIfZero,
                            ));
                        }
                    }
                }
            }
            Some((
                left.as_ref().clone(),
                right.as_ref().clone(),
                RatioStyle::Slash,
            ))
        }
        Expr::Function(f) if f.upper_name() == "SAFE_DIVIDE" && f.args.len() == 2 => {
            if let (FunctionArg::Expr(n), FunctionArg::Expr(d)) = (&f.args[0], &f.args[1]) {
                return Some((n.clone(), d.clone(), RatioStyle::SafeDivide));
            }
            None
        }
        _ => None,
    }
}

fn synthesize_agg(
    ctx: &mut SynthCtx<'_>,
    orig: &Expr,
    agg: &AggInfo,
    out_col: Option<&str>,
    is_global_agg: bool,
) -> Option<SynthOut> {
    let arg_key = agg.arg.as_ref().map(expr_key);

    // 6a. Filtered atomic measure: SUM(CASE WHEN p THEN x END), COUNTIF(p), etc.
    if let Some(pred) = &agg.filter {
        let pred_key = expr_key(pred);
        let is_disc = is_discriminator_pred(pred);
        let filtered_kind = if is_disc {
            DerivationKind::RowFamilySlice
        } else {
            DerivationKind::FilteredAtomicMeasure
        };

        // Pre-filtered column already held in aggregated target.
        if let Some(tc) = ctx
            .target
            .filtered_agg_col(&agg.func, &pred_key, arg_key.as_deref())
            .cloned()
        {
            let col_sql = quote_ident(&tc.name);
            let sql = if ctx.same_grain {
                col_sql
            } else {
                wrap_rollup_agg(&agg.func, &col_sql, is_global_agg)
            };
            let mut kinds = vec![filtered_kind];
            if !ctx.same_grain {
                kinds.push(DerivationKind::CoarserGrainRollup);
            }
            return Some((sql, vec![tc.name], kinds));
        }

        // Target is ungrouped: rewrite predicate and measure directly.
        if !ctx.target.is_aggregated {
            let (pred_sql, mut sources, mut kinds) =
                synthesize_expr(ctx, pred, None, false, false)?;
            let sql = match (agg.func.as_str(), &agg.arg) {
                ("COUNT", None) => {
                    if matches!(orig.unnested(), Expr::Function(f) if f.upper_name() == "COUNTIF") {
                        format!("COUNTIF({pred_sql})")
                    } else {
                        let else_part = match agg.else_expr.as_ref() {
                            Some(el) => format!(" ELSE {}", expr_to_sql(el)),
                            None => String::new(),
                        };
                        format!("COUNT(CASE WHEN {pred_sql} THEN 1{else_part} END)")
                    }
                }
                (func, Some(meas)) => {
                    let (m_sql, m_src, m_kinds) = synthesize_expr(ctx, meas, None, false, false)?;
                    sources.extend(m_src);
                    kinds.extend(m_kinds);
                    let else_part = match agg.else_expr.as_ref() {
                        Some(el) => format!(" ELSE {}", expr_to_sql(el)),
                        None => String::new(),
                    };
                    format!("{func}(CASE WHEN {pred_sql} THEN {m_sql}{else_part} END)")
                }
                _ => return None,
            };
            sources.sort();
            sources.dedup();
            let mut out_kinds = vec![filtered_kind];
            for k in kinds {
                if k != DerivationKind::RenameOrCast && !out_kinds.contains(&k) {
                    out_kinds.push(k);
                }
            }
            return Some((sql, sources, out_kinds));
        }

        // Target is finer-grain aggregated: push filter onto group columns and sum atomic measure.
        let (pred_sql, mut sources, _) = synthesize_expr(ctx, pred, None, false, false)?;
        if let Some(tc) = ctx
            .target
            .agg_col_for(&agg.func, false, arg_key.as_deref())
            .cloned()
        {
            let col_sql = quote_ident(&tc.name);
            sources.push(tc.name);
            sources.sort();
            sources.dedup();
            let inner = match (agg.func.as_str(), agg.else_expr.as_ref()) {
                ("COUNT", _) => format!("CASE WHEN {pred_sql} THEN {col_sql} ELSE 0 END"),
                (_, Some(el)) => {
                    format!(
                        "CASE WHEN {pred_sql} THEN {col_sql} ELSE {} END",
                        expr_to_sql(el)
                    )
                }
                (_, None) => format!("CASE WHEN {pred_sql} THEN {col_sql} END"),
            };
            let sql = wrap_rollup_agg(&agg.func, &inner, is_global_agg);
            return Some((
                sql,
                sources,
                vec![filtered_kind, DerivationKind::CoarserGrainRollup],
            ));
        }
        return None;
    }

    // 6b. AVG(x) recomputed from SUM(x) / NULLIF(COUNT(x), 0) on finer-grain target.
    if agg.func == "AVG" && !agg.distinct {
        if let Some(arg) = &agg.arg {
            if !ctx.target.is_aggregated {
                let (arg_sql, sources, _) = synthesize_expr(ctx, arg, None, false, false)?;
                return Some((
                    format!("AVG({arg_sql})"),
                    sources,
                    vec![DerivationKind::RatioFromAdditiveParts],
                ));
            }
            let sum_col = ctx
                .target
                .agg_col_for("SUM", false, arg_key.as_deref())
                .cloned();
            let cnt_col = ctx
                .target
                .agg_col_for("COUNT", false, arg_key.as_deref())
                .cloned();
            if let (Some(sc), Some(cc)) = (sum_col, cnt_col) {
                let sql = format!(
                    "SUM({}) / NULLIF(SUM({}), 0)",
                    quote_ident(&sc.name),
                    quote_ident(&cc.name)
                );
                return Some((
                    sql,
                    vec![sc.name, cc.name],
                    vec![
                        DerivationKind::RatioFromAdditiveParts,
                        DerivationKind::CoarserGrainRollup,
                    ],
                ));
            }
            // Precomputed AVG without additive parts at finer grain -> NonAdditiveMeasure break.
            if !ctx.same_grain {
                ctx.record_break(
                    ParityBreakKind::NonAdditiveMeasure,
                    out_col.map(str::to_string),
                    format!(
                        "cannot roll up AVG({}) without both SUM and COUNT at the finer grain",
                        expr_to_sql(arg)
                    ),
                );
                return None;
            }
        }
    }

    // 6c. COUNT(DISTINCT x): requires distinct key preserved in N (unless same grain exact match).
    if agg.distinct {
        if let Some(arg) = &agg.arg {
            if let Some(raw) = ctx.target.raw_col_for_key(&expr_key(arg)).cloned() {
                return Some((
                    format!("{}(DISTINCT {})", agg.func, quote_ident(&raw.name)),
                    vec![raw.name],
                    vec![DerivationKind::CoarserGrainRollup],
                ));
            }
        }
        ctx.record_break(
            ParityBreakKind::NonAdditiveMeasure,
            out_col.map(str::to_string),
            format!(
                "cannot recompute {} without preserving the distinct key in replacement",
                expr_to_sql(orig)
            ),
        );
        return None;
    }

    // 6d. Decomposable aggregate (reusing crate::rollups::DECOMPOSABLE).
    if DECOMPOSABLE.contains(&agg.func.as_str()) {
        if !ctx.target.is_aggregated {
            let (sql, sources, mut kinds) = match &agg.arg {
                None => (format!("{}(*)", agg.func), Vec::new(), Vec::new()),
                Some(arg) => {
                    let (a_sql, a_src, a_kinds) = synthesize_expr(ctx, arg, None, false, false)?;
                    (format!("{}({a_sql})", agg.func), a_src, a_kinds)
                }
            };
            let mut out_kinds = vec![DerivationKind::CoarserGrainRollup];
            for k in kinds.drain(..) {
                if k != DerivationKind::RenameOrCast && !out_kinds.contains(&k) {
                    out_kinds.push(k);
                }
            }
            return Some((sql, sources, out_kinds));
        }
        if let Some(tc) = ctx
            .target
            .agg_col_for(&agg.func, false, arg_key.as_deref())
            .cloned()
        {
            let col_sql = quote_ident(&tc.name);
            let sql = if ctx.same_grain {
                col_sql
            } else {
                wrap_rollup_agg(&agg.func, &col_sql, is_global_agg)
            };
            return Some((sql, vec![tc.name], vec![DerivationKind::CoarserGrainRollup]));
        }
        return None;
    }

    // 6e. Non-additive aggregates (MEDIAN, percentiles, STDDEV, etc.).
    if NON_ADDITIVE_AGGREGATES.contains(&agg.func.as_str()) {
        if !ctx.target.is_aggregated {
            if let Some(arg) = &agg.arg {
                let (a_sql, sources, _) = synthesize_expr(ctx, arg, None, false, false)?;
                return Some((
                    format!("{}({a_sql})", agg.func),
                    sources,
                    vec![DerivationKind::RenameOrCast],
                ));
            }
        }
        ctx.record_break(
            ParityBreakKind::NonAdditiveMeasure,
            out_col.map(str::to_string),
            format!(
                "non-additive aggregate '{}' cannot be rolled up from an aggregated replacement",
                agg.func
            ),
        );
        return None;
    }

    None
}

fn wrap_rollup_agg(orig_func: &str, inner_sql: &str, is_global_agg: bool) -> String {
    match orig_func {
        "COUNT" if is_global_agg => format!("COALESCE(SUM({inner_sql}), 0)"),
        "COUNT" => format!("SUM({inner_sql})"),
        other => format!("{other}({inner_sql})"),
    }
}

fn synthesize_scalar_recursive(
    ctx: &mut SynthCtx<'_>,
    e: &Expr,
    allow_agg: bool,
    is_global_agg: bool,
) -> Option<SynthOut> {
    match e {
        Expr::Literal(_) => Some((expr_to_sql(e), Vec::new(), Vec::new())),
        Expr::UnaryOp { op, expr: inner } => {
            let (s, src, kinds) = synthesize_expr(ctx, inner, None, allow_agg, is_global_agg)?;
            let op_str = match op {
                UnaryOperator::Plus => "+",
                UnaryOperator::Minus => "-",
                UnaryOperator::Not => "NOT ",
                UnaryOperator::BitNot => "~",
            };
            Some((format!("{op_str}{s}"), src, kinds))
        }
        Expr::BinaryOp { left, op, right } => {
            let l = synthesize_expr(ctx, left, None, allow_agg, is_global_agg)?;
            let r = synthesize_expr(ctx, right, None, allow_agg, is_global_agg)?;
            let mut src = l.1;
            src.extend(r.1);
            let mut kinds = l.2;
            for k in r.2 {
                if !kinds.contains(&k) {
                    kinds.push(k);
                }
            }
            let ls = if needs_parens(left, *op) {
                format!("({})", l.0)
            } else {
                l.0
            };
            let rs = if needs_parens(right, *op) {
                format!("({})", r.0)
            } else {
                r.0
            };
            Some((format!("{ls} {} {rs}", op.as_str()), src, kinds))
        }
        Expr::IsNull {
            expr: inner,
            negated,
        } => {
            let (s, src, kinds) = synthesize_expr(ctx, inner, None, allow_agg, is_global_agg)?;
            let kw = if *negated { "IS NOT NULL" } else { "IS NULL" };
            Some((format!("{s} {kw}"), src, kinds))
        }
        Expr::InList {
            expr: inner,
            list,
            negated,
        } => {
            let (s, mut src, mut kinds) =
                synthesize_expr(ctx, inner, None, allow_agg, is_global_agg)?;
            let mut items = Vec::new();
            for item in list {
                let (is, isrc, ik) = synthesize_expr(ctx, item, None, allow_agg, is_global_agg)?;
                items.push(is);
                src.extend(isrc);
                for k in ik {
                    if !kinds.contains(&k) {
                        kinds.push(k);
                    }
                }
            }
            let kw = if *negated { "NOT IN" } else { "IN" };
            Some((format!("{s} {kw} ({})", items.join(", ")), src, kinds))
        }
        Expr::Between {
            expr: inner,
            negated,
            low,
            high,
        } => {
            let (s, mut src, mut kinds) =
                synthesize_expr(ctx, inner, None, allow_agg, is_global_agg)?;
            let (lo, lsrc, lk) = synthesize_expr(ctx, low, None, allow_agg, is_global_agg)?;
            let (hi, hsrc, hk) = synthesize_expr(ctx, high, None, allow_agg, is_global_agg)?;
            src.extend(lsrc);
            src.extend(hsrc);
            for k in lk.into_iter().chain(hk) {
                if !kinds.contains(&k) {
                    kinds.push(k);
                }
            }
            let kw = if *negated { "NOT BETWEEN" } else { "BETWEEN" };
            Some((format!("{s} {kw} {lo} AND {hi}"), src, kinds))
        }
        Expr::Case {
            operand,
            branches,
            else_result,
        } => {
            let mut src = Vec::new();
            let mut kinds = Vec::new();
            let op_sql = match operand {
                Some(op) => {
                    let (s, os, ok) = synthesize_expr(ctx, op, None, allow_agg, is_global_agg)?;
                    src.extend(os);
                    kinds.extend(ok);
                    format!(" {s}")
                }
                None => String::new(),
            };
            let mut parts = Vec::new();
            for b in branches {
                let (c, cs, ck) =
                    synthesize_expr(ctx, &b.condition, None, allow_agg, is_global_agg)?;
                let (r, rs, rk) = synthesize_expr(ctx, &b.result, None, allow_agg, is_global_agg)?;
                src.extend(cs);
                src.extend(rs);
                for k in ck.into_iter().chain(rk) {
                    if !kinds.contains(&k) {
                        kinds.push(k);
                    }
                }
                parts.push(format!("WHEN {c} THEN {r}"));
            }
            let el_sql = match else_result {
                Some(el) => {
                    let (s, es, ek) = synthesize_expr(ctx, el, None, allow_agg, is_global_agg)?;
                    src.extend(es);
                    for k in ek {
                        if !kinds.contains(&k) {
                            kinds.push(k);
                        }
                    }
                    format!(" ELSE {s}")
                }
                None => String::new(),
            };
            Some((
                format!("CASE{op_sql} {}{el_sql} END", parts.join(" ")),
                src,
                kinds,
            ))
        }
        Expr::Function(f) if f.over.is_none() && !is_agg_name(&f.upper_name()) => {
            let fname = f.upper_name();
            let allowed = matches!(
                fname.as_str(),
                "COALESCE"
                    | "IFNULL"
                    | "NULLIF"
                    | "IF"
                    | "ABS"
                    | "ROUND"
                    | "FLOOR"
                    | "CEIL"
                    | "CEILING"
                    | "UPPER"
                    | "LOWER"
                    | "TRIM"
                    | "LENGTH"
                    | "DATE_TRUNC"
                    | "DATETIME_TRUNC"
                    | "TIMESTAMP_TRUNC"
                    | "CONCAT"
            );
            if !allowed {
                return None;
            }
            let mut args_sql = Vec::new();
            let mut src = Vec::new();
            let mut kinds = Vec::new();
            for (idx, a) in f.args.iter().enumerate() {
                let FunctionArg::Expr(ae) = a else {
                    return None;
                };
                // Preserve date-part bare identifiers like MONTH, DAY, YEAR.
                if idx == 1 && fname.ends_with("_TRUNC") {
                    args_sql.push(expr_to_sql(ae));
                    continue;
                }
                let (s, asrc, ak) = synthesize_expr(ctx, ae, None, allow_agg, is_global_agg)?;
                args_sql.push(s);
                src.extend(asrc);
                for k in ak {
                    if !kinds.contains(&k) {
                        kinds.push(k);
                    }
                }
            }
            if kinds.is_empty() && !src.is_empty() {
                kinds.push(DerivationKind::RenameOrCast);
            }
            Some((format!("{fname}({})", args_sql.join(", ")), src, kinds))
        }
        _ => None,
    }
}

fn needs_parens(child: &Expr, parent_op: BinaryOperator) -> bool {
    matches!(child.unnested(), Expr::BinaryOp { op, .. } if op.precedence() < parent_op.precedence())
}

fn classify_missing_column(ctx: &mut SynthCtx<'_>, col: &LegacyCol) {
    // Check for same-named column in target with different formula -> FormulaDrift.
    if let Some(tc) = ctx.target.col_by_name(&col.name) {
        if tc.norm_key != expr_key(&col.norm_expr) {
            ctx.record_break(
                ParityBreakKind::FormulaDrift,
                Some(col.name.clone()),
                format!(
                    "column '{}' differs between legacy ('{}') and replacement ('{}')",
                    col.name,
                    expr_to_sql(&col.norm_expr),
                    expr_to_sql(&tc.norm_expr)
                ),
            );
            return;
        }
    }
    // Check if column contains non-additive measure when we haven't already reported it.
    if let Some(agg) = parse_agg_info(&col.norm_expr) {
        if (agg.distinct
            || NON_ADDITIVE_AGGREGATES.contains(&agg.func.as_str())
            || agg.func == "AVG")
            && ctx.target.is_aggregated
        {
            if !ctx.breaks.iter().any(|b| {
                b.kind == ParityBreakKind::NonAdditiveMeasure
                    && b.column.as_deref() == Some(&col.name)
            }) {
                ctx.record_break(
                    ParityBreakKind::NonAdditiveMeasure,
                    Some(col.name.clone()),
                    format!(
                        "measure '{}' ({}) is non-additive and cannot be reconstructed from replacement",
                        col.name,
                        expr_to_sql(&col.norm_expr)
                    ),
                );
            }
            return;
        }
    }
    // Check if already reported as LostGrain or NonAdditiveMeasure for this column.
    if ctx
        .breaks
        .iter()
        .any(|b| b.column.as_deref() == Some(&col.name))
    {
        return;
    }
    ctx.record_break(
        ParityBreakKind::MissingColumn,
        Some(col.name.clone()),
        format!(
            "legacy column '{}' ('{}') cannot be derived from replacement columns",
            col.name,
            expr_to_sql(&col.norm_expr)
        ),
    );
}

fn derivation_detail(kind: DerivationKind, col: &str, sources: &[String]) -> String {
    let src_list = if sources.is_empty() {
        "replacement".to_string()
    } else {
        sources.join(", ")
    };
    match kind {
        DerivationKind::RenameOrCast => format!("derived '{col}' from {src_list} via rename/cast"),
        DerivationKind::FilteredAtomicMeasure => {
            format!("recomputed filtered measure '{col}' from {src_list}")
        }
        DerivationKind::RatioFromAdditiveParts => {
            format!("recomputed ratio/average '{col}' from additive parts ({src_list})")
        }
        DerivationKind::OneHot => {
            format!("mapped categorical/one-hot column '{col}' via {src_list}")
        }
        DerivationKind::RowFamilySlice => {
            format!("sliced discriminator/row_family column '{col}' via {src_list}")
        }
        DerivationKind::CoarserGrainRollup => {
            format!("rolled up decomposable measure '{col}' from {src_list}")
        }
        DerivationKind::ScopeFilter => format!("narrowed scope for '{col}' from {src_list}"),
    }
}

// ================================================================================ reconciliation SQL

fn build_reconciliation_sql(
    projected_legacy_sql: &str,
    inlined_v_sql: &str,
    masked_columns: &[String],
    legacy_group_keys: &[Expr],
    reconcile: Option<&kumosql_prover::ReconcileOptions>,
    unknown: &mut Vec<String>,
) -> Option<String> {
    if let Some(options) = reconcile.filter(|o| !o.key.is_empty() || o.tolerance.is_some()) {
        return match kumosql_prover::build_reconcile_sql(
            projected_legacy_sql,
            inlined_v_sql,
            options,
        ) {
            Ok(out) => Some(out.sql),
            Err(e) => {
                unknown.push(format!("reconciliation SQL options were not applied: {e}"));
                None
            }
        };
    }
    let sql = if !legacy_group_keys.is_empty() {
        let key_names: Vec<String> = legacy_group_keys
            .iter()
            .filter_map(|k| k.implicit_name().map(|s| s.to_lowercase()))
            .filter(|n| masked_columns.contains(n))
            .collect();
        if !key_names.is_empty() {
            let on_clause = key_names
                .iter()
                .map(|k| {
                    let qk = quote_ident(k);
                    format!("(l.{qk} = r.{qk} OR (l.{qk} IS NULL AND r.{qk} IS NULL))")
                })
                .collect::<Vec<_>>()
                .join(" AND ");
            let col_cmp = masked_columns
                .iter()
                .filter(|c| !key_names.contains(c))
                .map(|c| {
                    let qc = quote_ident(c);
                    format!("(l.{qc} = r.{qc} OR (l.{qc} IS NULL AND r.{qc} IS NULL))")
                })
                .collect::<Vec<_>>();
            let mismatch_expr = if col_cmp.is_empty() {
                "FALSE".to_string()
            } else {
                format!("NOT ({})", col_cmp.join(" AND "))
            };
            let proj = masked_columns
                .iter()
                .map(|c| quote_ident(c))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "SELECT COUNTIF(l.__kumo_in IS NOT NULL AND r.__kumo_in IS NULL) AS rows_only_legacy, COUNTIF(l.__kumo_in IS NULL AND r.__kumo_in IS NOT NULL) AS rows_only_candidate, COUNTIF(l.__kumo_in IS NOT NULL AND r.__kumo_in IS NOT NULL AND ({mismatch_expr})) AS mismatched_rows FROM (SELECT 1 AS __kumo_in, {proj} FROM ({projected_legacy_sql}) AS __kumo_l_src) AS l FULL OUTER JOIN (SELECT 1 AS __kumo_in, {proj} FROM ({inlined_v_sql}) AS __kumo_r_src) AS r ON {on_clause}"
            )
        } else {
            bag_reconciliation_sql(projected_legacy_sql, inlined_v_sql)
        }
    } else {
        bag_reconciliation_sql(projected_legacy_sql, inlined_v_sql)
    };
    let sql = match reconcile.and_then(|o| o.snapshot.as_ref()) {
        Some(pin) => match pin.pin_query(&sql) {
            Ok(pinned) => format!("-- snapshot: {}\n{}", pin.clause(), pinned.sql),
            Err(e) => {
                unknown.push(format!("reconciliation SQL options were not applied: {e}"));
                return None;
            }
        },
        None => sql,
    };

    if kumosql_sql::validate_readonly_query(&sql).is_ok() {
        Some(sql)
    } else {
        unknown.push("generated reconciliation SQL failed read-only validation".into());
        None
    }
}

fn bag_reconciliation_sql(legacy_sql: &str, candidate_sql: &str) -> String {
    format!(
        "SELECT COUNTIF(COALESCE(left_counts.row_count, 0) != COALESCE(right_counts.row_count, 0)) = 0 AS equivalent, SUM(GREATEST(COALESCE(left_counts.row_count, 0) - COALESCE(right_counts.row_count, 0), 0)) AS legacy_only_rows, SUM(GREATEST(COALESCE(right_counts.row_count, 0) - COALESCE(left_counts.row_count, 0), 0)) AS candidate_only_rows FROM (SELECT TO_JSON_STRING(left_row) AS row_signature, FORMAT('%T', left_row) AS row_typed, COUNT(*) AS row_count FROM ({legacy_sql}) AS left_row GROUP BY row_signature, row_typed) AS left_counts FULL OUTER JOIN (SELECT TO_JSON_STRING(right_row) AS row_signature, FORMAT('%T', right_row) AS row_typed, COUNT(*) AS row_count FROM ({candidate_sql}) AS right_row GROUP BY row_signature, row_typed) AS right_counts USING (row_signature, row_typed)"
    )
}

// ================================================================================ tests

#[cfg(test)]
mod tests {
    use super::*;
    use kumosql_prover::TableSchema;

    fn single(name: &str, sql: &str) -> ParityTarget {
        ParityTarget::Single {
            name: name.into(),
            sql: sql.into(),
        }
    }

    fn req(legacy_sql: &str, target: ParityTarget) -> ParityRequest {
        ParityRequest {
            legacy_sql: legacy_sql.into(),
            target,
            column_mask: None,
            schema: None,
            same_tie_breaking: false,
            congruence: false,
            shared_choice: false,
            admission: AssumptionPolicy::default(),
            reconcile: None,
        }
    }

    fn assert_all_generated_sql_readonly(report: &ParityReport) {
        if let Some(sql) = &report.reconciliation_sql {
            kumosql_sql::validate_readonly_query(sql)
                .unwrap_or_else(|e| panic!("reconciliation_sql invalid: {e}\n{sql}"));
        }
        for check in &report.assumption_sql {
            assert!(check.validated_readonly, "{}", check.sql);
            kumosql_sql::validate_readonly_query(&check.sql)
                .unwrap_or_else(|e| panic!("assumption_sql invalid: {e}\n{}", check.sql));
        }
    }

    #[test]
    fn renames_and_compatible_casts() {
        let r = check_semantic_parity(&req(
            "SELECT order_id, amount AS net_sales FROM orders",
            single(
                "orders_mart",
                "SELECT order_id, amount AS gross_sales FROM orders",
            ),
        ));
        assert_all_generated_sql_readonly(&r);
        assert_eq!(r.status, ParityStatus::Equivalent, "{r:#?}");
        assert!(r
            .derivations
            .iter()
            .any(|d| d.kind == DerivationKind::RenameOrCast));
        assert!(r
            .derivation_sql
            .as_deref()
            .unwrap()
            .contains("gross_sales AS net_sales"));

        let cast_r = check_semantic_parity(&req(
            "SELECT order_id, CAST(amount AS FLOAT64) AS net_sales FROM orders",
            single(
                "orders_mart",
                "SELECT order_id, amount AS raw_amount FROM orders",
            ),
        ));
        assert_all_generated_sql_readonly(&cast_r);
        // `CAST` is proven equivalent on successful runs, but default admission refuses
        // the unmodeled failed-cast error scope, so status is honestly ParityWithAssumptions.
        assert_eq!(
            cast_r.status,
            ParityStatus::ParityWithAssumptions,
            "{cast_r:#?}"
        );
        assert_eq!(cast_r.proof_status.as_deref(), Some("proven"));
        assert_eq!(cast_r.admission_permitted, Some(false));
        assert!(cast_r.reconciliation_sql.is_some());
        assert!(cast_r
            .derivation_sql
            .as_deref()
            .unwrap()
            .contains("CAST(raw_amount AS FLOAT64) AS net_sales"));
    }

    #[test]
    fn reconcile_options_change_only_the_reconciliation_sql() {
        let base = req(
            "SELECT order_id, CAST(amount AS FLOAT64) AS net_sales FROM orders",
            single(
                "orders_mart",
                "SELECT order_id, amount AS raw_amount FROM orders",
            ),
        );
        let plain = check_semantic_parity(&base);
        let plain_sql = plain.reconciliation_sql.clone().unwrap();
        // The default and an options value that asks for nothing are the same text.
        let mut again = base.clone();
        again.reconcile = Some(kumosql_prover::ReconcileOptions::default());
        let same = check_semantic_parity(&again).reconciliation_sql.unwrap();
        assert_eq!(same, plain_sql);

        let mut pinned = base.clone();
        pinned.reconcile = Some(kumosql_prover::ReconcileOptions {
            snapshot: Some(kumosql_prover::SnapshotPin::parse("2026-03-01").unwrap()),
            key: vec!["order_id".into()],
            tolerance: Some(kumosql_prover::NumericTolerance::parse("rel:1e-6").unwrap()),
            column_types: [("net_sales".to_string(), "FLOAT64".to_string())].into(),
            ..Default::default()
        });
        let report = check_semantic_parity(&pinned);
        assert_all_generated_sql_readonly(&report);
        let sql = report.reconciliation_sql.unwrap();
        assert_ne!(sql, plain_sql);
        assert!(
            sql.contains("FOR SYSTEM_TIME AS OF TIMESTAMP '2026-03-01'"),
            "{sql}"
        );
        assert!(sql.contains("-- key: `order_id`"), "{sql}");
        assert!(sql.contains("t = 1e-6, relative"), "{sql}");
        // Everything but the SQL is untouched.
        assert_eq!(report.status, plain.status);
        assert_eq!(report.derivation_sql, plain.derivation_sql);

        // Only a snapshot: the usual counts stay, with every read pinned.
        let mut snap = base.clone();
        snap.reconcile = Some(kumosql_prover::ReconcileOptions {
            snapshot: Some(kumosql_prover::SnapshotPin::parse("auto").unwrap()),
            ..Default::default()
        });
        let sql = check_semantic_parity(&snap).reconciliation_sql.unwrap();
        assert!(sql.contains("legacy_only_rows"), "{sql}");
        assert!(
            sql.contains("FOR SYSTEM_TIME AS OF CURRENT_TIMESTAMP()"),
            "{sql}"
        );

        // A key that is not an output column is reported, not guessed.
        let mut bad = base;
        bad.reconcile = Some(kumosql_prover::ReconcileOptions {
            key: vec!["nope".into()],
            ..Default::default()
        });
        let report = check_semantic_parity(&bad);
        assert!(report.reconciliation_sql.is_none());
        assert!(
            report.unknown.iter().any(|u| u.contains("not applied")),
            "{:?}",
            report.unknown
        );
    }

    #[test]
    fn unknown_for_unparseable_and_unsupported_queries() {
        let bad = check_semantic_parity(&req(
            "SELECT FROM WHERE",
            single("orders_mart", "SELECT order_id FROM orders"),
        ));
        assert_eq!(bad.status, ParityStatus::Unknown);
        assert!(!bad.unknown.is_empty());

        let star_no_schema = check_semantic_parity(&req(
            "SELECT * FROM orders",
            single("orders_mart", "SELECT order_id FROM orders"),
        ));
        assert_eq!(star_no_schema.status, ParityStatus::Unknown);
        assert!(!star_no_schema.unknown.is_empty());
    }

    #[test]
    fn filtered_atomic_measure_sum_case_and_countif() {
        let r = check_semantic_parity(&req(
            "SELECT sales_region, SUM(CASE WHEN status = 'completed' THEN net_sales END) AS completed_sales FROM orders GROUP BY sales_region",
            single(
                "orders_by_status",
                "SELECT sales_region, status, SUM(net_sales) AS net_sales FROM orders GROUP BY sales_region, status",
            ),
        ));
        assert_all_generated_sql_readonly(&r);
        assert!(
            matches!(
                r.status,
                ParityStatus::Equivalent | ParityStatus::ParityWithAssumptions
            ),
            "{r:#?}"
        );
        assert!(r
            .derivations
            .iter()
            .any(|d| d.kind == DerivationKind::FilteredAtomicMeasure));
        assert!(r.derivation_sql.is_some());

        let countif_r = check_semantic_parity(&req(
            "SELECT sales_region, COUNTIF(status = 'completed') AS completed_orders FROM orders GROUP BY sales_region",
            single(
                "orders_by_status",
                "SELECT sales_region, status, COUNT(*) AS order_count FROM orders GROUP BY sales_region, status",
            ),
        ));
        assert_all_generated_sql_readonly(&countif_r);
        assert!(
            matches!(
                countif_r.status,
                ParityStatus::Equivalent | ParityStatus::ParityWithAssumptions
            ),
            "{countif_r:#?}"
        );
        assert!(countif_r
            .derivations
            .iter()
            .any(|d| d.kind == DerivationKind::FilteredAtomicMeasure));
    }

    #[test]
    fn ratio_recomputed_from_additive_parts() {
        let r = check_semantic_parity(&req(
            "SELECT sales_region, SUM(net_sales) / NULLIF(SUM(units), 0) AS avg_unit_price FROM orders GROUP BY sales_region",
            single(
                "orders_daily",
                "SELECT sales_region, order_date, SUM(net_sales) AS total_sales, SUM(units) AS total_units FROM orders GROUP BY sales_region, order_date",
            ),
        ));
        assert_all_generated_sql_readonly(&r);
        assert!(
            matches!(
                r.status,
                ParityStatus::Equivalent | ParityStatus::ParityWithAssumptions
            ),
            "{r:#?}"
        );
        assert!(r
            .derivations
            .iter()
            .any(|d| d.kind == DerivationKind::RatioFromAdditiveParts));
        let sql = r.derivation_sql.as_deref().unwrap();
        assert!(
            sql.contains("SUM(total_sales) / NULLIF(SUM(total_units), 0)"),
            "{sql}"
        );
    }

    #[test]
    fn categorical_and_one_hot_both_directions() {
        // Categorical -> one-hot (exact).
        let to_oh = check_semantic_parity(&req(
            "SELECT order_id, IF(channel = 'web', 1, 0) AS is_web, IF(channel = 'store', 1, 0) AS is_store FROM orders",
            single("orders_cat", "SELECT order_id, channel FROM orders"),
        ));
        assert_all_generated_sql_readonly(&to_oh);
        assert_eq!(to_oh.status, ParityStatus::Equivalent, "{to_oh:#?}");
        assert!(to_oh
            .derivations
            .iter()
            .any(|d| d.kind == DerivationKind::OneHot));

        // One-hot -> categorical (assumes mutually exclusive and exhaustive indicators).
        let from_oh = check_semantic_parity(&req(
            "SELECT order_id, channel FROM orders",
            single(
                "orders_onehot",
                "SELECT order_id, IF(channel = 'web', 1, 0) AS is_web, IF(channel = 'store', 1, 0) AS is_store FROM orders",
            ),
        ));
        assert_all_generated_sql_readonly(&from_oh);
        assert_eq!(
            from_oh.status,
            ParityStatus::ParityWithAssumptions,
            "{from_oh:#?}"
        );
        assert!(from_oh
            .derivations
            .iter()
            .any(|d| d.kind == DerivationKind::OneHot));
        assert!(from_oh
            .assumptions
            .iter()
            .any(|a| a.contains("mutually exclusive")));
        assert!(!from_oh.assumption_sql.is_empty());
        assert!(from_oh.reconciliation_sql.is_some());
    }

    #[test]
    fn row_family_discriminator_slicing() {
        let r = check_semantic_parity(&req(
            "SELECT sales_region, SUM(net_sales) AS net_sales FROM orders WHERE row_family = 'retail' GROUP BY sales_region",
            single(
                "orders_unified",
                "SELECT sales_region, row_family, SUM(net_sales) AS net_sales FROM orders GROUP BY sales_region, row_family",
            ),
        ));
        assert_all_generated_sql_readonly(&r);
        assert!(
            matches!(
                r.status,
                ParityStatus::Equivalent | ParityStatus::ParityWithAssumptions
            ),
            "{r:#?}"
        );
        assert!(r
            .derivations
            .iter()
            .any(|d| d.kind == DerivationKind::RowFamilySlice));
        assert!(r
            .derivation_sql
            .as_deref()
            .unwrap()
            .contains("row_family = 'retail'"));

        // Pivoted family columns -> single family slice.
        let pivoted = check_semantic_parity(&req(
            "SELECT sales_region, SUM(net_sales) AS net_sales FROM orders WHERE row_family = 'retail' GROUP BY sales_region",
            single(
                "orders_pivoted",
                "SELECT sales_region, SUM(CASE WHEN row_family = 'retail' THEN net_sales END) AS retail_sales, SUM(CASE WHEN row_family = 'wholesale' THEN net_sales END) AS wholesale_sales FROM orders GROUP BY sales_region",
            ),
        ));
        assert_all_generated_sql_readonly(&pivoted);
        assert_eq!(
            pivoted.status,
            ParityStatus::ParityWithAssumptions,
            "{pivoted:#?}"
        );
        assert!(pivoted
            .derivations
            .iter()
            .any(|d| d.kind == DerivationKind::RowFamilySlice));
    }

    #[test]
    fn coarser_grain_additive_rollup() {
        let r = check_semantic_parity(&req(
            "SELECT sales_region, SUM(net_sales) AS net_sales, COUNT(*) AS order_count FROM orders GROUP BY sales_region",
            single(
                "orders_daily",
                "SELECT sales_region, order_date, SUM(net_sales) AS net_sales, COUNT(*) AS order_count FROM orders GROUP BY sales_region, order_date",
            ),
        ));
        assert_all_generated_sql_readonly(&r);
        assert!(
            matches!(
                r.status,
                ParityStatus::Equivalent | ParityStatus::ParityWithAssumptions
            ),
            "{r:#?}"
        );
        assert!(r
            .derivations
            .iter()
            .any(|d| d.kind == DerivationKind::CoarserGrainRollup));
        let sql = r.derivation_sql.as_deref().unwrap();
        assert!(sql.contains("SUM(net_sales)"), "{sql}");
        assert!(sql.contains("SUM(order_count)"), "{sql}");
    }

    #[test]
    fn scope_filtering_broader_target_narrowed_to_legacy() {
        let r = check_semantic_parity(&req(
            "SELECT order_id, net_sales FROM orders WHERE country = 'US' AND status = 'paid'",
            single(
                "orders_us",
                "SELECT order_id, country, status, net_sales FROM orders WHERE country = 'US'",
            ),
        ));
        assert_all_generated_sql_readonly(&r);
        assert_eq!(r.status, ParityStatus::Equivalent, "{r:#?}");
        assert!(r
            .derivations
            .iter()
            .any(|d| d.kind == DerivationKind::ScopeFilter));
        let sql = r.derivation_sql.as_deref().unwrap();
        assert!(sql.contains("status = 'paid'"), "{sql}");
        assert!(!sql.contains("country = 'US'"), "{sql}");
    }

    #[test]
    fn detects_all_five_break_kinds() {
        // 1. LostGrain
        let lost_grain = check_semantic_parity(&req(
            "SELECT sales_region, store_id, SUM(net_sales) AS net_sales FROM orders GROUP BY sales_region, store_id",
            single(
                "orders_region",
                "SELECT sales_region, SUM(net_sales) AS net_sales FROM orders GROUP BY sales_region",
            ),
        ));
        assert_eq!(lost_grain.status, ParityStatus::Broken, "{lost_grain:#?}");
        assert!(lost_grain
            .breaks
            .iter()
            .any(|b| b.kind == ParityBreakKind::LostGrain));

        // 2. NonAdditiveMeasure (COUNT(DISTINCT customer_id) without distinct key)
        let non_add = check_semantic_parity(&req(
            "SELECT sales_region, COUNT(DISTINCT customer_id) AS unique_customers FROM orders GROUP BY sales_region",
            single(
                "orders_daily",
                "SELECT sales_region, order_date, COUNT(DISTINCT customer_id) AS unique_customers FROM orders GROUP BY sales_region, order_date",
            ),
        ));
        assert_eq!(non_add.status, ParityStatus::Broken, "{non_add:#?}");
        assert!(non_add
            .breaks
            .iter()
            .any(|b| b.kind == ParityBreakKind::NonAdditiveMeasure));

        // 3. LostRows
        let lost_rows = check_semantic_parity(&req(
            "SELECT order_id, net_sales FROM orders",
            single(
                "orders_us",
                "SELECT order_id, net_sales FROM orders WHERE country = 'US'",
            ),
        ));
        assert_eq!(lost_rows.status, ParityStatus::Broken, "{lost_rows:#?}");
        assert!(lost_rows
            .breaks
            .iter()
            .any(|b| b.kind == ParityBreakKind::LostRows));

        // 4. FormulaDrift
        let drift = check_semantic_parity(&req(
            "SELECT order_id, gross_sales - discount AS net_sales FROM orders",
            single(
                "orders_mart",
                "SELECT order_id, gross_sales - tax AS net_sales FROM orders",
            ),
        ));
        assert_eq!(drift.status, ParityStatus::Broken, "{drift:#?}");
        assert!(drift
            .breaks
            .iter()
            .any(|b| b.kind == ParityBreakKind::FormulaDrift));

        // 5. MissingColumn
        let missing = check_semantic_parity(&req(
            "SELECT order_id, net_sales, promo_code FROM orders",
            single("orders_mart", "SELECT order_id, net_sales FROM orders"),
        ));
        assert_eq!(missing.status, ParityStatus::Broken, "{missing:#?}");
        assert!(missing
            .breaks
            .iter()
            .any(|b| b.kind == ParityBreakKind::MissingColumn
                && b.column.as_deref() == Some("promo_code")));
    }

    fn parity(legacy: &str, replacement: &str) -> ParityReport {
        let report = check_semantic_parity(&req(legacy, single("orders_mart", replacement)));
        assert_all_generated_sql_readonly(&report);
        report
    }

    const PAID: &str = "SELECT order_id, amount FROM orders WHERE status = 'paid'";
    const TOTALS: &str =
        "SELECT customer_id, SUM(amount) AS total FROM orders GROUP BY customer_id";
    const PAID_TOTALS: &str = "SELECT customer_id, SUM(amount) AS total FROM orders WHERE status = 'paid' GROUP BY customer_id";

    #[test]
    fn filters_grain_and_formulas_inside_ctes_and_subqueries_are_seen() {
        let cte_filter = format!("WITH paid AS ({PAID}) SELECT order_id, amount FROM paid");
        let sub_filter = format!("SELECT order_id, amount FROM ({PAID}) AS paid");
        let cte_totals = format!("WITH totals AS ({TOTALS}) SELECT customer_id, total FROM totals");
        let sub_totals = format!("SELECT customer_id, total FROM ({TOTALS}) AS totals");
        let filtered_then_grouped = "WITH paid AS (SELECT customer_id, amount FROM orders WHERE status = 'paid') SELECT customer_id, SUM(amount) AS total FROM paid GROUP BY customer_id";
        for (legacy, replacement) in [
            (cte_filter.as_str(), PAID),
            (sub_filter.as_str(), PAID),
            (PAID, cte_filter.as_str()),
            (cte_totals.as_str(), TOTALS),
            (sub_totals.as_str(), TOTALS),
            (TOTALS, cte_totals.as_str()),
            (filtered_then_grouped, PAID_TOTALS),
        ] {
            let r = parity(legacy, replacement);
            // Proven; the default policy may still hold back the runtime-error caveat.
            assert!(
                matches!(
                    r.status,
                    ParityStatus::Equivalent | ParityStatus::ParityWithAssumptions
                ),
                "{legacy}: {r:#?}"
            );
            assert_eq!(
                r.proof_status.as_deref(),
                Some("proven"),
                "{legacy}: {r:#?}"
            );
            assert!(r.breaks.is_empty(), "{legacy}: {r:#?}");
        }
    }

    #[test]
    fn a_nested_join_the_prover_proves_is_not_broken() {
        let joined = "SELECT c.segment, COUNT(*) AS n FROM orders AS o JOIN customers AS c ON o.customer_id = c.customer_id WHERE o.status = 'paid' GROUP BY c.segment";
        let nested = "WITH j AS (SELECT c.segment FROM orders AS o JOIN customers AS c ON o.customer_id = c.customer_id WHERE o.status = 'paid') SELECT segment, COUNT(*) AS n FROM j GROUP BY segment";
        for legacy in [joined, nested] {
            let r = parity(legacy, joined);
            assert_eq!(r.status, ParityStatus::Equivalent, "{legacy}: {r:#?}");
        }
    }

    #[test]
    fn a_different_nested_query_is_broken_with_a_counterexample() {
        let cte_filter = format!("WITH paid AS ({PAID}) SELECT order_id, amount FROM paid");
        let sub_totals = format!("SELECT customer_id, total FROM ({TOTALS}) AS totals");
        for (legacy, replacement) in [
            (
                cte_filter.as_str(),
                "SELECT order_id, amount FROM orders WHERE status = 'refunded'",
            ),
            (cte_filter.as_str(), "SELECT order_id, amount FROM orders"),
            (
                sub_totals.as_str(),
                "SELECT customer_id, MAX(amount) AS total FROM orders GROUP BY customer_id",
            ),
        ] {
            let r = parity(legacy, replacement);
            assert_eq!(r.status, ParityStatus::Broken, "{legacy}: {r:#?}");
            assert!(!r.breaks.is_empty(), "{r:#?}");
            assert!(r.counterexample.is_some(), "{legacy}: {r:#?}");
            assert!(r.reconciliation_sql.is_some(), "{legacy}: {r:#?}");
        }
    }

    #[test]
    fn a_suspected_difference_nobody_demonstrates_is_unproven_with_its_check() {
        // Equal predicates the prover has no rule for, alone and behind a nested join.
        for (legacy, replacement) in [
            (
                "SELECT order_id FROM orders WHERE REGEXP_CONTAINS(status, 'a|b')",
                "SELECT order_id FROM orders WHERE REGEXP_CONTAINS(status, 'b|a')",
            ),
            (
                "WITH j AS (SELECT o.order_id FROM orders AS o JOIN customers AS c ON o.customer_id = c.customer_id WHERE REGEXP_CONTAINS(c.segment, 'a|b')) SELECT order_id FROM j",
                "SELECT o.order_id FROM orders AS o JOIN customers AS c ON o.customer_id = c.customer_id WHERE REGEXP_CONTAINS(c.segment, 'b|a')",
            ),
        ] {
            let r = parity(legacy, replacement);
            assert_eq!(r.status, ParityStatus::Unproven, "{legacy}: {r:#?}");
            assert!(r.counterexample.is_none(), "{r:#?}");
            assert_eq!(r.admission_permitted, Some(false));
            assert!(r.unknown_reason.is_some(), "{r:#?}");
            assert!(r.unknown.iter().any(|u| u.contains("unproven")), "{r:#?}");
            assert!(r.reconciliation_sql.is_some(), "{legacy}: {r:#?}");
        }
    }

    #[test]
    fn equal_queries_that_read_other_columns_are_not_broken() {
        for (legacy, replacement) in [
            (
                "SELECT order_id FROM orders WHERE LENGTH(status) >= 0 OR status IS NULL",
                "SELECT order_id FROM orders",
            ),
            (
                "SELECT customer_id, SUM(amount + 0 * LENGTH(COALESCE(status, ''))) AS total FROM orders GROUP BY customer_id",
                TOTALS,
            ),
            (
                "SELECT customer_id, SUM(amount) AS total FROM orders GROUP BY customer_id, 0 * LENGTH(COALESCE(status, ''))",
                TOTALS,
            ),
        ] {
            let r = parity(legacy, replacement);
            assert_ne!(r.status, ParityStatus::Broken, "{legacy}: {r:#?}");
            assert!(r.reconciliation_sql.is_some(), "{legacy}: {r:#?}");
        }
    }

    #[test]
    fn an_undecided_star_still_gets_its_check() {
        let star = |fact: &str| ParityTarget::Star {
            fact_name: "fact_orders".into(),
            fact_sql: fact.into(),
            dimensions: vec![StarDimension {
                name: "dim_customers".into(),
                sql: "SELECT customer_id, segment FROM customers".into(),
                join_keys: vec![("customer_id".into(), "customer_id".into())],
                join_one: true,
            }],
        };
        let plain = "SELECT order_id, customer_id, amount FROM orders";
        let union = "SELECT order_id, customer_id, amount FROM orders UNION ALL SELECT order_id, customer_id, amount FROM old_orders";
        let joined = "SELECT o.order_id, c.segment, o.note FROM orders AS o JOIN customers AS c ON o.customer_id = c.customer_id";
        for (legacy, fact) in [
            (format!("{joined} ORDER BY o.order_id LIMIT 5"), plain),
            (joined.to_string(), union),
        ] {
            let r = check_semantic_parity(&req(&legacy, star(fact)));
            assert_all_generated_sql_readonly(&r);
            assert_eq!(r.status, ParityStatus::Unknown, "{r:#?}");
            let sql = r.reconciliation_sql.as_deref().expect("a check");
            assert!(
                sql.contains("LEFT JOIN") && sql.contains("segment"),
                "{sql}"
            );
            assert!(
                r.unknown.iter().any(|u| u.contains("not compared: note")),
                "{r:#?}"
            );
        }
    }

    #[test]
    fn an_undecided_pair_still_gets_its_check() {
        let r = parity(
            "SELECT order_id FROM orders LIMIT 5",
            "SELECT order_id FROM orders",
        );
        assert_eq!(r.status, ParityStatus::Unknown, "{r:#?}");
        assert!(r.reconciliation_sql.is_some(), "{r:#?}");
    }

    #[test]
    fn column_mask_ignores_dead_legacy_columns() {
        let mut r = req(
            "SELECT order_id, net_sales, dead_legacy_col FROM orders",
            single("orders_mart", "SELECT order_id, net_sales FROM orders"),
        );
        r.column_mask = Some(vec!["order_id".into(), "net_sales".into()]);
        let report = check_semantic_parity(&r);
        assert_all_generated_sql_readonly(&report);
        assert_eq!(report.status, ParityStatus::Equivalent, "{report:#?}");
        assert_eq!(report.masked_columns, vec!["order_id", "net_sales"]);
        assert_eq!(report.ignored_columns, vec!["dead_legacy_col"]);
    }

    #[test]
    fn star_target_with_join_one_emits_uniqueness_assumption_sql() {
        let mut schema = ProverSchema::new();
        schema.add_table(
            "orders",
            TableSchema::new(["order_id", "customer_id", "net_sales"]),
        );
        schema.add_table("customers", TableSchema::new(["customer_id", "segment"]));
        let r = ParityRequest {
            legacy_sql: "SELECT f.order_id, f.net_sales, c.segment FROM orders AS f LEFT JOIN customers AS c ON f.customer_id = c.customer_id".into(),
            target: ParityTarget::Star {
                fact_name: "orders".into(),
                fact_sql: "SELECT order_id, customer_id, net_sales FROM orders".into(),
                dimensions: vec![StarDimension {
                    name: "customers".into(),
                    sql: "SELECT customer_id, segment FROM customers".into(),
                    join_keys: vec![("customer_id".into(), "customer_id".into())],
                    join_one: true,
                }],
            },
            column_mask: None,
            schema: Some(schema),
            same_tie_breaking: false,
            congruence: false,
            shared_choice: false,
            admission: AssumptionPolicy::default(),
            reconcile: None,
        };
        let report = check_semantic_parity(&r);
        assert_all_generated_sql_readonly(&report);
        assert_eq!(
            report.status,
            ParityStatus::ParityWithAssumptions,
            "{report:#?}"
        );
        assert!(report
            .assumptions
            .iter()
            .any(|a| a.contains("join_one") && a.contains("customers")));
        assert_eq!(report.assumption_sql.len(), 1);
        assert!(report.assumption_sql[0]
            .sql
            .contains("GROUP BY customer_id HAVING COUNT(*) > 1"));
        assert!(report.reconciliation_sql.is_some());
    }

    const LATEST: &str = "latest AS (SELECT account_id, status, updated_at FROM shop.accounts QUALIFY ROW_NUMBER() OVER (PARTITION BY account_id ORDER BY updated_at) = 1)";

    fn account_model(spend_filter: &str) -> String {
        format!(
            "WITH {LATEST}, spend AS (SELECT account_id, SUM(amount) AS total FROM shop.orders WHERE {spend_filter} GROUP BY account_id) SELECT latest.account_id, latest.status, spend.total FROM latest LEFT JOIN spend ON spend.account_id = latest.account_id"
        )
    }

    fn congruent(legacy: &str, replacement: &str, shared_choice: bool) -> ParityReport {
        let mut request = req(legacy, single("account_model", replacement));
        request.congruence = true;
        request.shared_choice = shared_choice;
        check_semantic_parity(&request)
    }

    #[test]
    fn congruence_proves_a_refactor_beside_an_unchanged_unstable_clause() {
        let (legacy, edited) = (account_model("amount > 0"), account_model("0 < amount"));
        // Without the mode, the unchanged window blocks the proof.
        let plain = check_semantic_parity(&req(&legacy, single("account_model", &edited)));
        assert_eq!(plain.status, ParityStatus::Unknown, "{plain:#?}");
        assert!(plain.congruence.is_none());

        let r = congruent(&legacy, &edited, true);
        assert_eq!(r.status, ParityStatus::ParityWithAssumptions, "{r:#?}");
        assert_eq!(r.proof_status.as_deref(), Some("proven"));
        // The shared-choice premise is external: the default policy never admits it.
        assert_eq!(r.admission_permitted, Some(false));
        assert!(r
            .assumptions
            .iter()
            .any(|a| a == kumosql_prover::SHARED_CHOICE_ASSUMPTION));
        let c = r.congruence.as_ref().expect("congruence section");
        assert!(c.applied, "{c:#?}");
        assert_eq!(c.subtrees.len(), 1);
        assert_eq!(c.subtrees[0].path, "with:spend");
        assert_eq!(c.subtrees[0].status, "proven");
        assert_eq!(c.shared_nondeterminism.len(), 1);
        assert_eq!(c.shared_nondeterminism[0].location, "WITH latest");
        assert_eq!(
            c.shared_nondeterminism[0].columns,
            vec!["status".to_string()]
        );
    }

    #[test]
    fn congruence_without_the_shared_choice_falls_back_and_says_why() {
        let r = congruent(
            &account_model("amount > 0"),
            &account_model("0 < amount"),
            false,
        );
        assert_eq!(r.status, ParityStatus::Unknown, "{r:#?}");
        let c = r.congruence.as_ref().unwrap();
        assert!(!c.applied);
        assert!(c
            .fallback_reason
            .as_deref()
            .unwrap()
            .contains("shared-choice"));
        // The finding is reported even though the proof is not made.
        assert_eq!(c.shared_nondeterminism.len(), 1);
    }

    #[test]
    fn congruence_does_not_admit_a_changed_tied_window_or_an_unprovable_edit() {
        let legacy = account_model("amount > 0");
        let reordered = legacy.replace("ORDER BY updated_at)", "ORDER BY updated_at DESC)");
        for edited in [reordered, account_model("amount > 1")] {
            let r = congruent(&legacy, &edited, true);
            assert_ne!(r.proof_status.as_deref(), Some("proven"), "{r:#?}");
            assert!(!r.congruence.as_ref().unwrap().applied);
        }
    }

    #[test]
    fn an_unknown_report_says_why_and_a_decided_one_does_not() {
        let unknown = check_semantic_parity(&req(
            "SELEC order_id FROM orders",
            single("orders_mart", "SELECT order_id FROM orders"),
        ));
        assert_eq!(unknown.status, ParityStatus::Unknown, "{unknown:#?}");
        let reason = unknown.unknown_reason.as_ref().expect("a typed reason");
        assert!(!reason.location.scope.is_empty());
        assert!(!reason.resolution.detail.is_empty());
        let json = serde_json::to_value(&unknown).unwrap();
        assert!(json["unknown_reason"]["code"].is_string(), "{json}");

        let decided = check_semantic_parity(&req(
            "SELECT order_id, amount AS net_sales FROM orders",
            single(
                "orders_mart",
                "SELECT order_id, amount AS gross_sales FROM orders",
            ),
        ));
        assert!(decided.unknown_reason.is_none(), "{decided:#?}");
        assert!(serde_json::to_value(&decided)
            .unwrap()
            .get("unknown_reason")
            .is_none());
    }
    // ------------------------------------------------------------------ wildcards

    fn orders_schema() -> ProverSchema {
        let mut schema = ProverSchema::new();
        schema.add_table(
            "orders",
            TableSchema::new(["order_id", "customer_id", "amount", "secret"]),
        );
        schema.add_table("customers", TableSchema::new(["customer_id", "segment"]));
        schema
    }

    fn with_schema(mut request: ParityRequest) -> ParityRequest {
        request.schema = Some(orders_schema());
        request
    }

    fn reason_code(report: &ParityReport) -> UnknownReasonCode {
        assert_eq!(report.status, ParityStatus::Unknown, "{report:#?}");
        report.unknown_reason.as_ref().expect("a typed reason").code
    }

    fn expanded(sql: &str) -> String {
        parse_and_expand(sql, Some(&orders_schema()))
            .unwrap_or_else(|e| panic!("{e:?}"))
            .1
    }

    #[test]
    fn except_expands_to_the_schema_columns_in_schema_order() {
        assert_eq!(
            expanded("SELECT * EXCEPT (SECRET, order_id) FROM orders"),
            "SELECT customer_id, amount FROM orders"
        );
        assert_eq!(
            expanded("SELECT o.* EXCEPT (secret) FROM orders AS o"),
            "SELECT o.order_id, o.customer_id, o.amount FROM orders AS o"
        );
        // A query with no wildcard is compared as written.
        assert_eq!(
            expanded("SELECT amount FROM orders;"),
            "SELECT amount FROM orders"
        );
    }

    #[test]
    fn replace_keeps_the_column_position_and_name() {
        assert_eq!(
            expanded("SELECT * EXCEPT (secret) REPLACE (amount * 2 AS amount) FROM orders"),
            "SELECT order_id, customer_id, amount * 2 AS amount FROM orders"
        );
    }

    #[test]
    fn a_qualified_wildcard_expands_one_source_of_a_join() {
        assert_eq!(
            expanded(
                "SELECT c.*, o.* EXCEPT (secret, customer_id) FROM orders AS o JOIN customers AS c ON o.customer_id = c.customer_id"
            ),
            "SELECT c.customer_id, c.segment, o.order_id, o.amount FROM orders AS o JOIN customers AS c ON o.customer_id = c.customer_id"
        );
    }

    #[test]
    fn except_matches_the_explicit_column_list() {
        let report = check_semantic_parity(&with_schema(req(
            "SELECT * EXCEPT (secret) FROM orders",
            single(
                "orders_mart",
                "SELECT order_id, customer_id, amount FROM orders",
            ),
        )));
        assert_eq!(report.status, ParityStatus::Equivalent, "{report:#?}");
        assert!(report.unknown_reason.is_none());
        assert_all_generated_sql_readonly(&report);

        // The wildcard may stand on the replacement side instead.
        let report = check_semantic_parity(&with_schema(req(
            "SELECT order_id, customer_id, amount FROM orders",
            single("orders_mart", "SELECT * EXCEPT (secret) FROM orders"),
        )));
        assert_eq!(report.status, ParityStatus::Equivalent, "{report:#?}");
    }

    #[test]
    fn replace_matches_the_explicit_expression() {
        let report = check_semantic_parity(&with_schema(req(
            "SELECT * EXCEPT (secret) REPLACE (amount * 2 AS amount) FROM orders",
            single(
                "orders_mart",
                "SELECT order_id, customer_id, amount * 2 AS amount FROM orders",
            ),
        )));
        assert_eq!(report.status, ParityStatus::Equivalent, "{report:#?}");
    }

    #[test]
    fn a_qualified_wildcard_matches_the_explicit_column_list() {
        let all = "SELECT order_id, customer_id, amount, secret FROM orders";
        for (legacy, target, equivalent) in [
            ("SELECT o.* FROM orders AS o", all, true),
            ("SELECT orders.* FROM orders", all, true),
            (
                "SELECT o.* EXCEPT (secret) FROM orders AS o",
                "SELECT order_id, customer_id, amount FROM orders",
                true,
            ),
            // A qualified REPLACE: proven, though not admitted unconditionally.
            (
                "SELECT o.* EXCEPT (secret) REPLACE (amount * 2 AS amount) FROM orders AS o",
                "SELECT order_id, customer_id, amount * 2 AS amount FROM orders",
                false,
            ),
        ] {
            let report = check_semantic_parity(&with_schema(req(legacy, single("m", target))));
            assert!(report.breaks.is_empty(), "{legacy}: {report:#?}");
            assert_eq!(report.proof_status.as_deref(), Some("proven"), "{legacy}");
            if equivalent {
                assert_eq!(report.status, ParityStatus::Equivalent, "{legacy}");
            }
        }
    }

    #[test]
    fn a_wildcard_in_a_star_target_is_expanded_too() {
        let report = check_semantic_parity(&with_schema(ParityRequest {
            legacy_sql: "SELECT f.order_id, f.amount, c.segment FROM orders AS f LEFT JOIN customers AS c ON f.customer_id = c.customer_id".into(),
            target: ParityTarget::Star {
                fact_name: "orders".into(),
                fact_sql: "SELECT * EXCEPT (secret) FROM orders".into(),
                dimensions: vec![StarDimension {
                    name: "customers".into(),
                    sql: "SELECT * FROM customers".into(),
                    join_keys: vec![("customer_id".into(), "customer_id".into())],
                    join_one: true,
                }],
            },
            ..req("", single("unused", "SELECT 1"))
        }));
        assert_ne!(report.status, ParityStatus::Unknown, "{report:#?}");
        assert!(report.breaks.is_empty(), "{report:#?}");
    }

    #[test]
    fn a_replace_that_changes_a_value_is_not_equivalent() {
        // The replacement doubles `amount`; the legacy query keeps it.
        let report = check_semantic_parity(&with_schema(req(
            "SELECT * EXCEPT (secret) FROM orders",
            single(
                "orders_mart",
                "SELECT * EXCEPT (secret) REPLACE (amount * 2 AS amount) FROM orders",
            ),
        )));
        assert_ne!(report.status, ParityStatus::Equivalent, "{report:#?}");
        assert!(
            report
                .breaks
                .iter()
                .any(|b| b.kind == ParityBreakKind::FormulaDrift
                    && b.column.as_deref() == Some("amount")),
            "{report:#?}"
        );

        // The two sides replace the same column with different expressions.
        let report = check_semantic_parity(&with_schema(req(
            "SELECT * REPLACE (amount * 2 AS amount) FROM orders",
            single(
                "orders_mart",
                "SELECT * REPLACE (amount * 3 AS amount) FROM orders",
            ),
        )));
        assert_ne!(report.status, ParityStatus::Equivalent, "{report:#?}");
        assert!(!report.breaks.is_empty(), "{report:#?}");
    }

    #[test]
    fn an_except_that_drops_a_needed_column_is_a_missing_column() {
        let report = check_semantic_parity(&with_schema(req(
            "SELECT * FROM orders",
            single("orders_mart", "SELECT * EXCEPT (secret) FROM orders"),
        )));
        assert_eq!(report.status, ParityStatus::Broken, "{report:#?}");
        assert!(report
            .breaks
            .iter()
            .any(|b| b.kind == ParityBreakKind::MissingColumn
                && b.column.as_deref() == Some("secret")));
    }

    #[test]
    fn an_unknown_schema_gives_a_missing_schema_reason() {
        for legacy in [
            "SELECT * FROM orders",
            "SELECT * EXCEPT (secret) FROM orders",
            "SELECT o.* REPLACE (amount * 2 AS amount) FROM orders AS o",
        ] {
            let report = check_semantic_parity(&req(
                legacy,
                single("orders_mart", "SELECT order_id FROM orders"),
            ));
            assert_eq!(
                reason_code(&report),
                UnknownReasonCode::MissingSchema,
                "{legacy}"
            );
            let reason = report.unknown_reason.unwrap();
            assert_eq!(reason.resolution.kind, ResolutionKind::SchemaColumn);
            assert!(
                reason.location.scope.starts_with("legacy SQL"),
                "{reason:?}"
            );
            assert!(report.unknown[0].contains("orders"), "{:?}", report.unknown);
        }

        // The same holds for the replacement side, and for a table the schema lacks.
        let report = check_semantic_parity(&req(
            "SELECT order_id FROM orders",
            single("orders_mart", "SELECT * EXCEPT (secret) FROM orders"),
        ));
        assert_eq!(reason_code(&report), UnknownReasonCode::MissingSchema);
        assert!(report
            .unknown_reason
            .unwrap()
            .location
            .scope
            .starts_with("replacement target"));

        let report = check_semantic_parity(&with_schema(req(
            "SELECT * FROM refunds",
            single("m", "SELECT order_id FROM orders"),
        )));
        assert_eq!(reason_code(&report), UnknownReasonCode::MissingSchema);
    }

    #[test]
    fn a_column_the_schema_lacks_gives_a_missing_schema_reason() {
        for legacy in [
            "SELECT * EXCEPT (nope) FROM orders",
            "SELECT o.* EXCEPT (nope) FROM orders AS o",
            "SELECT * REPLACE (1 AS nope) FROM orders",
        ] {
            let report = check_semantic_parity(&with_schema(req(
                legacy,
                single("m", "SELECT order_id FROM orders"),
            )));
            assert_eq!(
                reason_code(&report),
                UnknownReasonCode::MissingSchema,
                "{legacy}"
            );
            assert!(
                report.unknown[0].contains("'nope'"),
                "the note names the column: {:?}",
                report.unknown
            );
            assert!(
                !report.unknown[0].to_lowercase().contains("select"),
                "no SQL in the note: {:?}",
                report.unknown
            );
        }
    }

    #[test]
    fn a_wildcard_that_selects_nothing_or_contradicts_itself_is_an_invalid_request() {
        for legacy in [
            "SELECT * EXCEPT (order_id, customer_id, amount, secret) FROM orders",
            "SELECT * EXCEPT (amount) REPLACE (1 AS amount) FROM orders",
            "SELECT * REPLACE (1 AS amount, 2 AS amount) FROM orders",
            "SELECT z.* FROM orders AS o",
            "SELECT *",
        ] {
            let report = check_semantic_parity(&with_schema(req(
                legacy,
                single("m", "SELECT order_id FROM orders"),
            )));
            assert_eq!(
                reason_code(&report),
                UnknownReasonCode::InvalidRequest,
                "{legacy}"
            );
        }
    }

    #[test]
    fn a_wildcard_that_cannot_be_expanded_is_unsupported_syntax() {
        for legacy in [
            "SELECT * FROM orders AS o JOIN customers AS c ON o.customer_id = c.customer_id",
            "SELECT * FROM (SELECT order_id FROM orders) AS d",
            "SELECT d.* FROM (SELECT order_id FROM orders) AS d",
        ] {
            let report = check_semantic_parity(&with_schema(req(
                legacy,
                single("m", "SELECT order_id FROM orders"),
            )));
            assert_eq!(
                reason_code(&report),
                UnknownReasonCode::UnsupportedSyntax,
                "{legacy}"
            );
            assert_eq!(
                report.unknown_reason.unwrap().resolution.kind,
                ResolutionKind::ReviseInput
            );
        }
    }

    // ------------------------------------------------------------------ reason codes

    #[test]
    fn unsupported_shapes_are_unsupported_syntax() {
        for legacy in [
            "SELECT order_id FROM orders UNION ALL SELECT order_id FROM refunds",
            "SELECT order_id FROM orders LIMIT 5",
            "SELECT order_id FROM orders QUALIFY ROW_NUMBER() OVER (ORDER BY order_id) = 1",
        ] {
            let report =
                check_semantic_parity(&req(legacy, single("m", "SELECT order_id FROM orders")));
            assert_eq!(
                reason_code(&report),
                UnknownReasonCode::UnsupportedSyntax,
                "{legacy}"
            );
        }

        let report = check_semantic_parity(&req(
            "SELECT order_id FROM orders",
            single(
                "m",
                "SELECT order_id FROM orders UNION ALL SELECT order_id FROM refunds",
            ),
        ));
        assert_eq!(reason_code(&report), UnknownReasonCode::UnsupportedSyntax);
        assert!(report
            .unknown_reason
            .unwrap()
            .location
            .scope
            .starts_with("replacement target"));
    }

    #[test]
    fn inputs_that_are_not_one_query_are_a_statement_mismatch() {
        for legacy in [
            "SELECT order_id FROM orders; SELECT order_id FROM refunds",
            "CREATE TABLE t AS SELECT order_id FROM orders",
            "DELETE FROM orders WHERE TRUE",
        ] {
            let report =
                check_semantic_parity(&req(legacy, single("m", "SELECT order_id FROM orders")));
            assert_eq!(
                reason_code(&report),
                UnknownReasonCode::StatementMismatch,
                "{legacy}"
            );
        }
        let report = check_semantic_parity(&req(
            "SELECT order_id FROM orders",
            single("m", "INSERT INTO orders (order_id) VALUES (1)"),
        ));
        assert_eq!(reason_code(&report), UnknownReasonCode::StatementMismatch);
    }

    #[test]
    fn bad_inputs_are_an_invalid_request() {
        let report =
            check_semantic_parity(&req("  ;  ", single("m", "SELECT order_id FROM orders")));
        assert_eq!(reason_code(&report), UnknownReasonCode::InvalidRequest);

        let report = check_semantic_parity(&req("SELECT order_id FROM orders", single("m", " ")));
        assert_eq!(reason_code(&report), UnknownReasonCode::InvalidRequest);

        let mut masked = req(
            "SELECT order_id FROM orders",
            single("m", "SELECT order_id FROM orders"),
        );
        masked.column_mask = Some(vec!["not_a_column".into()]);
        let report = check_semantic_parity(&masked);
        assert_eq!(reason_code(&report), UnknownReasonCode::InvalidRequest);
        assert_eq!(report.unknown_reason.unwrap().location.scope, "column mask");

        let report = check_semantic_parity(&req(
            "SELECT order_id FROM orders",
            ParityTarget::Star {
                fact_name: "orders".into(),
                fact_sql: "SELECT order_id FROM orders".into(),
                dimensions: vec![StarDimension {
                    name: "customers".into(),
                    sql: "SELECT customer_id FROM customers".into(),
                    join_keys: Vec::new(),
                    join_one: false,
                }],
            },
        ));
        assert_eq!(reason_code(&report), UnknownReasonCode::InvalidRequest);
        assert!(report
            .unknown_reason
            .unwrap()
            .location
            .scope
            .contains("star dimension 'customers'"));
    }

    #[test]
    fn a_parse_failure_keeps_its_parse_error_code_and_names_the_side() {
        let report = check_semantic_parity(&req(
            "SELECT order_id FROM orders",
            single("m", "SELECT order_id FROM orders WHERE ("),
        ));
        assert_eq!(reason_code(&report), UnknownReasonCode::ParseError);
        assert!(report
            .unknown_reason
            .unwrap()
            .location
            .scope
            .starts_with("replacement target"));
    }

    // ------------------------------------------------------------------ identical inputs

    fn is_identical_verdict(report: &ParityReport) -> bool {
        report
            .proof_reason
            .as_deref()
            .is_some_and(|r| r.starts_with("the two sources are identical"))
    }

    const IDENTICAL_SQL: &str =
        "SELECT order_id, SUM(amount) AS total FROM orders GROUP BY order_id";

    #[test]
    fn identical_text_is_equivalent_without_derivation() {
        let r = check_semantic_parity(&req(IDENTICAL_SQL, single("orders_mart", IDENTICAL_SQL)));
        assert_all_generated_sql_readonly(&r);
        assert_eq!(r.status, ParityStatus::Equivalent, "{r:#?}");
        assert_eq!(r.proof_status.as_deref(), Some("proven"));
        assert_eq!(r.proof_reason.as_deref(), Some(IDENTICAL_TEXT_REASON));
        assert_eq!(r.admission_permitted, Some(true));
        assert_eq!(r.admission_rules, ["proof.unconditional"]);
        assert_eq!(
            r.derivation_sql.as_deref(),
            Some("SELECT order_id, total FROM orders_mart")
        );
        assert_eq!(r.masked_columns, ["order_id", "total"]);
        assert!(r.ignored_columns.is_empty());
        assert_eq!(r.derivations.len(), 2);
        assert!(r.breaks.is_empty());
        assert!(r.assumptions.is_empty() && r.assumption_details.is_empty());
        assert!(r.assumption_sql.is_empty());
        assert!(r.unknown.is_empty() && r.unknown_reason.is_none());
        assert!(r.reconciliation_sql.is_none());
        assert!(r.error_preservation.as_ref().unwrap().preserved);
        // Deterministic: the same request gives the same report.
        assert_eq!(
            r,
            check_semantic_parity(&req(IDENTICAL_SQL, single("orders_mart", IDENTICAL_SQL)))
        );
    }

    #[test]
    fn trimmed_and_terminated_text_is_identical() {
        let r = check_semantic_parity(&req(
            &format!("  {IDENTICAL_SQL} ;\n"),
            single("orders_mart", IDENTICAL_SQL),
        ));
        assert_eq!(r.status, ParityStatus::Equivalent, "{r:#?}");
        assert_eq!(r.proof_reason.as_deref(), Some(IDENTICAL_TEXT_REASON));
    }

    #[test]
    fn layout_comment_and_keyword_case_differences_are_identical_after_parsing() {
        let target = "select order_id,\n       sum(amount) -- the total\n         as total\n  /* grain */ from orders\n group  by order_id";
        let r = check_semantic_parity(&req(
            "SELECT order_id, SUM(amount) AS total FROM orders GROUP BY order_id",
            single("orders_mart", target),
        ));
        assert_all_generated_sql_readonly(&r);
        assert_eq!(r.status, ParityStatus::Equivalent, "{r:#?}");
        assert_eq!(r.proof_reason.as_deref(), Some(IDENTICAL_AST_REASON));
        assert!(is_identical_verdict(&r));
        assert_eq!(
            r.derivation_sql.as_deref(),
            Some("SELECT order_id, total FROM orders_mart")
        );
    }

    #[test]
    fn identical_pair_applies_the_column_mask() {
        let mut request = req(IDENTICAL_SQL, single("orders_mart", IDENTICAL_SQL));
        request.column_mask = Some(vec!["Total".into()]);
        let r = check_semantic_parity(&request);
        assert_eq!(r.status, ParityStatus::Equivalent, "{r:#?}");
        assert!(is_identical_verdict(&r));
        assert_eq!(r.masked_columns, ["total"]);
        assert_eq!(r.ignored_columns, ["order_id"]);
        assert_eq!(
            r.derivation_sql.as_deref(),
            Some("SELECT total FROM orders_mart")
        );
        assert_eq!(r.derivations.len(), 1);
        assert!(r.unknown.is_empty());

        // The mask reports exactly what the full path reports for the same mask.
        let full = check_semantic_parity(&{
            let mut request = req(
                IDENTICAL_SQL,
                single(
                    "orders_mart",
                    "SELECT order_id, SUM(amount) AS total, SUM(amount) AS total2 FROM orders GROUP BY order_id",
                ),
            );
            request.column_mask = Some(vec!["total".into()]);
            request
        });
        assert!(!is_identical_verdict(&full));
        assert_eq!(full.masked_columns, r.masked_columns);
        assert_eq!(full.ignored_columns, r.ignored_columns);
    }

    #[test]
    fn identical_pair_with_a_bad_column_mask_keeps_the_full_path_diagnostics() {
        let mut none_selected = req(IDENTICAL_SQL, single("m", IDENTICAL_SQL));
        none_selected.column_mask = Some(vec!["missing".into()]);
        let r = check_semantic_parity(&none_selected);
        assert_eq!(r.status, ParityStatus::Unknown, "{r:#?}");
        assert!(!is_identical_verdict(&r));

        let mut partly_missing = req(IDENTICAL_SQL, single("m", IDENTICAL_SQL));
        partly_missing.column_mask = Some(vec!["total".into(), "missing".into()]);
        let r = check_semantic_parity(&partly_missing);
        assert!(!is_identical_verdict(&r));
        assert!(r.unknown.iter().any(|u| u.contains("missing")), "{r:#?}");
    }

    #[test]
    fn identical_pair_reports_congruence_shape_when_requested() {
        let mut request = req(IDENTICAL_SQL, single("orders_mart", IDENTICAL_SQL));
        assert!(check_semantic_parity(&request).congruence.is_none());
        request.congruence = true;
        let r = check_semantic_parity(&request);
        assert_eq!(r.status, ParityStatus::Equivalent);
        let c = r.congruence.expect("congruence section was requested");
        assert!(!c.applied && c.subtrees.is_empty() && c.shared_nondeterminism.is_empty());
        assert_eq!(
            c.fallback_reason.as_deref(),
            Some(IDENTICAL_CONGRUENCE_NOTE)
        );
    }

    #[test]
    fn identical_wildcards_compare_after_expansion() {
        // With a schema both sides expand to the same columns.
        let r = check_semantic_parity(&with_schema(req(
            "SELECT * EXCEPT (secret) FROM orders",
            single("orders_mart", "select * except (secret) from orders"),
        )));
        assert_eq!(r.status, ParityStatus::Equivalent, "{r:#?}");
        assert!(is_identical_verdict(&r));
        assert_eq!(
            r.masked_columns,
            ["order_id", "customer_id", "amount"],
            "the expanded column list"
        );
        assert_eq!(
            r.derivation_sql.as_deref(),
            Some("SELECT order_id, customer_id, amount FROM orders_mart")
        );

        // Without a schema the columns of `*` are not known: the report cannot name them, so the
        // full path says which schema is missing (unchanged behavior).
        let r = check_semantic_parity(&req(
            "SELECT * FROM orders",
            single("orders_mart", "SELECT * FROM orders"),
        ));
        assert_eq!(r.status, ParityStatus::Unknown, "{r:#?}");
        assert_eq!(
            r.unknown_reason.as_ref().map(|u| u.code),
            Some(UnknownReasonCode::MissingSchema)
        );
    }

    #[test]
    fn identical_queries_that_are_not_fixed_by_their_inputs_take_the_full_path() {
        for sql in [
            "SELECT order_id, RAND() AS r FROM orders",
            "SELECT order_id, GENERATE_UUID() AS id FROM orders",
            "SELECT order_id, CURRENT_TIMESTAMP() AS at FROM orders",
            "SELECT ANY_VALUE(order_id) AS some_order FROM orders",
            "SELECT order_id, ROW_NUMBER() OVER (ORDER BY amount) AS n FROM orders",
            "SELECT my_udf(amount) AS v FROM orders",
        ] {
            let r = check_semantic_parity(&req(sql, single("orders_mart", sql)));
            assert!(
                !is_identical_verdict(&r),
                "the shortcut must not decide {sql}: {r:#?}"
            );
        }
        // The same call, on the same pair, is decided by the prover exactly as before.
        let sql = "SELECT order_id, RAND() AS r FROM orders";
        let r = check_semantic_parity(&req(sql, single("orders_mart", sql)));
        assert_ne!(r.status, ParityStatus::Equivalent, "{r:#?}");
    }

    #[test]
    fn identical_queries_the_full_path_declines_are_not_decided_by_the_shortcut() {
        for sql in [
            "SELECT order_id FROM orders UNION ALL SELECT order_id FROM orders",
            "SELECT order_id FROM orders LIMIT 5",
            "SELECT order_id, amount + 1 FROM orders",
        ] {
            let r = check_semantic_parity(&req(sql, single("m", sql)));
            assert!(!is_identical_verdict(&r), "{sql}: {r:#?}");
        }
    }

    #[test]
    fn non_identical_inputs_take_the_full_path() {
        let r = check_semantic_parity(&req(
            "SELECT order_id, amount AS net_sales FROM orders",
            single(
                "orders_mart",
                "SELECT order_id, amount AS gross_sales FROM orders",
            ),
        ));
        assert!(!is_identical_verdict(&r));
        assert_eq!(r.status, ParityStatus::Equivalent, "{r:#?}");
        assert!(r
            .derivation_sql
            .as_deref()
            .unwrap()
            .contains("gross_sales AS net_sales"));

        // A different literal is a different query.
        let r = check_semantic_parity(&req(
            "SELECT order_id FROM orders WHERE amount > 10",
            single("m", "SELECT order_id FROM orders WHERE amount > 11"),
        ));
        assert!(!is_identical_verdict(&r));
        assert_ne!(r.status, ParityStatus::Equivalent, "{r:#?}");
    }

    #[test]
    fn star_targets_are_never_decided_by_the_shortcut() {
        let sql = "SELECT order_id, amount FROM orders";
        let r = check_semantic_parity(&req(
            sql,
            ParityTarget::Star {
                fact_name: "orders_fact".into(),
                fact_sql: sql.into(),
                dimensions: Vec::new(),
            },
        ));
        assert!(!is_identical_verdict(&r), "{r:#?}");
    }

    #[test]
    fn identical_pair_with_unparseable_target_keeps_its_error() {
        let r = check_semantic_parity(&req(IDENTICAL_SQL, single("m", "SELECT FROM WHERE")));
        assert_eq!(r.status, ParityStatus::Unknown);
        assert_eq!(reason_code(&r), UnknownReasonCode::ParseError);
    }

    #[test]
    fn structured_reasons_never_fall_back_to_missing_rule_for_input_problems() {
        // Every unknown above is decided where it fails; none is the generic fallback.
        let cases = [
            "SELECT FROM WHERE",
            "SELECT * FROM orders",
            "SELECT order_id FROM orders LIMIT 1",
            "SELECT 1; SELECT 2",
        ];
        for legacy in cases {
            let report =
                check_semantic_parity(&req(legacy, single("m", "SELECT order_id FROM orders")));
            assert_ne!(
                reason_code(&report),
                UnknownReasonCode::MissingRule,
                "{legacy}"
            );
        }
    }
}
