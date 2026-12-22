//! Query containment: is every row of `narrow` also a row of `broad`?
//!
//! * bag semantics (default): every row `narrow` returns, `broad` returns at least as often;
//! * set semantics: every row `narrow` returns, `broad` returns (multiplicities ignored).
//!
//! Proof methods, each sound for the semantics it is used under:
//!
//! * **equal**: the queries are equivalent;
//! * **stronger filter**: the canonical forms are equal except for filters, the root select
//!   neither aggregates nor computes windows (in its projection or `QUALIFY`; or only its
//!   `HAVING`/`QUALIFY` differ), neither query keeps rows by position (`LIMIT`/`OFFSET`, pipe
//!   `LIMIT`) or by chance (volatile calls), every differing filter of `narrow` implies the one
//!   of `broad` (via the three-valued predicate procedure, plus sound equality-to-`IN`-list
//!   implication over uniform non-`NULL` literals, literal `IN`-subset to `IN`-superset
//!   implication, and `NOT IN`-superset to `NOT IN`-subset implication over verbatim items), and
//!   every other filter keeps the same rows;
//! * **distinct within bag**: under bag semantics, `SELECT DISTINCT ...` (with no `LIMIT` or
//!   trailing pipe) is within its un-deduplicated query;
//! * **limit within unlimited**: a query with `LIMIT` and no `OFFSET` (or trailing pipe) is within
//!   its unlimited base query in both bag and set semantics;
//! * **limit bound**: `LIMIT k1` is within `LIMIT k2` (`k1 <= k2`, the same literal `OFFSET` or
//!   none, no trailing pipe) when the base queries are equivalent and share an identical
//!   deterministic `ORDER BY` (or `k1 = 0`);
//! * **set operations**: `A EXCEPT DISTINCT B` is within `A`, `A INTERSECT B` within `A` and `B`,
//!   a query within one branch of a `UNION ALL` (or, for sets, a `UNION`) is within the union;
//!   only for a set operation that nothing wraps (no `WITH`, `ORDER BY`, `LIMIT` or pipe);
//! * **set semantics**: queries equal as bags are equal as sets; otherwise `DISTINCT` is added to
//!   both root selects before comparing, or, where a `LIMIT`/`OFFSET` or a pipe follows the root
//!   select, observed after it as a trailing `|> DISTINCT` (a `DISTINCT` before the limit changes
//!   which rows it keeps).
//!
//! A refutation is a checked database on which `narrow` returns a row `broad` does not return as
//! often (bags) or at all (sets).
//!
//! # Admission
//!
//! [`ContainmentResult::contained`] describes the proof, never permission to rely on it.
//! [`assess_containment`] classifies a result once into a [`ContainmentAssessment`]: the
//! [`ProofOutcome`], the direction and semantics asked, the positional observation, every
//! consumed [`Premise`] with its [`Discharge`], and why an unresolved pair stayed open.
//! [`decide_containment`] turns it and a [`ContainmentPolicy`] into one [`Admission`] with
//! machine-readable reasons. [`ContainmentResult::decision`] does both and returns the
//! serializable [`ContainmentDecision`].
//!
//! The decision is about the containment claim only: every row `narrow` returns, `broad`
//! returns (as often, for bags), compared by column position. It never authorizes replacing one
//! query with the other. Containment in both directions is not equivalence: names and types are
//! not compared, set containment ignores multiplicity, and each direction rests on its own
//! premises. Use [`crate::prove_equivalent`] and [`crate::admission`] for a replacement.
//!
//! The decision applies the policy of [`crate::admission`], with three differences that keep it
//! from borrowing an equivalence shortcut:
//!
//! * Queries with the same text get no discharge for it. A containment claim compares two
//!   separate executions, which can break ties, draw volatile values or read the clock
//!   differently, so every premise and the tie check stand on their own.
//! * A containment result never compares output names or types, so its outcome is at best
//!   [`ProofOutcome::Scoped`], and automatic use requires
//!   [`ContainmentPolicy::columns_by_position`].
//! * Bag containment implies set containment, not the converse, and a bag witness does not
//!   refute set containment. The policy names the semantics the caller relies on.

use kumosql_sql::ast::*;
use serde::Serialize;

use crate::admission::{
    check_premises, Admission, AdmissionCode, AdmissionPolicy, AdmissionReason, Discharge, Premise,
    ProofOutcome, Structure, UnresolvedCause,
};
use crate::canonical::{canonicalize_query, CanonOptions};
use crate::logic::{filter_equivalent, implies, Decision, PredicateFacts};
use crate::schema::ProverSchema;
use crate::search::{find_counterexample, Comparison, SearchConfig};
use crate::smt::{align, prove_queries, Counterexample, SlotKind, SmtOptions, SmtStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainmentStatus {
    Contained,
    NotContained,
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainmentSemantics {
    /// Every row `narrow` returns, `broad` returns at least as often. The default.
    #[default]
    Bag,
    /// Every row `narrow` returns, `broad` returns (multiplicities ignored).
    Set,
}

impl ContainmentSemantics {
    pub fn as_str(self) -> &'static str {
        match self {
            ContainmentSemantics::Bag => "bag",
            ContainmentSemantics::Set => "set",
        }
    }

    /// Whether a containment proved under `self` also holds under `needed`. Bag containment
    /// implies set containment. Set containment says nothing about multiplicities.
    pub fn implies(self, needed: ContainmentSemantics) -> bool {
        self == needed || self == ContainmentSemantics::Bag
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ContainmentResult {
    pub status: ContainmentStatus,
    pub semantics: ContainmentSemantics,
    pub reason: String,
    pub method: Option<String>,
    pub assumptions: Vec<String>,
    pub counterexample: Option<Counterexample>,
    /// The pair stayed unknown because the prover could not read or does not model the input,
    /// not because a search was inconclusive.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unsupported: bool,
    /// For an unknown result: a typed reason code, where the prover stopped and the smallest
    /// input that would settle the pair (see [`crate::verdict_reason`]). Always set by the
    /// public entry points.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unknown_reason: Option<crate::verdict_reason::VerdictReason>,
}

impl ContainmentResult {
    /// Was containment proven? This describes the proof, never permission to rely on it. The
    /// proof holds under every entry of [`assumptions`](Self::assumptions) (FLOAT64 never NaN,
    /// only inputs on which both queries succeed, stable `CURRENT_*` calls, routine behavior,
    /// judged inner limits, declared keys), for the stated direction and semantics, by column
    /// position. Call [`ContainmentResult::decision`] before relying on it automatically.
    pub fn contained(&self) -> bool {
        self.status == ContainmentStatus::Contained
    }

    /// Classify this result and decide automatic use of the containment under `policy`. See
    /// [`assess_containment`] and [`decide_containment`]. `narrow`, `broad` and `schema` must be
    /// what produced this result.
    pub fn decision(
        &self,
        narrow: &str,
        broad: &str,
        schema: Option<&ProverSchema>,
        policy: &ContainmentPolicy,
    ) -> ContainmentDecision {
        let assessment = assess_containment(narrow, broad, self, schema);
        let admission = decide_containment(&assessment, policy);
        ContainmentDecision {
            assessment,
            admission,
        }
    }

    fn unknown(semantics: ContainmentSemantics, reason: impl Into<String>) -> Self {
        ContainmentResult {
            status: ContainmentStatus::Unknown,
            semantics,
            reason: reason.into(),
            method: None,
            assumptions: Vec::new(),
            counterexample: None,
            unsupported: false,
            unknown_reason: None,
        }
    }

    fn unsupported(semantics: ContainmentSemantics, reason: impl Into<String>) -> Self {
        ContainmentResult {
            unsupported: true,
            ..ContainmentResult::unknown(semantics, reason)
        }
    }

    fn contained_by(
        semantics: ContainmentSemantics,
        method: &str,
        assumptions: Vec<String>,
    ) -> Self {
        ContainmentResult {
            status: ContainmentStatus::Contained,
            semantics,
            reason: "proven".into(),
            method: Some(method.into()),
            assumptions,
            counterexample: None,
            unsupported: false,
            unknown_reason: None,
        }
    }
}

/// Is `narrow` contained in `broad` as bags?
pub fn check_containment(
    narrow: &str,
    broad: &str,
    schema: Option<&ProverSchema>,
) -> ContainmentResult {
    check_containment_with(
        narrow,
        broad,
        schema,
        ContainmentSemantics::Bag,
        &SearchConfig::default(),
    )
}

/// Is `narrow` contained in `broad` under `semantics`?
pub fn check_containment_with(
    narrow: &str,
    broad: &str,
    schema: Option<&ProverSchema>,
    semantics: ContainmentSemantics,
    search: &SearchConfig,
) -> ContainmentResult {
    check_containment_with_ties(narrow, broad, schema, semantics, search, false)
}

/// Like [`check_containment_with`], with the same opt-in tie assumption as
/// [`crate::ProveOptions::same_tie_breaking`]. Proofs relying on it list the affected sites.
pub fn check_containment_with_ties(
    narrow: &str,
    broad: &str,
    schema: Option<&ProverSchema>,
    semantics: ContainmentSemantics,
    search: &SearchConfig,
    same_tie_breaking: bool,
) -> ContainmentResult {
    let _limit = crate::deadline::attempt(None);
    let mut result =
        check_containment_inner(narrow, broad, schema, semantics, search, same_tie_breaking);
    // a counterexample was checked in full, so it stands
    let timed_out = result.status != ContainmentStatus::NotContained && crate::deadline::expired();
    if timed_out {
        result = ContainmentResult::unknown(
            semantics,
            format!(
                "{}the time limit was reached before the containment was proven or refuted",
                crate::deadline::TIMED_OUT_PREFIX
            ),
        );
    }
    if result.status == ContainmentStatus::Unknown && result.unknown_reason.is_none() {
        let parse = |text: &str| {
            let masked = crate::sqlx::Input::new(text).ok()?;
            kumosql_sql::parse_query(&masked.sql).ok()
        };
        let pair = parse(narrow).zip(parse(broad));
        result.unknown_reason = Some(crate::verdict_reason::derive(
            &crate::verdict_reason::Signals {
                unsupported: result.unsupported,
                timed_out,
                ..crate::verdict_reason::Signals::text(&result.reason)
            },
            pair.as_ref().map(|(n, b)| (n, b)),
            "query",
        ));
    }
    result
}

fn check_containment_inner(
    narrow: &str,
    broad: &str,
    schema: Option<&ProverSchema>,
    semantics: ContainmentSemantics,
    search: &SearchConfig,
    same_tie_breaking: bool,
) -> ContainmentResult {
    let (narrow, broad) = match crate::sqlx::Input::pair(narrow, broad) {
        Ok(pair) => pair,
        Err(reason) => return ContainmentResult::unsupported(semantics, reason),
    };
    let (n, b) = match (
        kumosql_sql::parse_query(&narrow.sql),
        kumosql_sql::parse_query(&broad.sql),
    ) {
        (Ok(n), Ok(b)) => (n, b),
        (Err(e), _) | (_, Err(e)) => {
            return ContainmentResult::unsupported(semantics, format!("parse error: {e}"))
        }
    };
    let bound = schema.and_then(|s| narrow.schema(s));
    let schema = bound.as_ref().or(schema);
    let opts = SmtOptions {
        schema,
        ignore_row_order: true,
        compare_names: false,
        counterexamples: false,
        conditional: false,
        search: *search,
        same_tie_breaking,
        ..SmtOptions::default()
    };
    if narrow.dynamic {
        let proof = crate::smt::dynamic_identity(&n, &b, &opts);
        return if proof.proven() {
            ContainmentResult::contained_by(semantics, "identical", proof.assumptions)
        } else {
            ContainmentResult {
                unsupported: proof.unsupported,
                ..ContainmentResult::unknown(semantics, proof.reason)
            }
        };
    }
    let mut unsupported = false;
    if let Some(r) = prove_contained(&n, &b, semantics, &opts, 0, &mut unsupported) {
        return r;
    }
    let cmp = match semantics {
        ContainmentSemantics::Bag => Comparison::SubBag,
        ContainmentSemantics::Set => Comparison::SubSet,
    };
    if let Some(found) = find_counterexample(&n, &b, schema, search, cmp) {
        return ContainmentResult {
            status: ContainmentStatus::NotContained,
            semantics,
            reason: "a database on which the narrow query returns a row the broad one does not (as often) was found and checked".into(),
            method: Some("bounded counterexample search".into()),
            assumptions: Vec::new(),
            counterexample: Some(narrow.restore_witness(Counterexample::from_found(&found))),
            unsupported: false,
            unknown_reason: None,
        };
    }
    ContainmentResult {
        unsupported,
        ..ContainmentResult::unknown(semantics, "no proof and no counterexample was found")
    }
}

/// `q` observed as a set of rows: its output with duplicates removed.
///
/// `DISTINCT` goes on the root select only when nothing runs after that select. Anything after
/// it (`LIMIT`/`OFFSET`, a pipe) reads the select's rows, so a `DISTINCT` there would change
/// what it keeps or computes: `SELECT DISTINCT a ... ORDER BY a LIMIT 2` over 1, 1, 2 returns
/// {1, 2} where `SELECT a ... ORDER BY a LIMIT 2` returns {1, 1}, and `FROM t |> AGGREGATE
/// COUNT(*)` counts every row where the `DISTINCT` one counts each value once. The observation
/// is then a trailing `|> DISTINCT`, which removes duplicates from the output, after the
/// positional selection. A set operation root is left alone: its set steps below read it as it
/// is.
fn distinct_root(q: &Query) -> Query {
    let mut q = q.clone();
    if !matches!(q.body, SetExpr::Select(_)) {
        return q;
    }
    if q.limit.is_some() || !q.pipes.is_empty() {
        q.pipes.push(PipeOperator::Distinct);
    } else if let SetExpr::Select(s) = &mut q.body {
        s.distinct = true;
    }
    q
}

fn branches(body: &SetExpr, distinct_ok: bool) -> Vec<SetExpr> {
    match body {
        SetExpr::SetOperation {
            op: SetOperator::Union,
            quantifier,
            mode: None,
            corresponding: None,
            left,
            right,
        } if *quantifier == SetQuantifier::All || distinct_ok => {
            let mut out = branches(left, distinct_ok);
            out.extend(branches(right, distinct_ok));
            out
        }
        other => vec![other.clone()],
    }
}

fn prove_contained(
    n: &Query,
    b: &Query,
    semantics: ContainmentSemantics,
    opts: &SmtOptions,
    depth: usize,
    unsupported: &mut bool,
) -> Option<ContainmentResult> {
    if depth > 3 {
        return None;
    }
    // A query with LIMIT and no OFFSET (and no trailing pipes) only draws rows from its
    // unlimited base query, with multiplicity at most that of the base query. Check this before
    // `distinct_root` so set semantics does not wrap the LIMIT in a trailing `|> DISTINCT` first.
    if n.pipes.is_empty() && b.limit.is_none() && b.pipes.is_empty() {
        if let Some(lim) = &n.limit {
            if lim.offset.is_none() {
                let mut n_unlim = n.clone();
                n_unlim.limit = None;
                let (b1, j1) =
                    crate::smt::nondeterminism(&n_unlim, opts.schema, opts.same_tie_breaking);
                let (b2, j2) = crate::smt::nondeterminism(b, opts.schema, opts.same_tie_breaking);
                if b1.is_empty() && b2.is_empty() {
                    if let Some(mut r) =
                        prove_contained(&n_unlim, b, semantics, opts, depth + 1, unsupported)
                    {
                        r.method = Some(match r.method {
                            Some(m) => format!("limit within unlimited+{m}"),
                            None => "limit within unlimited".into(),
                        });
                        r.assumptions.extend(j1);
                        r.assumptions.extend(j2);
                        r.assumptions = crate::util::dedup(r.assumptions);
                        return Some(r);
                    }
                }
            }
        }
    }
    // `LIMIT k1` <= `LIMIT k2` (k1 <= k2, no OFFSET/pipes) on equivalent base queries with an
    // identical deterministic ORDER BY (or when k1 == 0). Checked before `distinct_root` so set
    // semantics does not wrap either LIMIT in a trailing `|> DISTINCT` first.
    if let Some(r) = limit_within_limit(n, b, semantics, opts) {
        return Some(r);
    }
    let (n, b) = match semantics {
        ContainmentSemantics::Set => {
            // queries that return the same bag return the same set, whatever picks their rows
            let eq = prove_queries(n, b, opts);
            *unsupported |= depth == 0 && eq.unsupported;
            if eq.status == SmtStatus::Proven {
                return Some(ContainmentResult::contained_by(
                    semantics,
                    "equal",
                    eq.assumptions,
                ));
            }
            (distinct_root(n), distinct_root(b))
        }
        ContainmentSemantics::Bag => (n.clone(), b.clone()),
    };
    let eq = prove_queries(&n, &b, opts);
    *unsupported |= depth == 0 && eq.unsupported;
    if eq.status == SmtStatus::Proven {
        return Some(ContainmentResult::contained_by(
            semantics,
            "equal",
            eq.assumptions,
        ));
    }
    if let Some(r) = stronger_filter(&n, &b, semantics, opts) {
        return Some(r);
    }
    // Under bag semantics, deduplicating rows can only preserve or reduce multiplicities, provided
    // nothing after the root select chooses rows by position or runs on the select's rows.
    if semantics == ContainmentSemantics::Bag && n.limit.is_none() && n.pipes.is_empty() {
        if let SetExpr::Select(s) = &n.body {
            if s.distinct && !matches!(&b.body, SetExpr::Select(bs) if bs.distinct) {
                let mut undistinct = n.clone();
                if let SetExpr::Select(us) = &mut undistinct.body {
                    us.distinct = false;
                }
                let (b1, j1) =
                    crate::smt::nondeterminism(&undistinct, opts.schema, opts.same_tie_breaking);
                let (b2, j2) = crate::smt::nondeterminism(&b, opts.schema, opts.same_tie_breaking);
                if b1.is_empty() && b2.is_empty() {
                    if let Some(mut r) =
                        prove_contained(&undistinct, &b, semantics, opts, depth + 1, unsupported)
                    {
                        r.method = Some(match r.method {
                            Some(m) => format!("distinct within bag+{m}"),
                            None => "distinct within bag".into(),
                        });
                        r.assumptions.extend(j1);
                        r.assumptions.extend(j2);
                        r.assumptions = crate::util::dedup(r.assumptions);
                        return Some(r);
                    }
                }
            }
        }
    }
    // The set-operation steps below reason about the set operation alone, so they apply only
    // when nothing wraps it. A trailing pipe (`A UNION ALL B |> LIMIT 1`, `A EXCEPT B |> SELECT
    // a + 1 AS a`) is parsed onto the whole query (`Query::pipes`, body still the set operation)
    // and changes which rows, or which values, the set operation returns.
    let plain = |q: &Query| {
        q.with.is_none() && q.order_by.is_empty() && q.limit.is_none() && q.pipes.is_empty()
    };
    // narrow is a set operation
    if plain(&n) {
        if let SetExpr::SetOperation {
            op,
            quantifier,
            mode: None,
            corresponding: None,
            left,
            right,
        } = &n.body
        {
            // a DISTINCT result holds each row once: within `broad` as a bag iff as a set
            let set = ContainmentSemantics::Set;
            let candidates: Vec<(&SetExpr, ContainmentSemantics)> = match (op, quantifier) {
                (SetOperator::Except, SetQuantifier::Distinct) => vec![(left, set)],
                (SetOperator::Except, SetQuantifier::All) => vec![(left, semantics)],
                (SetOperator::Intersect, SetQuantifier::Distinct) => {
                    vec![(left, set), (right, set)]
                }
                (SetOperator::Intersect, SetQuantifier::All) => {
                    vec![(left, semantics), (right, semantics)]
                }
                _ => vec![],
            };
            for (side, sem) in candidates {
                if let Some(r) = prove_contained(
                    &Query::from_body(side.clone()),
                    &b,
                    sem,
                    opts,
                    depth + 1,
                    unsupported,
                ) {
                    return Some(ContainmentResult {
                        method: Some(format!("set operation+{}", r.method.unwrap_or_default())),
                        semantics,
                        ..r
                    });
                }
            }
        }
    }
    // broad is a union: within one of its branches
    if plain(&b) {
        let parts = branches(&b.body, semantics == ContainmentSemantics::Set);
        if parts.len() > 1 {
            for part in parts {
                if let Some(r) = prove_contained(
                    &n,
                    &Query::from_body(part),
                    semantics,
                    opts,
                    depth + 1,
                    unsupported,
                ) {
                    return Some(ContainmentResult {
                        method: Some(format!("union branch+{}", r.method.unwrap_or_default())),
                        ..r
                    });
                }
            }
        }
    }
    None
}

/// A literal `LIMIT` count and its literal `OFFSET` (0 when absent).
fn limit_count(limit: &Limit) -> Option<(u64, u64)> {
    let literal = |e: &Expr| match e.unnested() {
        Expr::Literal(Literal::Int(s)) => s.parse::<u64>().ok(),
        _ => None,
    };
    let offset = match &limit.offset {
        Some(o) => literal(o)?,
        None => 0,
    };
    Some((literal(&limit.count)?, offset))
}

fn order_by_matches(left: &[OrderByExpr], right: &[OrderByExpr]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter().zip(right).all(|(a, b)| {
        a.asc.unwrap_or(true) == b.asc.unwrap_or(true)
            && a.nulls_first == b.nulls_first
            && a.collate == b.collate
            && a.expr.unnested() == b.expr.unnested()
    })
}

fn limit_within_limit(
    n: &Query,
    b: &Query,
    semantics: ContainmentSemantics,
    opts: &SmtOptions,
) -> Option<ContainmentResult> {
    if !n.pipes.is_empty() || !b.pipes.is_empty() {
        return None;
    }
    let (k1, o1) = limit_count(n.limit.as_ref()?)?;
    let (k2, o2) = limit_count(b.limit.as_ref()?)?;
    // the same window start: the first k1 rows after it are among the first k2
    if k1 >= k2 || (k1 > 0 && o1 != o2) {
        return None;
    }
    let mut n_unlim = n.clone();
    let mut b_unlim = b.clone();
    n_unlim.limit = None;
    b_unlim.limit = None;
    let eq = prove_queries(&n_unlim, &b_unlim, opts);
    if eq.status != SmtStatus::Proven {
        return None;
    }
    let mut assumptions = eq.assumptions;
    if k1 > 0 {
        if n.order_by.is_empty() || !order_by_matches(&n.order_by, &b.order_by) {
            return None;
        }
        let (b1, j1) = crate::smt::nondeterminism(n, opts.schema, opts.same_tie_breaking);
        let (b2, j2) = crate::smt::nondeterminism(b, opts.schema, opts.same_tie_breaking);
        if !b1.is_empty() || !b2.is_empty() {
            return None;
        }
        let tie_facts = opts.schema.map(ProverSchema::tie_facts).unwrap_or_default();
        for q in [n, b] {
            let report = crate::tie_determinism::check_query_ties_with(q, &tie_facts);
            if report.unsupported.is_some()
                || report
                    .findings
                    .iter()
                    .any(|f| f.kind == crate::tie_determinism::TieKind::Limit)
            {
                return None;
            }
            assumptions.extend(report.judged_assuming);
        }
        assumptions.extend(j1);
        assumptions.extend(j2);
    }
    Some(ContainmentResult::contained_by(
        semantics,
        "limit bound",
        crate::util::dedup(assumptions),
    ))
}

fn root_select(q: &Query) -> Option<&Select> {
    match &q.body {
        SetExpr::Select(s) => Some(s),
        _ => None,
    }
}

/// Does `q` keep only some of its rows by position (`LIMIT`/`OFFSET`, pipe `LIMIT`)?
fn selects_rows_by_position(q: &Query) -> bool {
    q.limit.is_some() || q.pipes.iter().any(|p| matches!(p, PipeOperator::Limit(_)))
}

/// The HAVING slot count must mirror smt::slots_select. Other expressions
/// can still group or rank the rows even when no HAVING slot was emitted.
struct FilterStages {
    having_slot: bool,
    grouped: bool,
    windowed: bool,
}

fn filter_stages(root: &Select) -> FilterStages {
    use crate::util::{contains_aggregate, contains_window};
    let having_slot = root.group_by.is_some()
        || root
            .projection
            .iter()
            .any(|i| matches!(i, SelectItem::Expr { expr, .. } if contains_aggregate(expr)));
    let any = |test: fn(&Expr) -> bool| {
        root.projection.iter().any(|item| match item {
            SelectItem::Expr { expr, .. } => test(expr),
            SelectItem::Wildcard(options) => options.replace.iter().any(|r| test(&r.expr)),
            SelectItem::QualifiedWildcard { qualifier, options } => {
                test(qualifier) || options.replace.iter().any(|r| test(&r.expr))
            }
        }) || root.having.as_ref().is_some_and(test)
            || root.qualify.as_ref().is_some_and(test)
    };
    FilterStages {
        having_slot,
        grouped: root.group_by.is_some() || any(contains_aggregate),
        windowed: any(contains_window),
    }
}

fn stronger_filter(
    n: &Query,
    b: &Query,
    semantics: ContainmentSemantics,
    opts: &SmtOptions,
) -> Option<ContainmentResult> {
    let copts = CanonOptions {
        schema: opts.schema,
        ignore_row_order: true,
        compare_names: false,
        ..CanonOptions::default()
    };
    let nc = canonicalize_query(n, &copts).ok()?;
    let bc = canonicalize_query(b, &copts).ok()?;
    // A narrower filter only narrows the result when nothing after the filter picks rows by
    // position or by chance. `LIMIT`/`OFFSET` keep the first rows of whatever the filter leaves
    // (`a > 10 ... LIMIT 5` and `a > 5 ... LIMIT 5` can be disjoint), and a per-row volatile
    // call (`RAND() < 0.5`) draws afresh in each query, so two copies of it are not one
    // predicate and a "contradiction" between draws is not one. Both sides are checked: a limit
    // or a draw on either breaks the argument.
    if [n, b, &nc.query, &bc.query]
        .into_iter()
        .any(selects_rows_by_position)
    {
        return None;
    }
    // what the equality prover would record about stable calls, routines and judged inner
    // limits holds for this proof too, so it is reported with the result
    let mut assumptions = Vec::new();
    for q in [n, b] {
        let (blocking, judged) = crate::smt::nondeterminism(q, opts.schema, opts.same_tie_breaking);
        if !blocking.is_empty() {
            return None;
        }
        assumptions.extend(judged);
    }
    let alignment = align(&nc, &bc, opts.schema)?;
    let root = root_select(&nc.query)?;
    let broad = root_select(&bc.query)?;
    let left = filter_stages(root);
    let right = filter_stages(broad);
    if left.having_slot != right.having_slot || root.qualify.is_some() != broad.qualify.is_some() {
        return None;
    }
    let aggregated = left.grouped || right.grouped;
    let windows = left.windowed || right.windowed;
    // which slots belong to the root select: they come last in slot order
    let root_slots = 1 + usize::from(left.having_slot) + usize::from(root.qualify.is_some());
    let first_root = alignment.pairs.len().checked_sub(root_slots)?;
    let mut narrowed = false;
    for (i, (a, c)) in alignment.pairs.iter().enumerate() {
        if a.expr == c.expr {
            continue;
        }
        if filter_equivalent(&a.expr, &c.expr, &PredicateFacts::default()).holds() {
            continue;
        }
        // Even a filter that keeps the same rows can rely on a declaration.
        if filter_equivalent(&a.expr, &c.expr, &a.facts).holds() {
            assumptions.extend(a.fact_texts.iter().cloned());
            continue;
        }
        let monotone = i >= first_root
            && match a.kind {
                SlotKind::Where => !aggregated && !windows,
                SlotKind::Having => !windows,
                // every earlier filter is equal when a window is present, so the window sees
                // the same rows on both sides
                SlotKind::Qualify => true,
                SlotKind::On | SlotKind::Projection => false,
            };
        if !monotone {
            return None;
        }
        if !filter_implies(&a.expr, &c.expr, &PredicateFacts::default()) {
            if filter_implies(&a.expr, &c.expr, &a.facts) {
                assumptions.extend(a.fact_texts.iter().cloned());
            } else {
                return None;
            }
        }
        narrowed = true;
    }
    if !narrowed {
        return None;
    }
    // Disclose the same assumption as the equality path, even when the
    // predicate solver can prove this narrowing with unordered values.
    assumptions.push(crate::canonical::NAN_ASSUMPTION.to_string());
    assumptions.extend(nc.assumptions.iter().cloned());
    assumptions.extend(bc.assumptions.iter().cloned());
    assumptions.push(crate::canonical::ERRORS_ASSUMPTION.to_string());
    Some(ContainmentResult::contained_by(
        semantics,
        "stronger filter over the same rows",
        crate::util::dedup(assumptions),
    ))
}

/// Three-valued filter implication combining `logic::implies` with sound syntactic
/// equality-to-`IN`-list checks over uniform non-`NULL` literals (allowing `NULL` elements in
/// the positive `IN` list, since `TRUE OR UNKNOWN` is `TRUE`).
fn filter_implies(narrow: &Expr, broad: &Expr, facts: &PredicateFacts) -> bool {
    if matches!(implies(narrow, broad, facts), Decision::Holds) {
        return true;
    }
    let n_parts = crate::util::split_conjuncts(narrow);
    crate::util::split_conjuncts(broad)
        .iter()
        .all(|bc| conjunct_implied(narrow, &n_parts, bc, facts))
}

fn conjunct_implied(narrow: &Expr, n_parts: &[Expr], bc: &Expr, facts: &PredicateFacts) -> bool {
    if matches!(implies(narrow, bc, facts), Decision::Holds) {
        return true;
    }
    if let Expr::BinaryOp {
        left,
        op: BinaryOperator::Or,
        right,
    } = bc.unnested()
    {
        return conjunct_implied(narrow, n_parts, left, facts)
            || conjunct_implied(narrow, n_parts, right, facts);
    }
    if let Expr::InList {
        expr: b_lhs,
        list: b_list,
        negated: true,
    } = bc.unnested()
    {
        return not_in_superset(n_parts, b_lhs, b_list);
    }
    let Expr::InList {
        expr: b_lhs,
        list,
        negated: false,
    } = bc.unnested()
    else {
        return false;
    };
    if list.is_empty() {
        return false;
    }
    let b_lhs = b_lhs.unnested();
    n_parts.iter().any(|nc| {
        if let Expr::InList {
            expr: n_lhs,
            list: n_list,
            negated: false,
        } = nc.unnested()
        {
            if n_lhs.unnested() != b_lhs || n_list.is_empty() {
                return false;
            }
            let n_non_null: Vec<&Expr> = n_list
                .iter()
                .map(|item| item.unnested())
                .filter(|item| !matches!(item, Expr::Literal(Literal::Null)))
                .collect();
            let Some(first) = n_non_null.first() else {
                return false;
            };
            let Some(kind) = uniform_literal_kind(first) else {
                return false;
            };
            // Both lists must share one uniform literal kind (ignoring NULLs, which never match
            // in a positive IN predicate), and every non-NULL narrow literal must appear in broad.
            return n_non_null
                .iter()
                .all(|item| uniform_literal_kind(item) == Some(kind))
                && list.iter().all(|item| {
                    let item = item.unnested();
                    matches!(item, Expr::Literal(Literal::Null))
                        || uniform_literal_kind(item) == Some(kind)
                })
                && n_non_null
                    .iter()
                    .all(|ni| list.iter().any(|bi| bi.unnested() == *ni));
        }
        let Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } = nc.unnested()
        else {
            return false;
        };
        let lit = if left.unnested() == b_lhs {
            right.unnested()
        } else if right.unnested() == b_lhs {
            left.unnested()
        } else {
            return false;
        };
        let Some(kind) = uniform_literal_kind(lit) else {
            return false;
        };
        // Every non-NULL element in the IN list must share the exact same literal kind so no
        // implicit type coercion or runtime evaluation error can change the comparison domain.
        list.iter().all(|item| {
            let item = item.unnested();
            matches!(item, Expr::Literal(Literal::Null)) || uniform_literal_kind(item) == Some(kind)
        }) && list.iter().any(|item| item.unnested() == lit)
    })
}

/// `x NOT IN (L1)` implies `x NOT IN (L2)` when every item of `L2` is, verbatim, an item of `L1`:
/// each comparison `x <> v` of the broad list is one of the narrow list, so where the narrow
/// conjunction is TRUE, so is the broad one. A `NULL` item makes a `NOT IN` never TRUE, so a
/// `NULL` of the broad list must be in the narrow one too (it then never holds either), and the
/// argument needs no literal types: the same comparison gives the same value.
fn not_in_superset(n_parts: &[Expr], b_lhs: &Expr, b_list: &[Expr]) -> bool {
    if b_list.is_empty() {
        return false;
    }
    let b_lhs = b_lhs.unnested();
    n_parts.iter().any(|nc| {
        let Expr::InList {
            expr: n_lhs,
            list: n_list,
            negated: true,
        } = nc.unnested()
        else {
            return false;
        };
        n_lhs.unnested() == b_lhs
            && b_list
                .iter()
                .all(|bi| n_list.iter().any(|ni| ni.unnested() == bi.unnested()))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SafeLitKind {
    Bool,
    Int,
    Numeric,
    BigNumeric,
    String,
    Bytes,
    Date,
    Datetime,
    Time,
    Timestamp,
}

fn uniform_literal_kind(e: &Expr) -> Option<SafeLitKind> {
    let Expr::Literal(lit) = e.unnested() else {
        return None;
    };
    match lit {
        Literal::Bool(_) => Some(SafeLitKind::Bool),
        Literal::Int(_) => Some(SafeLitKind::Int),
        Literal::Numeric(_) => Some(SafeLitKind::Numeric),
        Literal::BigNumeric(_) => Some(SafeLitKind::BigNumeric),
        Literal::String(_) => Some(SafeLitKind::String),
        Literal::Bytes(_) => Some(SafeLitKind::Bytes),
        Literal::Date(_) => Some(SafeLitKind::Date),
        Literal::Datetime(_) => Some(SafeLitKind::Datetime),
        Literal::Time(_) => Some(SafeLitKind::Time),
        Literal::Timestamp(_) => Some(SafeLitKind::Timestamp),
        Literal::Null
        | Literal::Float(_)
        | Literal::Interval(_)
        | Literal::Json(_)
        | Literal::Range { .. } => None,
    }
}

// ------------------------------------------------------------------ admission

/// Which way a containment claim runs. Only `narrow` within `broad` is ever claimed. The converse
/// is a separate question with its own result and premises.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainmentDirection {
    /// Every row of `narrow` is a row of `broad` (as often, for bags).
    NarrowWithinBroad,
}

/// What a containment check compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ContainmentObservation {
    /// Bags (multiplicities count) or sets.
    pub semantics: ContainmentSemantics,
    /// Output column names were compared. Containment compares rows by position, so this is
    /// always false.
    pub names: bool,
    /// Output column types were compared. Always false: the schema is not checked.
    pub types: bool,
}

/// What a [`ContainmentResult`] establishes, classified once. It is never a
/// [`crate::ProofAssessment`]: no containment, in either or both directions, is an equivalence.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ContainmentAssessment {
    /// [`ProofOutcome::Scoped`] at best: a containment never compares names or types. A checked
    /// witness is [`ProofOutcome::WitnessedDifference`] and takes precedence.
    pub outcome: ProofOutcome,
    pub direction: ContainmentDirection,
    pub observation: ContainmentObservation,
    /// The proof or refutation method, as the result recorded it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    /// The premises the proof consumed, with how each stands for this claim.
    pub premises: Vec<Premise>,
    /// Set for [`ProofOutcome::Unresolved`]. It is [`UnresolvedCause::TimedOut`] only under a
    /// limit of the thread ([`crate::deadline`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unresolved: Option<UnresolvedCause>,
    /// Neither query's rows depend on how tied rows are broken, judged without declared keys.
    /// Judged for each query alone, even when both are the same text: two runs of one
    /// tie-dependent query can return different rows.
    pub deterministic: bool,
    /// The same once the declared keys, NOT NULL columns and dependencies are granted.
    pub deterministic_given_facts: bool,
}

impl ContainmentAssessment {
    /// Premises that remain external (unrecognized ones included).
    pub fn external(&self) -> impl Iterator<Item = &Premise> {
        self.premises
            .iter()
            .filter(|p| p.discharge == Discharge::External)
    }
}

/// What automatic use of a containment may rely on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ContainmentPolicy {
    /// The semantics the caller relies on. A bag containment serves a set use. A set containment
    /// never serves a bag use. Bags by default.
    pub semantics: ContainmentSemantics,
    /// The caller relies on the containment by column position only, or has checked separately
    /// that both queries return the same columns, in the same order, with the same names and
    /// types. Containment compares neither names nor types. Off by default.
    pub columns_by_position: bool,
    /// Premises the caller authorizes, as for an equivalence (declared facts, the
    /// successful-results scope).
    pub admission: AdmissionPolicy,
}

/// The decision and the evidence it was made from, ready to serialize.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ContainmentDecision {
    pub assessment: ContainmentAssessment,
    pub admission: Admission,
}

/// Classify a containment result for `narrow` within `broad`.
///
/// `narrow`, `broad` and `schema` must be what produced `result`. Premises are recognized as
/// [`crate::admission`] recognizes them, by identity with the recorded texts, and discharged only
/// by checks that hold for every database: no operation of either query can raise an SQL error,
/// no value either query reads or computes can be a FLOAT64, no declared fact is consumed. An
/// unrecognized text stays external. Two queries with the same text discharge nothing.
pub fn assess_containment(
    narrow: &str,
    broad: &str,
    result: &ContainmentResult,
    schema: Option<&ProverSchema>,
) -> ContainmentAssessment {
    let observation = ContainmentObservation {
        semantics: result.semantics,
        names: false,
        types: false,
    };
    // read the queries the way the check read them: SQLX inputs are paired and bound first
    let paired = crate::sqlx::Input::pair(narrow, broad).ok();
    let bound = match (&paired, schema) {
        (Some((n, _)), Some(s)) => n.schema(s),
        _ => None,
    };
    let schema = bound.as_ref().or(schema);
    let (narrow_sql, broad_sql) = match &paired {
        Some((n, b)) => (n.sql.to_string(), b.sql.to_string()),
        None => (narrow.to_string(), broad.to_string()),
    };
    let shape = match (
        kumosql_sql::parse_query(&narrow_sql),
        kumosql_sql::parse_query(&broad_sql),
    ) {
        (Ok(n), Ok(b)) if paired.is_some() => Structure::pair(&n, &b, schema, false),
        _ => Structure::default(),
    };
    let premises = shape.premises(schema, &result.assumptions);
    let (outcome, unresolved) = match result.status {
        ContainmentStatus::NotContained => (ProofOutcome::WitnessedDifference, None),
        ContainmentStatus::Unknown if result.unsupported => {
            (ProofOutcome::Unresolved, Some(UnresolvedCause::Unsupported))
        }
        ContainmentStatus::Unknown if crate::deadline::is_timeout_reason(&result.reason) => {
            (ProofOutcome::Unresolved, Some(UnresolvedCause::TimedOut))
        }
        ContainmentStatus::Unknown => (
            ProofOutcome::Unresolved,
            Some(UnresolvedCause::Inconclusive),
        ),
        ContainmentStatus::Contained
            if premises.iter().any(|p| p.discharge == Discharge::External) =>
        {
            (ProofOutcome::Conditional, None)
        }
        // names and types are never compared: a narrower observation than a full result
        ContainmentStatus::Contained => (ProofOutcome::Scoped, None),
    };
    ContainmentAssessment {
        outcome,
        direction: ContainmentDirection::NarrowWithinBroad,
        observation,
        method: result.method.clone(),
        premises,
        unresolved,
        deterministic: shape.deterministic,
        deterministic_given_facts: shape.deterministic_given_facts,
    }
}

/// Decide automatic use of a containment: rely on every row of `narrow` being a row of `broad`
/// under [`ContainmentPolicy::semantics`], by column position. Never permission to replace one
/// query with the other.
pub fn decide_containment(
    assessment: &ContainmentAssessment,
    policy: &ContainmentPolicy,
) -> Admission {
    let proved = assessment.observation.semantics;
    let needed = policy.semantics;
    match assessment.outcome {
        ProofOutcome::WitnessedDifference => {
            // A row `narrow` returns and `broad` never returns refutes both semantics. A row
            // `broad` returns less often refutes only bag containment.
            return if proved == needed || proved == ContainmentSemantics::Set {
                Admission::refuse(AdmissionReason::new(
                    AdmissionCode::Witness,
                    match proved {
                        ContainmentSemantics::Bag => {
                            "a checked database on which narrow returns a row more often than broad"
                        }
                        ContainmentSemantics::Set => {
                            "a checked database on which narrow returns a row broad does not return"
                        }
                    },
                ))
            } else {
                Admission::refuse(AdmissionReason::new(
                    AdmissionCode::OutOfScope,
                    "the witness refutes bag containment only: set containment was not decided",
                ))
            };
        }
        ProofOutcome::Unresolved => {
            let (code, detail) = match assessment.unresolved {
                Some(UnresolvedCause::Unsupported) => (
                    AdmissionCode::Unsupported,
                    "the prover does not support the input",
                ),
                Some(UnresolvedCause::TimedOut) => {
                    (AdmissionCode::TimedOut, "the time budget ran out")
                }
                _ => (AdmissionCode::Inconclusive, "neither proved nor refuted"),
            };
            return Admission::refuse(AdmissionReason::new(code, detail));
        }
        _ => {}
    }
    let mut refusals: Vec<AdmissionReason> = Vec::new();
    let mut relied: Vec<AdmissionReason> = Vec::new();
    if !proved.implies(needed) {
        refusals.push(AdmissionReason::new(
            AdmissionCode::OutOfScope,
            "set containment ignores multiplicities: a bag use needs bag containment",
        ));
    }
    let full_columns = assessment.observation.names && assessment.observation.types;
    if !full_columns && !policy.columns_by_position {
        refusals.push(AdmissionReason::new(
            AdmissionCode::OutOfScope,
            "output names and types were not compared: the containment holds by column position",
        ));
    }
    if !assessment.deterministic
        && !(policy.admission.authorized_facts && assessment.deterministic_given_facts)
    {
        refusals.push(AdmissionReason::new(
            AdmissionCode::OutOfScope,
            "a result depends on how BigQuery breaks ties, so the rows of one run need not be \
             among the rows of another",
        ));
    }
    check_premises(
        &assessment.premises,
        &policy.admission,
        &mut refusals,
        &mut relied,
    );
    if !refusals.is_empty() {
        return Admission {
            permitted: false,
            reasons: refusals,
        };
    }
    let mut reasons = vec![AdmissionReason::new(
        AdmissionCode::Proven,
        format!(
            "a {} proof that narrow is within broad as {}s, by column position{}",
            assessment.outcome.as_str(),
            proved.as_str(),
            if relied.is_empty() {
                String::new()
            } else {
                ", whose premises the policy authorizes".to_string()
            }
        ),
    )];
    reasons.extend(relied);
    Admission {
        permitted: true,
        reasons,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stronger_predicates_are_contained() {
        let r = check_containment(
            "SELECT a, b FROM t WHERE a > 10",
            "SELECT a, b FROM t WHERE a > 5",
            None,
        );
        assert!(r.contained(), "{r:?}");
        assert_eq!(
            r.method.as_deref(),
            Some("stronger filter over the same rows")
        );
        let r = check_containment(
            "SELECT a FROM t WHERE a > 5",
            "SELECT a FROM t WHERE a > 10",
            None,
        );
        assert_eq!(r.status, ContainmentStatus::NotContained, "{r:?}");
        let r = check_containment(
            "SELECT a FROM t WHERE a = 1 AND b = 2",
            "SELECT a FROM t",
            None,
        );
        assert!(r.contained(), "{r:?}");
    }

    #[test]
    fn aggregates_are_not_monotone() {
        let r = check_containment(
            "SELECT k, SUM(v) AS s FROM t WHERE v > 10 GROUP BY k",
            "SELECT k, SUM(v) AS s FROM t WHERE v > 5 GROUP BY k",
            None,
        );
        assert!(!r.contained(), "{r:?}");
        let r = check_containment(
            "SELECT k, SUM(v) AS s FROM t GROUP BY k HAVING SUM(v) > 10",
            "SELECT k, SUM(v) AS s FROM t GROUP BY k HAVING SUM(v) > 5",
            None,
        );
        assert!(r.contained(), "{r:?}");
    }

    #[test]
    fn bags_and_sets() {
        let r = check_containment("SELECT a FROM t", "SELECT DISTINCT a FROM t", None);
        assert_eq!(r.status, ContainmentStatus::NotContained, "{r:?}");
        let r = check_containment_with(
            "SELECT a FROM t",
            "SELECT DISTINCT a FROM t",
            None,
            ContainmentSemantics::Set,
            &SearchConfig::default(),
        );
        assert!(r.contained(), "{r:?}");
        let r = check_containment("SELECT DISTINCT a FROM t", "SELECT a FROM t", None);
        assert!(
            !matches!(r.status, ContainmentStatus::NotContained),
            "{r:?}"
        );
    }

    #[test]
    fn set_operations() {
        let r = check_containment(
            "SELECT a FROM t WHERE a > 3",
            "SELECT a FROM u UNION ALL SELECT a FROM t",
            None,
        );
        assert!(r.contained(), "{r:?}");
        let r = check_containment(
            "SELECT a FROM t INTERSECT DISTINCT SELECT a FROM u",
            "SELECT DISTINCT a FROM u",
            None,
        );
        assert!(r.contained(), "{r:?}");
    }

    fn parsed(sql: &str) -> Query {
        kumosql_sql::parse_query(sql).unwrap_or_else(|e| panic!("{sql} must parse: {e}"))
    }

    /// Both queries must parse, so a refusal below is the prover's and not a parse error's.
    fn assert_not_proven(narrow: &str, broad: &str) {
        parsed(narrow);
        parsed(broad);
        let r = check_containment(narrow, broad, None);
        assert!(!r.contained(), "{narrow} in {broad}: {r:?}");
    }

    fn assert_proven_by(narrow: &str, broad: &str, method: &str) -> ContainmentResult {
        parsed(narrow);
        parsed(broad);
        let r = check_containment(narrow, broad, None);
        assert!(r.contained(), "{narrow} in {broad}: {r:?}");
        assert_eq!(r.method.as_deref(), Some(method), "{narrow} in {broad}");
        r
    }

    #[test]
    fn rows_kept_by_position_are_recognized_on_parsed_queries() {
        // a bare OFFSET is not valid, so OFFSET only ever comes with LIMIT
        assert!(kumosql_sql::parse_query("SELECT a FROM t ORDER BY a OFFSET 2").is_err());
        for sql in [
            "SELECT a FROM t ORDER BY a LIMIT 5",
            "SELECT a FROM t ORDER BY a LIMIT 5 OFFSET 2",
            "SELECT a FROM t WHERE a > 10 |> LIMIT 5",
            "FROM t |> WHERE a > 10 |> ORDER BY a |> LIMIT 5 |> SELECT a",
            "SELECT a FROM t UNION ALL SELECT a FROM u |> LIMIT 1",
        ] {
            assert!(selects_rows_by_position(&parsed(sql)), "{sql}");
        }
        for sql in [
            "SELECT a FROM t WHERE a > 10 ORDER BY a",
            "FROM t |> WHERE a > 10 |> ORDER BY a |> SELECT a",
            "SELECT a FROM (SELECT a FROM t ORDER BY a LIMIT 5) WHERE a > 10",
        ] {
            assert!(!selects_rows_by_position(&parsed(sql)), "{sql}");
        }
    }

    #[test]
    fn limit_and_offset_defeat_a_stronger_filter() {
        // a = 6..15: the first five rows above 10 and the first five above 5 are disjoint
        for (n, b) in [
            (
                "SELECT a FROM t WHERE a > 10 ORDER BY a LIMIT 5",
                "SELECT a FROM t WHERE a > 5 ORDER BY a LIMIT 5",
            ),
            (
                "SELECT a FROM t WHERE a > 10 ORDER BY a LIMIT 5 OFFSET 2",
                "SELECT a FROM t WHERE a > 5 ORDER BY a LIMIT 5 OFFSET 2",
            ),
            (
                "SELECT a FROM t WHERE a > 10 ORDER BY a LIMIT 5",
                "SELECT a FROM t WHERE a > 5 ORDER BY a LIMIT 5 OFFSET 2",
            ),
            (
                "SELECT a FROM t WHERE a > 10 ORDER BY a LIMIT 5 OFFSET 2",
                "SELECT a FROM t WHERE a > 5 ORDER BY a LIMIT 5",
            ),
            (
                "SELECT a FROM t WHERE a > 10 |> ORDER BY a |> LIMIT 5",
                "SELECT a FROM t WHERE a > 5 |> ORDER BY a |> LIMIT 5",
            ),
            (
                "FROM t |> WHERE a > 10 |> ORDER BY a |> LIMIT 5 |> SELECT a",
                "FROM t |> WHERE a > 5 |> ORDER BY a |> LIMIT 5 |> SELECT a",
            ),
        ] {
            let (nq, bq) = (parsed(n), parsed(b));
            assert!(
                selects_rows_by_position(&nq) && selects_rows_by_position(&bq),
                "{n} / {b}"
            );
            assert_not_proven(n, b);
        }
        // control: without the limits the same filters are proven
        assert_proven_by(
            "SELECT a FROM t WHERE a > 10 ORDER BY a",
            "SELECT a FROM t WHERE a > 5 ORDER BY a",
            "stronger filter over the same rows",
        );
    }

    #[test]
    fn filters_after_an_inner_limit_stay_monotone() {
        // The filter runs on the limited rows, so a stronger one keeps a subset of them. The
        // inner LIMIT picks the same five rows in both queries only if `ORDER BY a` has no ties,
        // which a declared unique key on `a` establishes (and the result then says so).
        let narrow = "SELECT a FROM (SELECT a FROM t ORDER BY a LIMIT 5) WHERE a > 10";
        let broad = "SELECT a FROM (SELECT a FROM t ORDER BY a LIMIT 5) WHERE a > 5";
        let (nq, bq) = (parsed(narrow), parsed(broad));
        assert!(!selects_rows_by_position(&nq) && !selects_rows_by_position(&bq));
        let keyed = crate::schema::ProverSchema::new().with_table(
            "t",
            crate::schema::TableSchema::new(["a", "b"]).with_unique_key(["a"]),
        );
        let r = check_containment(narrow, broad, Some(&keyed));
        assert!(r.contained(), "{r:?}");
        assert_eq!(
            r.method.as_deref(),
            Some("stronger filter over the same rows")
        );
        assert!(
            r.assumptions.iter().any(|a| a.contains("declared key")),
            "the judged inner limit is an assumption of the proof: {r:?}"
        );
        // without the key, the inner LIMIT may pick different rows on each run: no proof
        assert_not_proven(narrow, broad);
    }

    #[test]
    fn windows_in_qualify_break_stronger_filter_monotonicity() {
        // {8, 12}: `a > 10` ranks 12 first and keeps it; `a > 5` ranks 8 first and drops 12
        let narrow = "SELECT a FROM t WHERE a > 10 QUALIFY RANK() OVER (ORDER BY a) = 1";
        let broad = "SELECT a FROM t WHERE a > 5 QUALIFY RANK() OVER (ORDER BY a) = 1";
        for sql in [narrow, broad] {
            let q = parsed(sql);
            let root = root_select(&q).expect("a plain select");
            assert!(root
                .qualify
                .as_ref()
                .is_some_and(crate::util::contains_window));
            assert!(root
                .projection
                .iter()
                .all(|i| !matches!(i, SelectItem::Expr { expr, .. } if crate::util::contains_window(expr))));
        }
        assert_not_proven(narrow, broad);
        // the same holds for a window that numbers rows instead of ranking them
        assert_not_proven(
            "SELECT a FROM t WHERE a > 10 QUALIFY ROW_NUMBER() OVER (ORDER BY a) <= 3",
            "SELECT a FROM t WHERE a > 5 QUALIFY ROW_NUMBER() OVER (ORDER BY a) <= 3",
        );
        // controls: the window sees the same rows when only QUALIFY differs, and a QUALIFY
        // without a window is a plain per-row filter
        assert_proven_by(
            "SELECT a FROM t WHERE a > 10 QUALIFY RANK() OVER (ORDER BY a) <= 1",
            "SELECT a FROM t WHERE a > 10 QUALIFY RANK() OVER (ORDER BY a) <= 5",
            "stronger filter over the same rows",
        );
        assert_proven_by(
            "SELECT a FROM t WHERE a > 10 QUALIFY a > 11",
            "SELECT a FROM t WHERE a > 5 QUALIFY a > 11",
            "stronger filter over the same rows",
        );
    }

    #[test]
    fn a_pipe_after_a_set_operation_is_not_the_set_operation() {
        // The pipe is parsed onto the whole query: the body is still the set operation.
        let broad_union = "SELECT a FROM t UNION ALL SELECT a FROM u |> LIMIT 1";
        let q = parsed(broad_union);
        assert!(matches!(q.body, SetExpr::SetOperation { .. }));
        assert_eq!((q.limit.is_none(), q.pipes.len()), (true, 1));
        assert!(matches!(q.pipes[0], PipeOperator::Limit(_)));

        // the union may return a row of `u` instead of the one of `t`
        assert_not_proven("SELECT a FROM t", broad_union);
        assert_not_proven(
            "SELECT a FROM t",
            "SELECT a FROM u UNION ALL SELECT a FROM t |> LIMIT 1",
        );
        // a pipe filter drops rows of the branch
        assert_not_proven(
            "SELECT a FROM t",
            "SELECT a FROM t UNION ALL SELECT a FROM u |> WHERE a > 100",
        );
        // EXCEPT/INTERSECT followed by a pipe that rewrites the rows or keeps some of them
        let except_shifted =
            "SELECT a FROM t EXCEPT DISTINCT SELECT a FROM u |> SELECT a + 100 AS a";
        let q = parsed(except_shifted);
        assert!(matches!(q.body, SetExpr::SetOperation { .. }));
        assert_eq!(q.pipes.len(), 1);
        assert_not_proven(except_shifted, "SELECT a FROM t");
        assert_not_proven(
            "SELECT a FROM t EXCEPT DISTINCT SELECT a FROM u |> LIMIT 1",
            "SELECT a FROM t",
        );
        assert_not_proven(
            "SELECT a FROM t INTERSECT DISTINCT SELECT a FROM u |> SELECT a + 100 AS a",
            "SELECT a FROM u",
        );
        // controls: the same set operations without the pipe are proven
        assert_proven_by(
            "SELECT a FROM t",
            "SELECT a FROM t UNION ALL SELECT a FROM u",
            "union branch+equal",
        );
        assert_proven_by(
            "SELECT a FROM t EXCEPT DISTINCT SELECT a FROM u",
            "SELECT a FROM t",
            "set operation+equal",
        );
        assert_proven_by(
            "SELECT a FROM t INTERSECT DISTINCT SELECT a FROM u",
            "SELECT a FROM u",
            "set operation+equal",
        );
    }

    fn contained_as_set(
        narrow: &str,
        broad: &str,
        schema: Option<&ProverSchema>,
    ) -> ContainmentResult {
        parsed(narrow);
        parsed(broad);
        check_containment_with(
            narrow,
            broad,
            schema,
            ContainmentSemantics::Set,
            &SearchConfig::default(),
        )
    }

    #[test]
    fn the_set_observation_stays_outside_a_limit() {
        // over 1, 1, 2: the DISTINCT query returns {1, 2}, the plain one {1, 1}, so as sets the
        // first is not within the second. `DISTINCT` before `LIMIT` would make both queries one.
        for (n, b) in [
            (
                "SELECT DISTINCT a FROM t ORDER BY a LIMIT 2",
                "SELECT a FROM t ORDER BY a LIMIT 2",
            ),
            // OFFSET: {2} against {1}
            (
                "SELECT DISTINCT a FROM t ORDER BY a LIMIT 1 OFFSET 1",
                "SELECT a FROM t ORDER BY a LIMIT 1 OFFSET 1",
            ),
            // grouped: counts 1, 1, 2 for three keys, {1, 2} against {1, 1}
            (
                "SELECT DISTINCT COUNT(*) AS c FROM t GROUP BY k ORDER BY c LIMIT 2",
                "SELECT COUNT(*) AS c FROM t GROUP BY k ORDER BY c LIMIT 2",
            ),
            // the same with the limit in a pipe
            (
                "SELECT DISTINCT a FROM t ORDER BY a |> LIMIT 2",
                "SELECT a FROM t ORDER BY a |> LIMIT 2",
            ),
            (
                "FROM t |> SELECT DISTINCT a |> ORDER BY a |> LIMIT 2",
                "FROM t |> SELECT a |> ORDER BY a |> LIMIT 2",
            ),
        ] {
            let r = contained_as_set(n, b, None);
            assert!(!r.contained(), "{n} in {b}: {r:?}");
        }
        // the same pairs are not bag-contained either
        for (n, b) in [
            (
                "SELECT DISTINCT a FROM t ORDER BY a LIMIT 2",
                "SELECT a FROM t ORDER BY a LIMIT 2",
            ),
            (
                "SELECT DISTINCT a FROM t ORDER BY a LIMIT 1 OFFSET 1",
                "SELECT a FROM t ORDER BY a LIMIT 1 OFFSET 1",
            ),
        ] {
            assert_not_proven(n, b);
        }
    }

    #[test]
    fn the_set_observation_stays_outside_a_pipe() {
        // `SELECT a FROM t |> AGGREGATE COUNT(*)` over 1, 1 counts 2 rows; with the DISTINCT before
        // the aggregate it would count 1
        let (n, b) = (
            "SELECT a FROM t |> AGGREGATE COUNT(*) AS c",
            "SELECT DISTINCT a FROM t |> AGGREGATE COUNT(*) AS c",
        );
        let r = contained_as_set(n, b, None);
        assert!(!r.contained(), "{n} in {b}: {r:?}");
        let r = contained_as_set(b, n, None);
        assert!(!r.contained(), "{b} in {n}: {r:?}");
    }

    #[test]
    fn distinct_root_adds_distinct_after_what_selects_rows() {
        let root_distinct = |q: &Query| root_select(q).is_some_and(|s| s.distinct);
        // nothing runs after the root select: DISTINCT goes on it, as before
        let q = distinct_root(&parsed("SELECT a FROM t ORDER BY a"));
        assert!(root_distinct(&q) && q.pipes.is_empty());
        let q = distinct_root(&parsed("SELECT a, SUM(b) AS s FROM t GROUP BY a"));
        assert!(root_distinct(&q) && q.pipes.is_empty());
        // a limit, or a pipe, reads the root select's rows: the observation comes after them
        for sql in [
            "SELECT a FROM t ORDER BY a LIMIT 2",
            "SELECT a FROM t ORDER BY a LIMIT 2 OFFSET 1",
            "SELECT a FROM t ORDER BY a |> LIMIT 2",
            "SELECT a FROM t |> AGGREGATE COUNT(*) AS c",
            "SELECT a FROM t |> WHERE a > 1 |> SELECT a",
        ] {
            let before = parsed(sql);
            let q = distinct_root(&before);
            assert!(!root_distinct(&q), "{sql}");
            assert_eq!(q.limit, before.limit, "{sql}");
            assert_eq!(q.pipes.len(), before.pipes.len() + 1, "{sql}");
            assert!(
                matches!(q.pipes.last(), Some(PipeOperator::Distinct)),
                "{sql}"
            );
        }
        // a set operation root and a `FROM` pipe start are left alone: a bag proof stands
        for sql in [
            "SELECT a FROM t UNION ALL SELECT a FROM u",
            "FROM t |> AGGREGATE COUNT(*) AS c",
        ] {
            let before = parsed(sql);
            assert_eq!(distinct_root(&before), before, "{sql}");
        }
    }

    #[test]
    fn limited_queries_keep_the_proofs_that_do_not_rely_on_the_observation() {
        let ordered = "SELECT a FROM t ORDER BY a LIMIT 2";
        let distinct_ordered = "SELECT DISTINCT a FROM t ORDER BY a LIMIT 2";
        // a declared unique key orders the rows totally: a query is equal to itself, with or
        // without DISTINCT, under both semantics
        let keyed = ProverSchema::new().with_table(
            "t",
            crate::schema::TableSchema::new(["a"]).with_unique_key(["a"]),
        );
        for sem in [ContainmentSemantics::Bag, ContainmentSemantics::Set] {
            for q in [
                ordered,
                distinct_ordered,
                "SELECT DISTINCT a FROM t ORDER BY a LIMIT 2 OFFSET 1",
            ] {
                let r = check_containment_with(q, q, Some(&keyed), sem, &SearchConfig::default());
                assert!(r.contained(), "{q} {sem:?}: {r:?}");
                assert_eq!(r.method.as_deref(), Some("equal"), "{q} {sem:?}");
            }
        }
        // the observation stays outside the limit with a key too: `a` is unique, so DISTINCT
        // changes nothing, and nothing may refute that
        let r = contained_as_set(distinct_ordered, ordered, Some(&keyed));
        assert_ne!(r.status, ContainmentStatus::NotContained, "{r:?}");
        // as sets a limited plain query is within its limited DISTINCT self (its rows are among
        // the first two distinct values); that is not proven, but must not be refuted either
        let r = contained_as_set(ordered, distinct_ordered, None);
        assert_ne!(r.status, ContainmentStatus::NotContained, "{r:?}");
        // without a limit the set observation is unchanged
        let r = contained_as_set("SELECT a FROM t", "SELECT DISTINCT a FROM t", None);
        assert!(r.contained(), "{r:?}");
    }

    #[test]
    fn stable_calls_and_routines_stay_assumptions_of_a_stronger_filter() {
        let r = assert_proven_by(
            "SELECT a FROM t WHERE a > 10 AND a < CURRENT_DATE()",
            "SELECT a FROM t WHERE a > 5 AND a < CURRENT_DATE()",
            "stronger filter over the same rows",
        );
        assert!(
            r.assumptions
                .iter()
                .any(|a| a.starts_with("CURRENT_DATE/CURRENT_TIMESTAMP-style calls")),
            "{r:?}"
        );
        let r = assert_proven_by(
            "SELECT a FROM t WHERE a > 10 AND my_ds.f(b) > 0",
            "SELECT a FROM t WHERE a > 5 AND my_ds.f(b) > 0",
            "stronger filter over the same rows",
        );
        assert!(
            r.assumptions
                .iter()
                .any(|a| a == crate::canonical::ROUTINE_ASSUMPTION),
            "{r:?}"
        );
    }

    #[test]
    fn per_row_volatile_conjuncts_block_a_stronger_filter() {
        // independent draws: the narrow draw can keep a row the broad draw drops
        assert_not_proven(
            "SELECT a FROM t WHERE a > 10 AND RAND() < 0.5",
            "SELECT a FROM t WHERE a > 5 AND RAND() < 0.5",
        );
        assert_not_proven(
            "SELECT a FROM t WHERE a > 10",
            "SELECT a FROM t WHERE a > 5 AND RAND() < 0.5",
        );
        assert_not_proven(
            "SELECT a FROM t WHERE a > 10 AND RAND() < 0.5",
            "SELECT a FROM t WHERE a > 5",
        );
        // two draws are not one predicate: this "contradiction" can be satisfied
        assert_not_proven(
            "SELECT a FROM t WHERE RAND() < 0.5 AND NOT (RAND() < 0.5)",
            "SELECT a FROM t WHERE a > 100",
        );
        assert_not_proven(
            "SELECT a, RAND() AS r FROM t WHERE a > 10",
            "SELECT a, RAND() AS r FROM t WHERE a > 5",
        );
    }

    #[test]
    fn stronger_filter_controls_without_limits_or_volatility() {
        for (n, b) in [
            (
                "SELECT a FROM t WHERE a > 10",
                "SELECT a FROM t WHERE a > 5",
            ),
            (
                "SELECT a FROM t WHERE a > 10 ORDER BY a",
                "SELECT a FROM t WHERE a > 5 ORDER BY a",
            ),
            (
                "SELECT a FROM t WHERE a > 10 AND b < 3",
                "SELECT a FROM t WHERE a > 5 AND b < 3",
            ),
        ] {
            let r = check_containment(n, b, None);
            assert!(r.contained(), "{n}: {r:?}");
            assert_eq!(
                r.method.as_deref(),
                Some("stronger filter over the same rows")
            );
        }
    }

    #[test]
    fn stronger_filter_discloses_the_nan_assumption() {
        let r = check_containment(
            "SELECT a FROM t WHERE a > 10",
            "SELECT a FROM t WHERE a > 5",
            None,
        );
        assert!(r.contained(), "{r:?}");
        assert!(
            r.assumptions
                .iter()
                .any(|a| a == crate::canonical::NAN_ASSUMPTION),
            "{r:?}"
        );
    }

    #[test]
    fn non_null_does_not_rule_out_nan() {
        // (a < 5 OR a >= 5) is TRUE for every non-NULL value only if FLOAT64 has no NaN
        for broad in [
            "SELECT a FROM t WHERE (a < 5 OR a >= 5) AND b > 5",
            "SELECT a FROM t WHERE (a <= 5 OR a > 5) AND b > 5",
            "SELECT a FROM t WHERE a = a AND b > 5",
        ] {
            let r = check_containment(
                "SELECT a FROM t WHERE a IS NOT NULL AND b > 10",
                broad,
                None,
            );
            assert_eq!(r.status, ContainmentStatus::Unknown, "{broad}: {r:?}");
        }
    }

    #[test]
    fn distinct_within_bag_is_sound() {
        let r = check_containment("SELECT DISTINCT a FROM t", "SELECT a FROM t", None);
        assert!(r.contained(), "{r:?}");
        assert!(
            r.method
                .as_deref()
                .is_some_and(|m| m.starts_with("distinct within bag")),
            "{r:?}"
        );
        // Composes with stronger filter.
        let r = check_containment(
            "SELECT DISTINCT a FROM t WHERE a > 10",
            "SELECT a FROM t WHERE a > 5",
            None,
        );
        assert!(r.contained(), "{r:?}");
        // Reverse direction is NOT contained as bags.
        let rev = check_containment("SELECT a FROM t", "SELECT DISTINCT a FROM t", None);
        assert_eq!(rev.status, ContainmentStatus::NotContained, "{rev:?}");
        // DISTINCT before LIMIT must not be stripped.
        let limited = check_containment(
            "SELECT DISTINCT a FROM t ORDER BY a LIMIT 2",
            "SELECT a FROM t ORDER BY a LIMIT 2",
            None,
        );
        assert!(!limited.contained(), "{limited:?}");
    }

    #[test]
    fn equality_implies_positive_in_list_soundly() {
        for (narrow, broad) in [
            (
                "SELECT a FROM t WHERE x = 'A'",
                "SELECT a FROM t WHERE x IN ('A', 'B')",
            ),
            (
                "SELECT a FROM t WHERE 'A' = x",
                "SELECT a FROM t WHERE x IN ('A', 'B')",
            ),
            (
                "SELECT a FROM t WHERE x = 'A'",
                "SELECT a FROM t WHERE x IN ('A', 'B', NULL)",
            ),
            (
                "SELECT a FROM t WHERE x = 'A' AND y > 10",
                "SELECT a FROM t WHERE x IN ('A', 'B') AND y > 5",
            ),
            (
                "SELECT a FROM t WHERE x = 'A'",
                "SELECT a FROM t WHERE x IN ('A', 'B') OR z = 1",
            ),
        ] {
            let r = check_containment(narrow, broad, None);
            assert!(r.contained(), "{narrow} <= {broad}: {r:?}");
        }
        // Negative/unsound cases must not be proven contained.
        for (narrow, broad) in [
            (
                "SELECT a FROM t WHERE x = 'A'",
                "SELECT a FROM t WHERE x IN ('B', 'C')",
            ),
            (
                "SELECT a FROM t WHERE x IN ('A', 'B')",
                "SELECT a FROM t WHERE x = 'A'",
            ),
            (
                "SELECT a FROM t WHERE x = 'A'",
                "SELECT a FROM t WHERE x NOT IN ('A', 'B')",
            ),
            // Case-insensitive collation could equate 'a' and 'A'.
            (
                "SELECT a FROM t WHERE x = 'a'",
                "SELECT a FROM t WHERE x NOT IN ('A', 'B')",
            ),
            // NULL is never matched by `IN ('A', NULL)`.
            (
                "SELECT a FROM t WHERE x IS NULL",
                "SELECT a FROM t WHERE x IN ('A', NULL)",
            ),
            (
                "SELECT a FROM t WHERE x IS NOT NULL",
                "SELECT a FROM t WHERE x IN ('A', NULL)",
            ),
        ] {
            let r = check_containment(narrow, broad, None);
            assert!(!r.contained(), "{narrow} <= {broad}: {r:?}");
        }
    }

    #[test]
    fn limit_without_offset_is_within_unlimited_query() {
        for sem in [ContainmentSemantics::Bag, ContainmentSemantics::Set] {
            for (narrow, broad) in [
                ("SELECT a FROM t LIMIT 5", "SELECT a FROM t"),
                ("SELECT a FROM t ORDER BY a DESC LIMIT 5", "SELECT a FROM t"),
                (
                    "SELECT a FROM t WHERE x = 'A' LIMIT 5",
                    "SELECT a FROM t WHERE x IN ('A', 'B')",
                ),
            ] {
                let r = check_containment_with(narrow, broad, None, sem, &SearchConfig::default());
                assert!(r.contained(), "{sem:?}: {narrow} <= {broad}: {r:?}");
                assert!(
                    r.method
                        .as_deref()
                        .is_some_and(|m| m.starts_with("limit within unlimited")),
                    "{r:?}"
                );
            }
            // Reverse direction, OFFSET, and limited broad query are refused.
            for (narrow, broad) in [
                ("SELECT a FROM t", "SELECT a FROM t LIMIT 5"),
                ("SELECT a FROM t LIMIT 5 OFFSET 2", "SELECT a FROM t"),
                ("SELECT a FROM t LIMIT 5", "SELECT a FROM t LIMIT 10"),
            ] {
                let r = check_containment_with(narrow, broad, None, sem, &SearchConfig::default());
                assert!(!r.contained(), "{sem:?}: {narrow} <= {broad}: {r:?}");
            }
        }
        // Composes with distinct-within-bag, while refusing plain-within-distinct as bags.
        let r = check_containment("SELECT DISTINCT a FROM t LIMIT 5", "SELECT a FROM t", None);
        assert!(r.contained(), "{r:?}");
        let rev = check_containment("SELECT a FROM t LIMIT 5", "SELECT DISTINCT a FROM t", None);
        assert!(!rev.contained(), "{rev:?}");
    }

    #[test]
    fn limit_bound_holds_with_deterministic_order_by() {
        let mut unique = ProverSchema::new();
        unique.add_table(
            "orders",
            crate::schema::TableSchema::new(["id", "amount"]).with_unique_key(["id"]),
        );
        for sem in [ContainmentSemantics::Bag, ContainmentSemantics::Set] {
            for (narrow, broad, schema) in [
                (
                    "SELECT a FROM t ORDER BY a LIMIT 5",
                    "SELECT a FROM t ORDER BY a LIMIT 10",
                    None,
                ),
                (
                    "SELECT a FROM t ORDER BY a DESC LIMIT 5",
                    "SELECT a FROM t ORDER BY a DESC LIMIT 10",
                    None,
                ),
                (
                    "SELECT id, amount FROM orders ORDER BY id LIMIT 5",
                    "SELECT id, amount FROM orders ORDER BY id LIMIT 10",
                    Some(&unique),
                ),
                (
                    "SELECT DISTINCT a, b FROM t ORDER BY a, b LIMIT 3",
                    "SELECT DISTINCT a, b FROM t ORDER BY a, b LIMIT 8",
                    None,
                ),
                ("SELECT a FROM t LIMIT 0", "SELECT a FROM t LIMIT 10", None),
            ] {
                let r =
                    check_containment_with(narrow, broad, schema, sem, &SearchConfig::default());
                assert!(r.contained(), "{sem:?}: {narrow} <= {broad}: {r:?}");
                assert_eq!(r.method.as_deref(), Some("limit bound"), "{r:?}");
            }
            for (narrow, broad, schema) in [
                // Missing ORDER BY: arbitrary tie choice can pick different rows.
                ("SELECT a FROM t LIMIT 5", "SELECT a FROM t LIMIT 10", None),
                // Larger LIMIT is not contained in smaller LIMIT.
                (
                    "SELECT a FROM t ORDER BY a LIMIT 10",
                    "SELECT a FROM t ORDER BY a LIMIT 5",
                    None,
                ),
                // Different sort direction.
                (
                    "SELECT a FROM t ORDER BY a ASC LIMIT 5",
                    "SELECT a FROM t ORDER BY a DESC LIMIT 10",
                    None,
                ),
                // Non-unique ORDER BY without covering all output columns.
                (
                    "SELECT id, amount FROM orders ORDER BY id LIMIT 5",
                    "SELECT id, amount FROM orders ORDER BY id LIMIT 10",
                    None,
                ),
                // OFFSET breaks prefix argument.
                (
                    "SELECT a FROM t ORDER BY a LIMIT 5 OFFSET 1",
                    "SELECT a FROM t ORDER BY a LIMIT 10",
                    None,
                ),
                // Stronger filter under LIMIT is not safe.
                (
                    "SELECT a FROM t WHERE a > 10 ORDER BY a LIMIT 5",
                    "SELECT a FROM t WHERE a > 5 ORDER BY a LIMIT 10",
                    None,
                ),
            ] {
                let r =
                    check_containment_with(narrow, broad, schema, sem, &SearchConfig::default());
                assert!(!r.contained(), "{sem:?}: {narrow} <= {broad}: {r:?}");
            }
        }
    }

    #[test]
    fn in_list_subset_is_contained_in_superset() {
        for (narrow, broad) in [
            (
                "SELECT a FROM t WHERE x IN ('a', 'b')",
                "SELECT a FROM t WHERE x IN ('a', 'b', 'c')",
            ),
            (
                "SELECT a FROM t WHERE x IN (1, 2)",
                "SELECT a FROM t WHERE x IN (3, 2, 1)",
            ),
            (
                "SELECT a FROM t WHERE x IN ('a', 'b')",
                "SELECT a FROM t WHERE x IN ('a', NULL, 'b', 'c')",
            ),
            (
                "SELECT a FROM t WHERE x IN ('a', NULL)",
                "SELECT a FROM t WHERE x IN ('a', 'b')",
            ),
            (
                "SELECT a FROM t WHERE x IN (1, 2) AND y > 10",
                "SELECT a FROM t WHERE x IN (1, 2, 3) AND y > 5",
            ),
        ] {
            let r = check_containment(narrow, broad, None);
            assert!(r.contained(), "{narrow} <= {broad}: {r:?}");
        }
        for (narrow, broad) in [
            (
                "SELECT a FROM t WHERE x IN ('a', 'd')",
                "SELECT a FROM t WHERE x IN ('a', 'b', 'c')",
            ),
            // Mixed literal types.
            (
                "SELECT a FROM t WHERE x IN (1, 2)",
                "SELECT a FROM t WHERE x IN ('1', '2', '3')",
            ),
            // Different LHS expression.
            (
                "SELECT a FROM t WHERE x IN (1, 2)",
                "SELECT a FROM t WHERE y IN (1, 2, 3)",
            ),
            // NOT IN flips direction and is sensitive to NULL.
            (
                "SELECT a FROM t WHERE x NOT IN ('a', 'b')",
                "SELECT a FROM t WHERE x NOT IN ('a')",
            ),
        ] {
            let r = check_containment(narrow, broad, None);
            assert!(!r.contained(), "{narrow} <= {broad}: {r:?}");
        }
    }
}
