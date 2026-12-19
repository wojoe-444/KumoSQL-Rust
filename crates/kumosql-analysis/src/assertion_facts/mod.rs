//! Dataform assertions as [`kumosql_facts`] facts, without strengthening what they check.
//!
//! This is the Dataform-to-fact adapter. It reads what a loaded project already says
//! ([`kumosql_pipeline::AssertionScope`] claims and standalone assertion SQL) and returns a
//! [`MiningReport`]: the facts it could state **exactly**, each with its origin, and everything it
//! declined, each with a reason. It lives here, not in `kumosql-facts` (which stays data only, with
//! no project loading) and not in `kumosql-pipeline` (which does not know the fact model).
//!
//! # The rule
//!
//! A zero-row assertion passes when its query returns nothing. The fact mined from it must follow
//! from "the query returns nothing" and must say no more. Whenever a reading could be stronger than
//! the query checks, the shape is declined (see [`UnminedCode`]) and is not approximated.
//!
//! | Source | Violation rows | Fact mined |
//! | --- | --- | --- |
//! | `nonNull: [c]` | `WHERE c IS NULL` | `NOT NULL c` |
//! | `uniqueKey` / `uniqueKeys` | groups by the key (`NULL`s equal) with more than one row | unique, [`Matching::NullSafe`] |
//! | `rowConditions: [p]` | `WHERE NOT (p)` | row predicate `p` (comparisons, `IN` lists, `IS NULL OR`, `+`/`-`), [`UnknownHandling::Permitted`] |
//! | `SELECT .. WHERE c IS NULL [AND f]` | rows of scope `f` with a `NULL` | `NOT NULL c` in scope `f` |
//! | `GROUP BY k HAVING COUNT(*) > 1` | duplicate groups | unique `k`, [`Matching::NullSafe`] |
//! | `SELECT .. WHERE v` | rows where `v` is `TRUE` | row predicate `NOT v`, permitted |
//! | `c LEFT JOIN p ON c.k = p.k WHERE p.k IS NULL` and `WHERE NOT EXISTS (..)` | child rows with no `=` match | inclusion ([`Matching::Sql`]) **and** `NOT NULL` on each child key |
//! | `SELECT k FROM c EXCEPT DISTINCT SELECT k FROM p` | child tuples with no null-safe equal | inclusion ([`Matching::NullSafe`]) |
//! | `.. EXCEPT ALL ..` | tuples the child has more often than the parent | bag inclusion, [`Matching::NullSafe`] |
//! | `FROM child WHERE NOT EXISTS (.. WHERE p.k IS NOT DISTINCT FROM c.k)` | child rows with no null-safe equal | inclusion ([`Matching::NullSafe`]), no `NOT NULL` |
//! | `s [INNER] JOIN r ON s.k = r.k WHERE (s.c IS DISTINCT FROM r.c [OR ...])` | matched rows where any paired column disagrees null-safely (plus guarded `!=`/`<>` and scope filters) | column agreement |
//! | any of the above under `SELECT k, COUNT(*) .. GROUP BY k [HAVING COUNT(*) > 0]` or `SELECT COUNT(*) .. HAVING COUNT(*) > 0` | a row exactly when the plain query lists one | the plain query's facts |
//!
//! Three details carry the soundness of that table:
//!
//! * **Scope is exact.** A `WHERE` the check applies is kept as the fact's scope filter, never
//!   dropped. If the filter cannot be stated exactly, nothing is mined. A partial check never yields
//!   the whole-table fact.
//! * **`NULL` is mined as the query treats it.** `GROUP BY`, `UNION` and `EXCEPT` treat `NULL`s as
//!   equal; `=`, `JOIN` and `EXISTS` do not. An anti-join or `NOT EXISTS` also fails on a `NULL`
//!   child key, so its non-null half is mined with it; `EXCEPT DISTINCT` does not, so it is not.
//!   `NOT IN` is declined: a `NULL` in the subquery makes it return nothing for every row.
//!   `HAVING COUNT(col) > 1` counts only non-null keys, so it is declined unless the key is that one
//!   column, and then it is a [`Matching::Sql`] fact. `COUNT(DISTINCT v) > 1` misses a group mixing
//!   `NULL` and a value, so it is not a functional dependency and is declined.
//! * **Generated guards and wrappers are read, not trusted.** A `c.k IS NOT NULL` conjunct beside an
//!   `=` inclusion narrows nothing (a `NULL` key needs no parent under SQL matching), so it is not
//!   kept as a scope and its column gets no vacuous `NOT NULL`. It is dropped under SQL matching
//!   only: beside `IS NOT DISTINCT FROM` it is a real filter. A `GROUP BY`/`COUNT(*)` select is read
//!   as the query it counts only when it returns a row exactly when that query does: a global
//!   aggregate needs `HAVING COUNT(*) > 0`, and grouping sets, thresholds and `COUNT(col)` are
//!   declined.
//! * **Disabled is data.** A model or action that is disabled, or whose `disabled` is computed, is
//!   still mined, with its [`DisabledState`] on the fact and its evidence marked disabled, so
//!   admission ignores it ([`MiningReport::graph`]) and a proof that rested on it can be reported
//!   as lost.
//!
//! # Normalization
//!
//! Standalone SQL is recognized on its syntax tree with a small, fixed set of rewrites that look at
//! nothing but the query itself: parentheses are dropped, `UNION` branches are read one by one,
//! `LEFT JOIN .. IS NULL`, `NOT EXISTS` and `EXCEPT` become the same internal anti-join record,
//! and a derived-table wrapper around a duplicate count is read through. The prover's canonicalizer
//! is **not** used. It rewrites with a schema's constraints (`NOT NULL`, uniqueness, foreign keys),
//! so running it on an assertion while those very facts are being mined would let a fact justify
//! its own extraction, and its output is tuned for proving equivalence, not for reading which
//! `NULL` rows a check reports. Nothing here depends on any fact, mined or supplied.
//!
//! # Names and privacy
//!
//! Relation names are the project's lower-case keys (`project.dataset.table`); a table the project
//! does not know keeps its written, lower-cased spelling. Column names are lower-cased because
//! BigQuery matches them case-insensitively. Diagnostics name the kind of construct that was
//! declined and never quote SQL text or literals. Mining reads only the loaded project; it touches
//! no file, runs no query and makes no network call.

mod entries;
mod predicate;
mod shapes;

use std::collections::BTreeSet;

use kumosql_facts::{
    Evidence, EvidenceError, EvidenceTable, Fact, FactGraph, FactId, GraphError, MAX_LABEL_BYTES,
};
use kumosql_pipeline::{
    AssertionClaim, AssertionClaimKind, DisabledState, Model, ModelKind, Pipeline, SourceSpan,
};
use serde::{Deserialize, Serialize};

pub use entries::{AssertionEntry, EntryKind, EntryReason, EntryStatus, ReasonCode};
pub use shapes::{mine_violation_sql, Recognized, SqlMining};

/// Which assertion shape a fact was read from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Shape {
    /// Inline `assertions: {nonNull}`.
    InlineNonNull,
    /// Inline `assertions: {uniqueKey}` or an entry of `uniqueKeys`.
    InlineUniqueKey,
    /// Inline `assertions: {rowConditions}`.
    InlineRowCondition,
    /// `SELECT .. WHERE col IS NULL` (also as the branches of a `UNION ALL`).
    NullCheck,
    /// `SELECT .. GROUP BY key HAVING COUNT(*) > 1`.
    DuplicateKey,
    /// `SELECT .. WHERE <violation>`: the rows listed are the rows that break the condition.
    RowViolation,
    /// `child LEFT JOIN parent ON .. WHERE parent.key IS NULL`.
    AntiJoin,
    /// `SELECT .. FROM child WHERE NOT EXISTS (SELECT .. FROM parent WHERE parent.k = child.k)`.
    NotExists,
    /// `SELECT keys FROM child EXCEPT DISTINCT SELECT keys FROM parent`.
    ExceptDistinct,
    /// `.. EXCEPT ALL ..`.
    ExceptAll,
    /// `src [INNER] JOIN ref ON s.k = r.k WHERE (s.c IS DISTINCT FROM r.c [OR ...])`.
    ColumnAgreement,
}

impl Shape {
    /// A short stable name, also used in evidence labels.
    pub fn as_str(self) -> &'static str {
        match self {
            Shape::InlineNonNull => "inline-non-null",
            Shape::InlineUniqueKey => "inline-unique-key",
            Shape::InlineRowCondition => "inline-row-condition",
            Shape::NullCheck => "null-check",
            Shape::DuplicateKey => "duplicate-key",
            Shape::RowViolation => "row-violation",
            Shape::AntiJoin => "anti-join",
            Shape::NotExists => "not-exists",
            Shape::ExceptDistinct => "except-distinct",
            Shape::ExceptAll => "except-all",
            Shape::ColumnAgreement => "column-agreement",
        }
    }
}

/// Where a mined fact or a declined shape was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    /// A claim of a model's own `assertions` config.
    InlineClaim,
    /// An assertion action written by hand.
    StandaloneAssertion,
    /// An assertion action Dataform generated from a table's inline `assertions` (a compiled
    /// graph's `parentAction`).
    GeneratedAssertion,
}

/// Why a fact carries what it carries: the model and place it was read from and the shape
/// recognized. This is the origin of the evidence the fact gets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactOrigin {
    /// The key of the model holding the claim or the assertion action.
    pub model: String,
    pub source: SourceKind,
    /// For a generated assertion, the table whose inline config it came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// The config key of an inline claim (`assertions.uniqueKeys`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_key: Option<String>,
    /// The project-relative file, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Where the claim is written, for an inline claim of `.sqlx` source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<SourceSpan>,
    pub shape: Shape,
}

impl FactOrigin {
    /// The evidence label: a place and a shape, never data. At most [`MAX_LABEL_BYTES`] bytes,
    /// without control characters.
    pub fn label(&self) -> String {
        let place = match (&self.span, &self.path) {
            (Some(s), _) => format!("{}:{}:{}", s.path, s.line, s.column),
            (None, Some(p)) => p.clone(),
            (None, None) => self.model.clone(),
        };
        let what = match (&self.config_key, self.source) {
            (Some(key), _) => key.clone(),
            (None, SourceKind::GeneratedAssertion) => format!("generated {}", self.shape.as_str()),
            (None, _) => format!("assertion {}", self.shape.as_str()),
        };
        clean_label(&format!("{place} {what}"))
    }
}

fn clean_label(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > MAX_LABEL_BYTES {
            break;
        }
        out.push(c);
    }
    out
}

/// A fact an assertion states, with where it was read and whether that source runs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MinedFact {
    pub fact: Fact,
    pub id: FactId,
    pub origin: FactOrigin,
    /// Whether the assertion is switched off. [`DisabledState::Unknown`] is a computed
    /// `disabled`: it may or may not run, so the evidence treats it as not running.
    pub status: DisabledState,
}

impl MinedFact {
    /// The evidence this assertion gives its fact: a detective, asserted claim labelled by its
    /// place, disabled when the assertion is disabled or might be.
    pub fn evidence(&self) -> Evidence {
        let evidence = Evidence::asserted(self.origin.label());
        if self.status.is_enabled() {
            evidence
        } else {
            evidence.disabled()
        }
    }
}

/// Why a claim or shape was not turned into a fact.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnminedCode {
    /// A claim whose value is computed, so what it states is not known.
    UnresolvedClaim,
    /// The `assertions` block could not be read as an object.
    UnreadableConfig,
    /// The top-level `uniqueKey` of an incremental table: Dataform does not check it.
    MergeKey,
    /// A claim the loader read but that has no usable columns or condition.
    InvalidClaim,
    /// The SQL holds a Dataform expression that was not resolved, so what it reads is not known.
    UnresolvedExpression,
    /// The SQL did not parse.
    UnparsableSql,
    /// The text is not exactly one query.
    NotOneQuery,
    /// `WITH`: a named subquery could change what a table name means.
    WithClause,
    /// Pipe syntax.
    PipeSyntax,
    /// `LIMIT` or `OFFSET`: a window over the violations (`LIMIT 0`, `OFFSET n`) can hide them.
    Limit,
    /// `SELECT DISTINCT`, `AS STRUCT`/`AS VALUE`, `QUALIFY` or a window.
    UnsupportedSelect,
    /// A source that is not one plain table: a join the shapes do not cover, several sources, a
    /// derived table or `UNNEST`.
    UnsupportedSource,
    /// A table read at a past time (`FOR SYSTEM_TIME AS OF`) or sampled.
    TimeTravelOrSample,
    /// The query has no `WHERE`: it lists every row.
    NoWhere,
    /// A condition that cannot be stated exactly as a fact predicate.
    UnsupportedPredicate,
    /// A column without a table qualifier where more than one table is in scope.
    UnqualifiedColumn,
    /// A join or correlation condition that is not a plain column equality (or a filter on the
    /// parent alone).
    NonKeyJoinCondition,
    /// `parent.col IS NULL` where `col` is not one of the join key columns: a nullable column
    /// cannot tell "no match" from "matched a `NULL`".
    ParentColumnNotJoinKey,
    /// `NOT IN (subquery)`: a `NULL` in the subquery makes it return nothing, so a passing check
    /// proves nothing about inclusion.
    NotInNullSemantics,
    /// `GROUP BY` that is not a list of plain columns, or whose names a select alias shadows, or an
    /// aggregate with no `GROUP BY` and no `HAVING COUNT(*) > 0` (it returns a row over no input).
    UnsupportedGrouping,
    /// A `HAVING` that is neither "more than one row in the group" nor "the group has a row".
    UnsupportedHaving,
    /// `COUNT(col)` over a key of several columns: rows with a `NULL` part are not counted in the
    /// way any [`Matching`](kumosql_facts::Matching) of a fact can express.
    CountOfColumn,
    /// `COUNT(DISTINCT v) > 1`: it misses a group that mixes `NULL` and a value, so it is not a
    /// functional dependency.
    FunctionalDependencyNullMix,
    /// `EXCEPT` or `UNION` of a form the shapes do not cover.
    UnsupportedSetOperation,
    /// A select list the shape cannot read (an aggregate, a window, a subquery, `*` in `EXCEPT`).
    UnsupportedProjection,
    /// A shape this miner does not recognize.
    UnrecognizedShape,
    /// The facts model rejected what was read (an empty key, a repeated column).
    InvalidFact,
}

impl UnminedCode {
    /// A short stable name.
    pub fn as_str(self) -> &'static str {
        match self {
            UnminedCode::UnresolvedClaim => "unresolved-claim",
            UnminedCode::UnreadableConfig => "unreadable-config",
            UnminedCode::MergeKey => "merge-key",
            UnminedCode::InvalidClaim => "invalid-claim",
            UnminedCode::UnresolvedExpression => "unresolved-expression",
            UnminedCode::UnparsableSql => "unparsable-sql",
            UnminedCode::NotOneQuery => "not-one-query",
            UnminedCode::WithClause => "with-clause",
            UnminedCode::PipeSyntax => "pipe-syntax",
            UnminedCode::Limit => "limit",
            UnminedCode::UnsupportedSelect => "unsupported-select",
            UnminedCode::UnsupportedSource => "unsupported-source",
            UnminedCode::TimeTravelOrSample => "time-travel-or-sample",
            UnminedCode::NoWhere => "no-where",
            UnminedCode::UnsupportedPredicate => "unsupported-predicate",
            UnminedCode::UnqualifiedColumn => "unqualified-column",
            UnminedCode::NonKeyJoinCondition => "non-key-join-condition",
            UnminedCode::ParentColumnNotJoinKey => "parent-column-not-join-key",
            UnminedCode::NotInNullSemantics => "not-in-null-semantics",
            UnminedCode::UnsupportedGrouping => "unsupported-grouping",
            UnminedCode::UnsupportedHaving => "unsupported-having",
            UnminedCode::CountOfColumn => "count-of-column",
            UnminedCode::FunctionalDependencyNullMix => "functional-dependency-null-mix",
            UnminedCode::UnsupportedSetOperation => "unsupported-set-operation",
            UnminedCode::UnsupportedProjection => "unsupported-projection",
            UnminedCode::UnrecognizedShape => "unrecognized-shape",
            UnminedCode::InvalidFact => "invalid-fact",
        }
    }
}

/// A refusal with its reason, before it is placed on a model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decline {
    pub code: UnminedCode,
    /// A sentence saying why, naming no source text or literal.
    pub detail: String,
}

impl Decline {
    pub(crate) fn new(code: UnminedCode, detail: impl Into<String>) -> Self {
        Decline {
            code,
            detail: detail.into(),
        }
    }
}

/// A claim or shape that was **not** turned into a fact, and why. Never read this as "the
/// assertion is false" or "the fact does not hold": it only says nothing was extracted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unmined {
    pub model: String,
    pub source: SourceKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<SourceSpan>,
    pub code: UnminedCode,
    /// A sentence saying why, naming no source text or literal.
    pub detail: String,
}

/// What mining a model, a pipeline or a query found.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MiningReport {
    pub mined: Vec<MinedFact>,
    pub unmined: Vec<Unmined>,
}

/// The graph and evidence of a report, or what stopped them being built.
#[derive(Debug, thiserror::Error)]
pub enum MiningError {
    #[error("a mined fact was rejected by the fact graph: {0}")]
    Graph(#[from] GraphError),
    #[error("a mined fact's evidence label was rejected: {0}")]
    Evidence(#[from] EvidenceError),
}

impl MiningReport {
    /// Adds everything of `other`.
    pub fn extend(&mut self, other: MiningReport) {
        self.mined.extend(other.mined);
        self.unmined.extend(other.unmined);
    }

    /// The distinct mined facts, in the order first mined.
    pub fn facts(&self) -> Vec<&Fact> {
        let mut seen = BTreeSet::new();
        self.mined
            .iter()
            .filter(|m| seen.insert(m.id.clone()))
            .map(|m| &m.fact)
            .collect()
    }

    /// The mined entries for one fact.
    pub fn of(&self, id: &FactId) -> impl Iterator<Item = &MinedFact> {
        let id = id.clone();
        self.mined.iter().filter(move |m| m.id == id)
    }

    /// The declined entries with `code`.
    pub fn unmined_with(&self, code: UnminedCode) -> impl Iterator<Item = &Unmined> {
        self.unmined.iter().filter(move |u| u.code == code)
    }

    /// The facts as a [`FactGraph`] (each one given) and their evidence in an [`EvidenceTable`],
    /// one record per place a fact was read, so the same fact stated twice keeps both.
    ///
    /// A disabled or possibly disabled assertion keeps its fact but gets disabled evidence, which
    /// [`admit`](kumosql_facts::admit) ignores: switching an assertion off loses the proofs that
    /// only it supported.
    ///
    /// # Errors
    /// [`MiningError`] when the graph or the table refuses a fact or a label, which mining itself
    /// never produces.
    pub fn graph(&self) -> Result<(FactGraph, EvidenceTable), MiningError> {
        let mut graph = FactGraph::new();
        let mut evidence = EvidenceTable::new();
        let mut attached: BTreeSet<(FactId, String)> = BTreeSet::new();
        for m in &self.mined {
            graph.assume(m.fact.clone())?;
            let record = m.evidence();
            if attached.insert((m.id.clone(), record.label.clone())) {
                evidence.attach(m.id.clone(), record)?;
            }
        }
        Ok((graph, evidence))
    }
}

/// The lower-case relation name facts use for a table the project names `key`.
fn relation_of(key: &str) -> String {
    key.to_lowercase()
}

fn lower_columns(columns: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for c in columns {
        let c = c.to_lowercase();
        if !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

/// Mines every model of a loaded project: inline claims and standalone assertion actions.
pub fn mine_pipeline(pipeline: &Pipeline) -> MiningReport {
    mine_pipeline_entries(pipeline).0
}

/// [`mine_pipeline`] and, beside it, one [`AssertionEntry`] per declared assertion: what became of
/// it, and for each that was not mined (fully), a [`ReasonCode`]. The report is the same.
pub fn mine_pipeline_entries(pipeline: &Pipeline) -> (MiningReport, Vec<AssertionEntry>) {
    let resolve = |table: &str| pipeline.resolve(table);
    let mut report = MiningReport::default();
    let mut entries = Vec::new();
    for model in pipeline.models.values() {
        report.extend(mine_model_entries(model, &resolve, &mut entries));
    }
    (report, entries)
}

/// Mines one model. `resolve` turns a table name written in SQL into the project's key for it
/// (`Pipeline::resolve`); a name it does not know keeps its lower-cased spelling.
///
/// Inline claims come from [`Model::assertion_scope`], an assertion action's own query from
/// [`Model::sql`]. Both are read; a model that has neither yields an empty report.
pub fn mine_model(model: &Model, resolve: &dyn Fn(&str) -> Option<String>) -> MiningReport {
    mine_model_entries(model, resolve, &mut Vec::new())
}

/// [`mine_model`], also pushing one [`AssertionEntry`] per declared assertion of the model.
pub fn mine_model_entries(
    model: &Model,
    resolve: &dyn Fn(&str) -> Option<String>,
    entries: &mut Vec<AssertionEntry>,
) -> MiningReport {
    let mut report = MiningReport::default();
    mine_claims(model, &mut report, entries);
    if model.kind == ModelKind::Assertion {
        mine_action(model, resolve, &mut report, entries);
    }
    report
}

fn model_status(model: &Model, own: DisabledState) -> DisabledState {
    if model.disabled {
        DisabledState::Disabled
    } else {
        own
    }
}

fn origin_of(model: &Model, claim: &AssertionClaim, shape: Shape) -> FactOrigin {
    FactOrigin {
        model: model.target.canonical_key(),
        source: SourceKind::InlineClaim,
        parent: claim.derived_from.clone(),
        config_key: Some(claim.config_key.clone()),
        path: model.path.clone(),
        span: claim.span.clone(),
        shape,
    }
}

fn unmined_claim(
    model: &Model,
    claim: &AssertionClaim,
    code: UnminedCode,
    detail: &str,
) -> Unmined {
    Unmined {
        model: model.target.canonical_key(),
        source: SourceKind::InlineClaim,
        config_key: Some(claim.config_key.clone()),
        path: model.path.clone(),
        span: claim.span.clone(),
        code,
        detail: detail.to_string(),
    }
}

fn claim_entry(
    model: &Model,
    claim: &AssertionClaim,
    kind: entries::EntryKind,
    status: entries::EntryStatus,
) -> AssertionEntry {
    AssertionEntry {
        model: model.target.canonical_key(),
        source: SourceKind::InlineClaim,
        kind,
        config_key: Some(claim.config_key.clone()),
        path: model.path.clone(),
        span: claim.span.clone(),
        columns: lower_columns(&claim.columns),
        status,
        facts: Vec::new(),
        reasons: Vec::new(),
    }
}

fn declined_reason(code: UnminedCode, detail: &str) -> EntryReason {
    EntryReason {
        code: code.into(),
        unmined: Some(code),
        detail: detail.to_string(),
    }
}

fn mine_claims(model: &Model, report: &mut MiningReport, entries: &mut Vec<AssertionEntry>) {
    let scope = &model.assertion_scope;
    let status = model_status(model, scope.model_disabled);
    let relation = relation_of(&model.target.key());
    let qualifier = model.target.name.to_lowercase();
    if let Some(key) = &scope.merge_key {
        let detail = "the top-level `uniqueKey` of an incremental table is the key its merge matches on; Dataform does not check it";
        report
            .unmined
            .push(unmined_claim(model, key, UnminedCode::MergeKey, detail));
        let mut entry = claim_entry(model, key, EntryKind::MergeKey, EntryStatus::Unmined);
        entry
            .reasons
            .push(declined_reason(UnminedCode::MergeKey, detail));
        entries.push(entry);
    }
    for claim in &scope.claims {
        let kind = entries::kind_of(claim.kind);
        if let Some(why) = &claim.unresolved {
            let code = if claim.kind == AssertionClaimKind::Block {
                UnminedCode::UnreadableConfig
            } else {
                UnminedCode::UnresolvedClaim
            };
            report.unmined.push(unmined_claim(model, claim, code, why));
            let mut entry = claim_entry(model, claim, kind, EntryStatus::Unmined);
            entry.reasons.push(declined_reason(code, why));
            entries.push(entry);
            continue;
        }
        match shapes::claim_fact(claim, &relation, &qualifier) {
            Ok((fact, shape)) => {
                let mut entry = claim_entry(model, claim, kind, EntryStatus::Mined);
                entry.facts.push(fact.id());
                entry.reasons.extend(entries::disabled_reason(status));
                entries.push(entry);
                report.mined.push(MinedFact {
                    id: fact.id(),
                    fact,
                    origin: origin_of(model, claim, shape),
                    status,
                });
            }
            Err(decline) => {
                report
                    .unmined
                    .push(unmined_claim(model, claim, decline.code, &decline.detail));
                let mut entry = claim_entry(model, claim, kind, EntryStatus::Unmined);
                entry
                    .reasons
                    .push(declined_reason(decline.code, &decline.detail));
                entry.reasons.extend(entries::disabled_reason(status));
                entries.push(entry);
            }
        }
    }
}

fn mine_action(
    model: &Model,
    resolve: &dyn Fn(&str) -> Option<String>,
    report: &mut MiningReport,
    entries: &mut Vec<AssertionEntry>,
) {
    let standalone = model.standalone_assertion.as_ref();
    let status = model_status(
        model,
        standalone.map_or(DisabledState::Enabled, |s| s.disabled),
    );
    let (source, parent) = match standalone.and_then(|s| s.parent.as_ref()) {
        Some(parent) => (SourceKind::GeneratedAssertion, Some(parent.canonical_key())),
        None => (SourceKind::StandaloneAssertion, None),
    };
    let here = |code, detail: &str| Unmined {
        model: model.target.canonical_key(),
        source,
        config_key: None,
        path: model.path.clone(),
        span: None,
        code,
        detail: detail.to_string(),
    };
    let unresolved = standalone.is_some_and(|s| !s.unresolved_expressions.is_empty())
        || model
            .masked_tokens
            .iter()
            .any(|token| model.sql.contains(token.as_str()));
    let mut entry = AssertionEntry {
        model: model.target.canonical_key(),
        source,
        kind: EntryKind::AssertionSql,
        config_key: None,
        path: model.path.clone(),
        span: None,
        columns: Vec::new(),
        status: EntryStatus::Unmined,
        facts: Vec::new(),
        reasons: Vec::new(),
    };
    if unresolved {
        let detail = "the query holds a Dataform expression that is not a table reference and was not resolved, so what it reads is not known";
        report
            .unmined
            .push(here(UnminedCode::UnresolvedExpression, detail));
        entry
            .reasons
            .push(declined_reason(UnminedCode::UnresolvedExpression, detail));
        entry.reasons.extend(entries::disabled_reason(status));
        entries.push(entry);
        return;
    }
    let mining = mine_violation_sql(&model.sql, resolve);
    entry.status = match (mining.recognized.is_empty(), mining.declined.is_empty()) {
        (false, true) => EntryStatus::Mined,
        (false, false) => EntryStatus::PartlyMined,
        (true, _) => EntryStatus::Unmined,
    };
    for d in &mining.declined {
        entry.reasons.push(declined_reason(d.code, &d.detail));
    }
    if mining.recognized.is_empty() && mining.declined.is_empty() {
        entry.reasons.push(declined_reason(
            UnminedCode::UnrecognizedShape,
            "no shape of the query was recognized",
        ));
    }
    entry.reasons.extend(entries::disabled_reason(status));
    entry.facts = mining.recognized.iter().map(|r| r.fact.id()).collect();
    entry.facts.sort();
    entry.facts.dedup();
    entries.push(entry);
    for r in mining.recognized {
        report.mined.push(MinedFact {
            id: r.fact.id(),
            fact: r.fact,
            origin: FactOrigin {
                model: model.target.canonical_key(),
                source,
                parent: parent.clone(),
                config_key: None,
                path: model.path.clone(),
                span: None,
                shape: r.shape,
            },
            status,
        });
    }
    for d in mining.declined {
        report.unmined.push(here(d.code, &d.detail));
    }
}
