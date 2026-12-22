//! Proof routes and tiers shared by `consolidate` and `shared-models`.
//!
//! Every candidate (a fold, a repeated CTE) lands in one [`Tier`]:
//!
//! * **proved**: proved equal, and the proof may be applied automatically (the admission permits
//!   it). [`ProvedBy`] says which route proved it.
//! * **conditional**: the candidate is proved only under assumptions, or the proof is found but
//!   refused, or a missing input stands in the way. Each carries typed [`Unlocker`]s: what would
//!   settle it. A conditional candidate is never applied, and its admission never changes: it is
//!   admitted only when the caller's existing [`kumosql_prover::admission::AdmissionPolicy`] says
//!   so, and it is then `proved`.
//! * **unknown**: not proved, with a typed `unknown_reason` (the prover's own
//!   [`kumosql_prover::UnknownReasonCode`] vocabulary, never a parallel one) and nothing known
//!   that would unlock it.
//!
//! # Routes
//!
//! Two cheap routes run before the prover and are strictly sound: either one answers `proved`, or
//! the prover decides as before.
//!
//! * **congruence** ([`congruent`]): both queries reach the same canonical form once aliases are
//!   renamed (the prover's own canonicalizer, [`kumosql_prover::canonical`]). It applies only when
//!   the canonicalizer relied on no assumption, left no column unresolved, neither query can
//!   return different rows on two runs, and the final `ORDER BY` and `LIMIT` are the same tree.
//! * **by construction** ([`by_construction`]): used for an extraction. The consumer reads the new
//!   shared model through `SELECT <every output column> FROM <shared query>`, which returns the
//!   shared query unchanged. Replace that wrapper by the query and the consumer is the original
//!   tree, token for token: the copy it replaced was textually the shared query.
//!
//! Nothing here reads a file, runs a query or opens a connection.

use kumosql_prover::admission::{
    query_cannot_fail, Discharge, PremiseKind, ProofOutcome as PremiseOutcome, UnresolvedCause,
};
use kumosql_prover::canonical::{canonicalize_query, CanonOptions};
use kumosql_prover::{Resolution, ResolutionKind, UnknownReasonCode, VerdictReason};
use kumosql_sql::ast::*;
use serde::Serialize;
use serde_json::Value;

use crate::pipeline_equivalence::ProofDecision;
use crate::sqltools::nondeterministic;

/// Which route proved a candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProvedBy {
    /// Textually the same shared query, replaced by an identity read ([`by_construction`]).
    ByConstruction,
    /// The same canonical query once aliases are renamed ([`congruence`](congruent)).
    Congruence,
    /// The prover.
    Prover,
}

impl ProvedBy {
    pub fn as_str(self) -> &'static str {
        match self {
            ProvedBy::ByConstruction => "by_construction",
            ProvedBy::Congruence => "congruence",
            ProvedBy::Prover => "prover",
        }
    }

    /// The costliest of two routes (a candidate is as expensive as its costliest check).
    pub fn costliest(self, other: ProvedBy) -> ProvedBy {
        self.max(other)
    }
}

/// Where a candidate stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    /// Proved and admitted.
    Proved,
    /// Provable only under assumptions, or found but refused: see the unlockers.
    Conditional,
    /// Not proved, and nothing known would unlock it.
    Unknown,
    /// A checked difference.
    Refuted,
}

impl Tier {
    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Proved => "proved",
            Tier::Conditional => "conditional",
            Tier::Unknown => "unknown",
            Tier::Refuted => "refuted",
        }
    }
}

/// An input a candidate needs and the call did not have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MissingInput {
    /// A schema file or the BigQuery catalog: columns, types, keys.
    Schema,
    /// An assertion-facts file (declared keys, NOT NULL columns).
    Facts,
    /// Data contracts that state the facts.
    Contracts,
    /// A compiled Dataform graph in place of the raw `.sqlx` templates.
    Compiled,
}

impl MissingInput {
    pub fn as_str(self) -> &'static str {
        match self {
            MissingInput::Schema => "schema",
            MissingInput::Facts => "facts",
            MissingInput::Contracts => "contracts",
            MissingInput::Compiled => "compiled",
        }
    }
}

/// One thing that would settle a conditional candidate. All of a candidate's unlockers are needed.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Unlocker {
    /// The candidate holds if this holds in the data. `check_sql` counts the rows that break it
    /// (zero when it holds); it is empty when KumoSQL cannot generate a check for the premise.
    Assumption {
        assumption: String,
        check_sql: String,
    },
    /// A CLI flag or library option that would admit the candidate.
    Flag { flag: String },
    /// An input to supply.
    MissingInput { input: MissingInput },
}

/// The library option that authorizes the declared facts of the schema.
pub const FLAG_AUTHORIZED_FACTS: &str = "admission.authorized_facts";
/// The library option that accepts the successful-results scope.
pub const FLAG_ERROR_SCOPE: &str = "admission.accept_error_scope";
/// The CLI flag of the stable-selection contract.
pub const FLAG_STABLE_SELECTION: &str = "--stable-selection";

impl Unlocker {
    pub fn assumption(text: impl Into<String>, check_sql: impl Into<String>) -> Self {
        Unlocker::Assumption {
            assumption: text.into(),
            check_sql: check_sql.into(),
        }
    }

    pub fn flag(flag: &str) -> Self {
        Unlocker::Flag { flag: flag.into() }
    }

    pub fn missing(input: MissingInput) -> Self {
        Unlocker::MissingInput { input }
    }

    /// How much effort the unlocker is, cheapest first: pass a flag (1), supply a file the user
    /// already has (2: schema, compiled graph), write down facts or contracts (3), confirm a
    /// premise against the data (4: a generated check), or confirm one nothing can check (5).
    pub fn cost(&self) -> u32 {
        match self {
            Unlocker::Flag { .. } => 1,
            Unlocker::MissingInput {
                input: MissingInput::Schema | MissingInput::Compiled,
            } => 2,
            Unlocker::MissingInput { .. } => 3,
            Unlocker::Assumption { check_sql, .. } if check_sql.is_empty() => 5,
            Unlocker::Assumption { .. } => 4,
        }
    }
}

/// Sort and deduplicate unlockers into their canonical order.
pub fn normalize_unlockers(mut unlockers: Vec<Unlocker>) -> Vec<Unlocker> {
    unlockers.sort_by_key(|u| (u.cost(), u.clone()));
    unlockers.dedup();
    unlockers
}

/// The order of conditional candidates: fewest unlockers first, then the lowest total cost, then
/// the candidate's own stable key (an id or a name), so equal inputs rank equally.
pub fn rank_key(unlockers: &[Unlocker], tie: &str) -> (usize, u32, String) {
    (
        unlockers.len(),
        unlockers.iter().map(Unlocker::cost).sum(),
        tie.to_string(),
    )
}

// ---------------------------------------------------------------------------------- unlockers

/// Assumption unlockers from conditions given as `(text, check_sql)`.
pub fn unlockers_from_conditions<'a>(
    conditions: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Vec<Unlocker> {
    conditions
        .into_iter()
        .map(|(text, sql)| Unlocker::assumption(text, sql))
        .collect()
}

/// Assumption unlockers from the JSON conditions of a pipeline verdict.
pub fn unlockers_from_condition_values(conditions: &[Value]) -> Vec<Unlocker> {
    unlockers_from_conditions(conditions.iter().filter_map(|c| {
        Some((
            c.get("text")?.as_str()?,
            c.get("check_sql").and_then(Value::as_str).unwrap_or(""),
        ))
    }))
}

/// What would let a proof that was found, or nearly found, be admitted: the options and
/// premises behind each decision.
///
/// * a declared fact the proof consumed is admitted by `admission.authorized_facts`;
/// * the successful-results scope is admitted by `admission.accept_error_scope`;
/// * any other external premise, and every condition a conditional proof still needs, is an
///   assumption to confirm (with a generated check when the prover has one).
pub fn unlockers_from_decisions(decisions: &[ProofDecision]) -> Vec<Unlocker> {
    let mut out = Vec::new();
    for decision in decisions {
        if decision.outcome == PremiseOutcome::WitnessedDifference
            || decision.unresolved == Some(UnresolvedCause::Unsupported)
        {
            continue;
        }
        for premise in &decision.premises {
            match (&premise.discharge, premise.kind) {
                (Discharge::External, PremiseKind::DeclaredFact) => {
                    out.push(Unlocker::flag(FLAG_AUTHORIZED_FACTS))
                }
                (Discharge::Scope, _) => out.push(Unlocker::flag(FLAG_ERROR_SCOPE)),
                (Discharge::External, kind) => {
                    let check = kumosql_prover::using_type_check(&premise.text);
                    if kind == PremiseKind::NameResolution
                        && kumosql_prover::canonical::is_using_premise(&premise.text)
                    {
                        out.push(Unlocker::flag(FLAG_AUTHORIZED_FACTS));
                    }
                    out.push(Unlocker::assumption(
                        &premise.text,
                        check.as_deref().unwrap_or(""),
                    ));
                }
                (Discharge::Input | Discharge::Proved(_), _) => {}
            }
        }
        for condition in &decision.missing {
            out.push(Unlocker::assumption(&condition.text, &condition.check_sql));
        }
    }
    out
}

/// The input that would resolve a typed unknown, when it is one the caller can supply.
pub fn unlockers_from_reason(reason: &VerdictReason) -> Vec<Unlocker> {
    match reason.resolution.kind {
        ResolutionKind::Declaration => vec![Unlocker::missing(MissingInput::Facts)],
        ResolutionKind::SchemaColumn => vec![Unlocker::missing(MissingInput::Schema)],
        ResolutionKind::CompiledGraph => vec![Unlocker::missing(MissingInput::Compiled)],
        ResolutionKind::ProverRule | ResolutionKind::RaiseLimit | ResolutionKind::ReviseInput => {
            Vec::new()
        }
    }
}

// ------------------------------------------------------------------------------ unknown reasons

/// The typed reason of a candidate that stays unproved, classified by the prover's own patterns
/// (`scope` names the unit, for example `fold` or `group`). Never carries SQL.
pub fn unknown_reason_of(text: &str, scope: &str) -> VerdictReason {
    VerdictReason::from_text(text, scope)
}

/// The typed reason a repeated CTE cannot be extracted at all (`problem` is the group's or the
/// site's diagnostic), in the prover's vocabulary.
pub fn group_reason(problem: &str, scope: &str) -> VerdictReason {
    let p = problem.to_lowercase();
    let revise = |code: UnknownReasonCode, detail: &str| {
        VerdictReason::new(
            code,
            scope,
            Resolution {
                kind: ResolutionKind::ReviseInput,
                detail: detail.into(),
                rule_family: None,
            },
        )
    };
    if p.contains("dataform expression") {
        return VerdictReason::new(
            UnknownReasonCode::MaskedTemplate,
            scope,
            Resolution {
                kind: ResolutionKind::CompiledGraph,
                detail: "supply the compiled Dataform graph (--compiled): a template can expand to any SQL".into(),
                rule_family: None,
            },
        );
    }
    if p.contains("could not be parsed") || p.contains("parse") {
        return revise(UnknownReasonCode::ParseError, "fix the SQL so it parses");
    }
    if p.contains("nondeterminism") || p.contains("limit") || p.contains("depends on how ties") {
        return revise(
            UnknownReasonCode::Nondeterministic,
            "make the query deterministic (a total ORDER BY, no clock or random value)",
        );
    }
    if p.contains("source file is not available") || p.contains("not defined in a .sqlx file") {
        return revise(
            UnknownReasonCode::InvalidRequest,
            "the copy must be a WITH table of a .sqlx model whose file is part of the project",
        );
    }
    if p.contains("name their columns differently") || p.contains("does not name every output") {
        return revise(
            UnknownReasonCode::StatementMismatch,
            "give every copy the same named output columns",
        );
    }
    revise(
        UnknownReasonCode::UnsupportedSyntax,
        "rewrite the copy as one plain SELECT that reads only tables with a dataset",
    )
}

// ------------------------------------------------------------------------------------ routes

fn canon(query: &Query) -> Option<Query> {
    // keep the output column names: readers of the model read them, so a rewrite that renames or
    // swaps outputs is not the same query even when the bags of values match
    let options = CanonOptions {
        compare_names: true,
        ..CanonOptions::default()
    };
    let canonical = canonicalize_query(query, &options).ok()?;
    (canonical.assumptions.is_empty() && canonical.unresolved.is_empty()).then_some(canonical.query)
}

/// Whether two queries are the same computation: the same canonical query once aliases are
/// renamed, with nothing assumed.
///
/// Strict on purpose, so a `true` is as good as a proof: neither query may return different rows
/// on two runs (a clock, `RAND`, a `LIMIT` that picks arbitrary rows, tie-dependent windows), the
/// canonicalizer must have relied on no declared fact and left no column unresolved, and the
/// final `ORDER BY` and `LIMIT` must be the same tree (a bag comparison cannot see them).
///
/// Two queries that differ in structure (a table inlined as a derived table, a copy moved into a
/// WITH table) are the same function of the data but may not fail on the same inputs: the
/// optimizer decides which rows an expression sees. So neither query may be able to raise an error
/// ([`query_cannot_fail`], the structural check the admission module uses to discharge the
/// successful-results scope). Any doubt answers `false`, and the prover decides.
pub fn congruent(left: &Query, right: &Query) -> bool {
    if left.order_by != right.order_by
        || left.limit != right.limit
        || !left.pipes.is_empty()
        || !right.pipes.is_empty()
        || !nondeterministic(left).is_empty()
        || !nondeterministic(right).is_empty()
        || !(query_cannot_fail(left) && query_cannot_fail(right))
    {
        return false;
    }
    match (canon(left), canon(right)) {
        (Some(l), Some(r)) => l == r,
        _ => false,
    }
}

/// `query` is `SELECT <c1, .., cn> FROM (<body>) [AS alias]`, where `c1..cn` are exactly the
/// output columns of `body` in order: it returns `body` unchanged. Returns `body` when so.
fn identity_wrapper(query: &Query) -> Option<&Query> {
    if query.with.is_some()
        || !query.order_by.is_empty()
        || query.limit.is_some()
        || !query.pipes.is_empty()
    {
        return None;
    }
    let SetExpr::Select(select) = &query.body else {
        return None;
    };
    if select.distinct
        || select.select_as.is_some()
        || select.where_clause.is_some()
        || select.group_by.is_some()
        || select.having.is_some()
        || select.qualify.is_some()
        || !select.window.is_empty()
        || select.from.len() != 1
        || !select.from[0].joins.is_empty()
    {
        return None;
    }
    let TableFactor::Derived {
        subquery,
        sample: None,
        ..
    } = &select.from[0].relation
    else {
        return None;
    };
    let names = subquery.output_names()?;
    let lowered: std::collections::BTreeSet<String> =
        names.iter().map(|n| n.to_lowercase()).collect();
    if names.is_empty() || lowered.len() != names.len() || names.iter().any(String::is_empty) {
        return None;
    }
    if select.projection.len() != names.len() {
        return None;
    }
    for (item, name) in select.projection.iter().zip(&names) {
        match item {
            SelectItem::Expr {
                expr: Expr::Identifier(id),
                alias: None,
            } if id.value == *name => {}
            _ => return None,
        }
    }
    Some(subquery)
}

/// `query` with the WITH tables named `ctes` (top level only) that are identity wrappers
/// replaced by what they wrap; `None` when one of them is missing, duplicated or not a wrapper.
fn unwrap_site_ctes(query: &Query, ctes: &[String]) -> Option<Query> {
    let mut out = query.clone();
    let with = out.with.as_mut()?;
    if with.recursive {
        return None;
    }
    for name in ctes {
        let mut found = with
            .ctes
            .iter_mut()
            .filter(|c| c.name.value.eq_ignore_ascii_case(name));
        let cte = found.next()?;
        if found.next().is_some() {
            return None;
        }
        let inner = identity_wrapper(&cte.query)?.clone();
        *cte.query = inner;
    }
    Some(out)
}

/// Proof by construction of an extraction, for one consumer.
///
/// `before` is the consumer as written, `after` the consumer with the shared model read in place
/// of each repeated WITH table in `ctes` and the shared query inlined as a derived table, and
/// `shared` the shared model's query. It holds when each rewritten WITH table is an identity read
/// of the shared query and, with those reads replaced by the query they read, `after` is
/// `before` exactly: every repeated copy was the shared query, and nothing else changed. The
/// consumer, and the shared query within it, must be deterministic: a consumer that reads the
/// clock or a random value rests on an assumption only the prover reports.
pub fn by_construction(before: &Query, after: &Query, shared: &Query, ctes: &[String]) -> bool {
    if ctes.is_empty()
        || !nondeterministic(shared).is_empty()
        || !nondeterministic(before).is_empty()
    {
        return false;
    }
    let Some(collapsed) = unwrap_site_ctes(after, ctes) else {
        return false;
    };
    // each unwrapped body is the shared query, not some other query that happens to match before
    let Some(with) = after.with.as_ref() else {
        return false;
    };
    let reads_shared = ctes.iter().all(|name| {
        with.ctes
            .iter()
            .find(|c| c.name.value.eq_ignore_ascii_case(name))
            .and_then(|c| identity_wrapper(&c.query))
            .is_some_and(|inner| inner == shared)
    });
    reads_shared && collapsed == *before
}

/// Congruence of an extraction, for one consumer: the same test as [`congruent`] once the
/// identity reads of the shared query are replaced by what they read. The bodies may then differ
/// by alias names, which [`by_construction`] does not accept.
pub fn extraction_congruent(before: &Query, after: &Query, ctes: &[String]) -> bool {
    match unwrap_site_ctes(after, ctes) {
        Some(collapsed) => congruent(before, &collapsed),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sqltools::single_query;

    fn q(sql: &str) -> Query {
        single_query(sql).expect("parses")
    }

    #[test]
    fn a_floating_point_reason_asks_for_the_schema() {
        // its message says to declare exact numeric types in --schema
        let reason = VerdictReason::from_text(
            "aggregation order may affect a floating-point result",
            "fold",
        );
        assert_eq!(
            unlockers_from_reason(&reason),
            vec![Unlocker::missing(MissingInput::Schema)]
        );
        assert_eq!(
            serde_json::to_value(unlockers_from_reason(&reason)).unwrap(),
            serde_json::json!([{"kind": "missing_input", "input": "schema"}])
        );
    }

    #[test]
    fn congruence_renames_table_aliases_only() {
        assert!(congruent(
            &q("SELECT p.x AS a, p.y AS b FROM d.t AS p"),
            &q("SELECT r.x AS a, r.y AS b FROM d.t AS r"),
        ));
    }

    #[test]
    fn congruence_keeps_output_names() {
        // the same values under swapped names: readers of `a` would get `y`
        assert!(!congruent(
            &q("SELECT x AS a, y AS b FROM d.t"),
            &q("SELECT x AS b, y AS a FROM d.t"),
        ));
        assert!(!congruent(
            &q("SELECT x AS a FROM d.t"),
            &q("SELECT x AS c FROM d.t"),
        ));
    }
}
