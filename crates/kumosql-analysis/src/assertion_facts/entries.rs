//! One entry per declared assertion: mined or not, and why not.
//!
//! [`MiningReport::unmined`](super::MiningReport) lists what was declined, in the detail the miner
//! has. This module answers a coarser question for a person reading a project: of the assertions
//! the project declares, which became facts, and for each of the rest, which of a few stable
//! [`ReasonCode`]s says why. Every declared assertion has exactly one [`AssertionEntry`], so the
//! list is complete: nothing is skipped without a reason.
//!
//! A disabled assertion can still be mined (its fact is kept with disabled evidence). Its entry
//! says [`EntryStatus::Mined`] and carries the [`ReasonCode::Disabled`] note, so a reader sees both
//! that the shape was understood and that it checks nothing.

use kumosql_facts::FactId;
use kumosql_pipeline::{AssertionClaimKind, DisabledState, SourceSpan};
use serde::{Deserialize, Serialize};

use super::{SourceKind, UnminedCode};

/// What kind of declaration an entry describes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    /// Inline `assertions: {nonNull}`.
    NonNull,
    /// Inline `assertions: {uniqueKey}` or an entry of `uniqueKeys`.
    UniqueKey,
    /// Inline `assertions: {rowConditions}`.
    RowCondition,
    /// The whole `assertions` value, when it could not be read as an object.
    ConfigBlock,
    /// The top-level `uniqueKey` of an incremental table (a merge key, not an assertion Dataform
    /// runs).
    MergeKey,
    /// An assertion action: SQL that returns the violating rows.
    AssertionSql,
}

/// Whether an assertion became facts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryStatus {
    /// Every part of it was read as a fact.
    Mined,
    /// Some parts of an assertion action were read and some were declined (a `UNION ALL` of
    /// checks, one branch of which has a shape that is not supported).
    PartlyMined,
    /// Nothing was read: see the reasons.
    Unmined,
}

/// Why an assertion was not (fully) turned into a fact, in a few stable words.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasonCode {
    /// The query has a shape the miner does not read exactly (a join, a limit, a derived table, a
    /// grouping or set operation it does not cover, `NOT IN`, ...).
    UnsupportedShape,
    /// A row condition (or a filter) that computes a value the fact model cannot state exactly: a
    /// function, `CASE`, a cast, `LIKE`, `*` or `/`, a float or date literal.
    ComputedRowCondition,
    /// The assertion is disabled: it checks nothing, and admission ignores its fact.
    Disabled,
    /// `disabled` is computed: the assertion may or may not run, so it is not relied on.
    DisabledComputed,
    /// A column is not tied to one table where several are in scope, so which rows the check is
    /// about is not known.
    AmbiguousScope,
    /// The claim or query holds a Dataform expression that was not resolved, so what it states is
    /// not known.
    UnresolvedExpression,
    /// The `assertions` block is not an object literal, so which assertions it declares is not
    /// known.
    UnreadableConfig,
    /// A merge key: Dataform does not check it, so it states nothing.
    NotChecked,
    /// The declaration is malformed (no column, no condition, an empty key).
    InvalidAssertion,
    /// The SQL (or a condition) did not parse.
    UnparsableSql,
}

impl ReasonCode {
    /// A short stable name (the serialized form).
    pub fn as_str(self) -> &'static str {
        match self {
            ReasonCode::UnsupportedShape => "unsupported_shape",
            ReasonCode::ComputedRowCondition => "computed_row_condition",
            ReasonCode::Disabled => "disabled",
            ReasonCode::DisabledComputed => "disabled_computed",
            ReasonCode::AmbiguousScope => "ambiguous_scope",
            ReasonCode::UnresolvedExpression => "unresolved_expression",
            ReasonCode::UnreadableConfig => "unreadable_config",
            ReasonCode::NotChecked => "not_checked",
            ReasonCode::InvalidAssertion => "invalid_assertion",
            ReasonCode::UnparsableSql => "unparsable_sql",
        }
    }
}

impl From<UnminedCode> for ReasonCode {
    fn from(code: UnminedCode) -> Self {
        match code {
            UnminedCode::UnresolvedClaim | UnminedCode::UnresolvedExpression => {
                ReasonCode::UnresolvedExpression
            }
            UnminedCode::UnreadableConfig => ReasonCode::UnreadableConfig,
            UnminedCode::MergeKey => ReasonCode::NotChecked,
            UnminedCode::InvalidClaim | UnminedCode::InvalidFact => ReasonCode::InvalidAssertion,
            UnminedCode::UnparsableSql => ReasonCode::UnparsableSql,
            UnminedCode::UnsupportedPredicate => ReasonCode::ComputedRowCondition,
            UnminedCode::UnqualifiedColumn => ReasonCode::AmbiguousScope,
            UnminedCode::NotOneQuery
            | UnminedCode::WithClause
            | UnminedCode::PipeSyntax
            | UnminedCode::Limit
            | UnminedCode::UnsupportedSelect
            | UnminedCode::UnsupportedSource
            | UnminedCode::TimeTravelOrSample
            | UnminedCode::NoWhere
            | UnminedCode::NonKeyJoinCondition
            | UnminedCode::ParentColumnNotJoinKey
            | UnminedCode::NotInNullSemantics
            | UnminedCode::UnsupportedGrouping
            | UnminedCode::UnsupportedHaving
            | UnminedCode::CountOfColumn
            | UnminedCode::FunctionalDependencyNullMix
            | UnminedCode::UnsupportedSetOperation
            | UnminedCode::UnsupportedProjection
            | UnminedCode::UnrecognizedShape => ReasonCode::UnsupportedShape,
        }
    }
}

/// One reason, with the detail the miner gave. The detail names a kind of construct, never SQL
/// text or a literal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryReason {
    pub code: ReasonCode,
    /// The finer code of the miner, when the reason comes from a declined shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unmined: Option<UnminedCode>,
    pub detail: String,
}

/// A declared assertion: what it is, where it is, and what became of it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssertionEntry {
    /// The key of the model that holds the declaration.
    pub model: String,
    pub source: SourceKind,
    pub kind: EntryKind,
    /// The config key of an inline claim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<SourceSpan>,
    /// The key columns, or the `nonNull` column, lower-cased, in the order written.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<String>,
    pub status: EntryStatus,
    /// The facts mined from it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub facts: Vec<FactId>,
    /// Why it was not (fully) mined, and whether it is disabled. Empty only for an enabled
    /// assertion that was mined in full.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<EntryReason>,
}

impl AssertionEntry {
    /// Whether the assertion is switched off or might be.
    pub fn not_running(&self) -> bool {
        self.reasons
            .iter()
            .any(|r| matches!(r.code, ReasonCode::Disabled | ReasonCode::DisabledComputed))
    }
}

pub(super) fn kind_of(kind: AssertionClaimKind) -> EntryKind {
    match kind {
        AssertionClaimKind::NonNull => EntryKind::NonNull,
        AssertionClaimKind::UniqueKey | AssertionClaimKind::UniqueKeys => EntryKind::UniqueKey,
        AssertionClaimKind::RowCondition => EntryKind::RowCondition,
        AssertionClaimKind::Block => EntryKind::ConfigBlock,
    }
}

pub(super) fn disabled_reason(state: DisabledState) -> Option<EntryReason> {
    let (code, detail) = match state {
        DisabledState::Enabled => return None,
        DisabledState::Disabled => (
            ReasonCode::Disabled,
            "the assertion is disabled: it checks nothing, and admission ignores its fact",
        ),
        DisabledState::Unknown => (
            ReasonCode::DisabledComputed,
            "`disabled` is computed, so the assertion may not run and is not relied on",
        ),
    };
    Some(EntryReason {
        code,
        unmined: None,
        detail: detail.to_string(),
    })
}
