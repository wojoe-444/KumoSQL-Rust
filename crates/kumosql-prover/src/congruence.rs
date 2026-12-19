//! Prove an edit by congruence: the changed subtrees, each proven by the existing prover, plus a
//! context that is identical on both sides.
//!
//! A whole-query proof fails on blockers that have nothing to do with the edit: an unstable
//! `QUALIFY ROW_NUMBER()` in one CTE blocks a refactor of another. [`prove_by_congruence`] aligns
//! the two parse trees, finds the smallest changed subtrees, proves each one with
//! [`crate::prove_equivalent`]'s machinery and checks that everything outside them is the same
//! tree on both sides.
//!
//! # What is a changed subtree
//!
//! * a CTE body (`with:name`);
//! * a derived table that opens a `FROM` clause (`from:alias`);
//! * a branch of a set operation (`branch:N`);
//! * the `body` of a block whose own query changed while its CTEs did not.
//!
//! A change to one projection item (or a `WHERE`, `GROUP BY`, ...) sits in the query block that
//! holds it: the block is the unit proven, because an item can only be judged under the facts of
//! its own `FROM` and `WHERE`. [`ChangedSubtree::changed`] names the clauses that differ.
//!
//! # Why it is sound
//!
//! Replace every changed subtree on both sides by the same opaque relation. The two queries are
//! then the same tree: `Q_L = S[H_L]` and `Q_R = S[H_R]`. Each pair `(H_L, H_R)` is proven by the
//! existing prover to return the same bag with the same output column names in the same
//! positions, for every database (the CTE names the subtree reads are opaque tables, so the proof
//! holds whatever they contain), and the prover's own nondeterminism gate has accepted both. A
//! deterministic context applied to bag-equal inputs with the same columns returns bag-equal
//! results, so `Q_L` and `Q_R` are equal. Positions need nothing more: a reader of a changed CTE
//! by position, by `SELECT *`, by `UNION` or by `USING` sees the same columns in the same order
//! because every changed subtree's output columns were proven equal by position and name.
//!
//! The context is judged by the prover as well (it proves the context identical to itself, with
//! the changed subtrees opaque). A hard blocker (`RAND`, `LIMIT` without `ORDER BY`, ...) there
//! refuses congruence. Tie-dependent sites (`ROW_NUMBER` over tied rows, `ANY_VALUE`, ...) are
//! admitted only under the named [`SHARED_CHOICE_ASSUMPTION`], and only when the caller states it
//! ([`CongruenceOptions::shared_choice`]); they are reported as data-quality findings
//! ([`SharedNondeterminism`]) either way. The assumption text is not one the admission module
//! recognizes, so it stays an external premise and the default [`crate::AdmissionPolicy`] refuses
//! automatic use of such a proof.
//!
//! A relation that holds a tie-dependent site (or reads one) and is referenced more than once
//! refuses congruence: BigQuery may evaluate each reference separately, so one proof for "the
//! relation" says nothing about each reference.
//!
//! # Fallback
//!
//! Congruence applies to bag comparisons that compare output names. When the trees cannot be
//! aligned, the context differs, a changed subtree is not proven or the context is not stable,
//! [`prove_by_congruence`] returns the whole-query proof and says why in
//! [`CongruenceResult::fallback_reason`].

use std::collections::HashSet;

use kumosql_sql::ast::*;
use serde::Serialize;

use crate::equivalence::{
    build_bag_verifier_sql, prove_equivalent, prove_parsed, EquivalenceResult, EquivalenceStatus,
    ProveOptions,
};
use crate::schema::ProverSchema;
use crate::smt::SAME_TIE_BREAKING_ASSUMPTION;
use crate::sqlx::Input;
use crate::util::dedup;

/// The proof method of a result proven by congruence.
pub const CONGRUENCE_METHOD: &str = "proven by congruence";

/// What a proof rests on when the unchanged context holds a nondeterministic choice (tie-breaking
/// or row selection). Not recognized by [`crate::admission`], so it is an external premise: the
/// default policy never admits a change that rests on it.
pub const SHARED_CHOICE_ASSUMPTION: &str =
    "the engine makes the same arbitrary choice for identical inputs: an unchanged tie-breaking or row-selection site returns the same rows on both sides when its inputs are equal as bags";

const HOLE_TABLE: &str = "__kumo_hole_";

/// How to prove by congruence.
#[derive(Clone, Debug, Default)]
pub struct CongruenceOptions {
    /// Options of every proof, the whole-query fallback included. Congruence needs the default
    /// bag comparison with output names (`ignore_row_order` and `compare_names` both true).
    pub prove: ProveOptions,
    /// State [`SHARED_CHOICE_ASSUMPTION`]: admit a context whose unchanged nondeterministic sites
    /// are fed by inputs proved equal. Off by default, when such a context stays unproven.
    pub shared_choice: bool,
}

impl CongruenceOptions {
    pub fn new(prove: ProveOptions) -> Self {
        CongruenceOptions {
            prove,
            shared_choice: false,
        }
    }

    /// State the shared-choice assumption.
    pub fn with_shared_choice(mut self, on: bool) -> Self {
        self.shared_choice = on;
        self
    }
}

/// What kind of construct a changed subtree is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SubtreeKind {
    CteBody,
    DerivedTable,
    SetOperationBranch,
    /// The query of a block (its select, order and limit) when only that changed.
    Body,
}

/// One changed subtree and how it was proven.
#[derive(Debug, Clone, Serialize)]
pub struct ChangedSubtree {
    /// `/`-separated segments from the query: `with:name`, `from:alias`, `branch:N`, `body`.
    pub path: String,
    pub kind: SubtreeKind,
    /// The clauses that differ inside the subtree (`projection item 2 (revenue)`, `WHERE`, ...).
    pub changed: Vec<String>,
    /// `proven` or `not_proven` (or `not_attempted` when the context already refused).
    pub status: String,
    /// The existing prover's method for this subtree.
    pub proof_method: Option<String>,
    /// What the subtree's proof rests on.
    pub assumptions: Vec<String>,
    /// Why the subtree was not proven, or what it was proven with.
    pub reason: String,
}

/// A tie-dependent clause that both queries share unchanged: a data-quality finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SharedNondeterminism {
    /// `WITH name`, `query` or `subquery alias`.
    pub location: String,
    pub function: String,
    /// The unstable clause.
    pub clause: String,
    /// The output columns whose values can change from run to run.
    pub columns: Vec<String>,
    /// A deterministic tiebreak.
    pub suggestion: String,
}

/// The outcome of [`prove_by_congruence`].
#[derive(Debug, Clone, Serialize)]
pub struct CongruenceResult {
    /// The verdict: proven by congruence, or the whole-query result when congruence did not apply.
    pub result: EquivalenceResult,
    /// The verdict was reached by congruence.
    pub congruence: bool,
    /// Why congruence did not apply (set exactly when `congruence` is false).
    pub fallback_reason: Option<String>,
    /// Every changed subtree found, with its proof.
    pub subtrees: Vec<ChangedSubtree>,
    /// Unstable clauses both sides share (see [`SHARED_CHOICE_ASSUMPTION`]).
    pub shared_nondeterminism: Vec<SharedNondeterminism>,
}

impl CongruenceResult {
    pub fn proven(&self) -> bool {
        self.result.proven()
    }
}

/// Prove two queries equivalent by congruence, or fall back to the whole-query proof.
pub fn prove_by_congruence(left: &str, right: &str, opts: &CongruenceOptions) -> CongruenceResult {
    match attempt(left, right, opts) {
        Ok(done) => done,
        Err(fallback) => {
            let result = prove_equivalent(left, right, &opts.prove);
            CongruenceResult {
                result,
                congruence: false,
                fallback_reason: Some(fallback.reason),
                subtrees: fallback.subtrees,
                shared_nondeterminism: fallback.findings,
            }
        }
    }
}

struct Fallback {
    reason: String,
    subtrees: Vec<ChangedSubtree>,
    findings: Vec<SharedNondeterminism>,
}

impl Fallback {
    fn new(reason: impl Into<String>) -> Self {
        Fallback {
            reason: reason.into(),
            subtrees: Vec::new(),
            findings: Vec::new(),
        }
    }
}

fn parse_query(sql: &str, side: &str, extended: bool) -> Result<Query, Fallback> {
    let parse = if extended {
        kumosql_sql::parse_statements_extended
    } else {
        kumosql_sql::parse_statements
    };
    let statements =
        parse(sql).map_err(|_| Fallback::new(format!("the {side} query does not parse")))?;
    match <[Statement; 1]>::try_from(statements) {
        Ok([Statement::Query(q)]) => Ok(*q),
        _ => Err(Fallback::new(format!(
            "the {side} SQL is not a single query"
        ))),
    }
}

fn unit_options(opts: &ProveOptions) -> ProveOptions {
    ProveOptions {
        counterexamples: false,
        conditional: false,
        oracle: None,
        ..opts.clone()
    }
}

fn attempt(
    left: &str,
    right: &str,
    opts: &CongruenceOptions,
) -> Result<CongruenceResult, Fallback> {
    if !opts.prove.ignore_row_order || !opts.prove.compare_names {
        return Err(Fallback::new(
            "congruence compares result bags with output names; this comparison asked for row order or positional names",
        ));
    }
    let (li, ri) = Input::pair(left, right).map_err(Fallback::new)?;
    if li.dynamic || ri.dynamic {
        return Err(Fallback::new(
            "dynamic SQLX expressions can expand to arbitrary SQL; compile the SQLX for congruence",
        ));
    }
    let bound = opts
        .prove
        .schema
        .as_ref()
        .and_then(|s| li.schema(s))
        .map(|s| opts.prove.clone().with_schema(s));
    let prove = bound.as_ref().unwrap_or(&opts.prove);
    let (l, l_unwrapped) = unwrap_identity(parse_query(&li.sql, "left", prove.extended_syntax)?);
    let (r, r_unwrapped) = unwrap_identity(parse_query(&ri.sql, "right", prove.extended_syntax)?);
    if l.is_pipe() || r.is_pipe() {
        return Err(Fallback::new("pipe syntax is not aligned"));
    }
    if let Some(name) = shadowed_declared_table(&l, &r, prove.schema.as_ref()) {
        return Err(Fallback::new(format!(
            "the CTE {name} has the name of a declared table; its facts could be read for the CTE"
        )));
    }

    let mut aligner = Aligner::default();
    let skeleton = match aligner.align_query(&l, &r, "", 0, true) {
        Some(s) => s,
        None if l.with.is_none() && r.with.is_none() => {
            return Err(Fallback::new(
                "the whole query changed: no CTE body, derived table or set-operation branch holds the change",
            ))
        }
        None => {
            return Err(Fallback::new(format!(
                "the contexts differ outside the changed subtrees: {}",
                aligner.why.unwrap_or_else(|| {
                    "the change is not confined to a CTE body, derived table or set-operation branch"
                        .into()
                })
            )))
        }
    };
    let holes = aligner.holes;
    let mut subtrees: Vec<ChangedSubtree> = holes
        .iter()
        .map(|h| ChangedSubtree {
            path: h.path.clone(),
            kind: h.kind,
            changed: changed_parts(&h.left, &h.right),
            status: "not_attempted".into(),
            proof_method: None,
            assumptions: Vec::new(),
            reason: String::new(),
        })
        .collect();
    if holes.len() == 1 && holes[0].left == l && holes[0].right == r {
        return Err(Fallback::new(
            "the whole query changed: there is no smaller subtree to prove",
        ));
    }

    let unit = unit_options(prove);
    let schema = prove.schema.as_ref();

    // The context: every unchanged part, with the changed subtrees opaque.
    if let Some(name) =
        multiply_read_choice(&l, schema).or_else(|| multiply_read_choice(&r, schema))
    {
        return Err(Fallback {
            reason: format!(
                "the relation {name} holds a nondeterministic choice and is read more than once; each reference may be evaluated separately"
            ),
            subtrees,
            findings: Vec::new(),
        });
    }
    let probe = prove_parsed(
        &skeleton,
        &skeleton,
        &ProveOptions {
            same_tie_breaking: true,
            ..unit.clone()
        },
        false,
        &[],
    );
    if !probe.proven() {
        let why = probe.diagnostics.first().cloned().unwrap_or(probe.reason);
        return Err(Fallback {
            reason: format!("the unchanged context was not shown stable: {why}"),
            subtrees,
            findings: Vec::new(),
        });
    }
    let (sites, context_assumptions): (Vec<String>, Vec<String>) = probe
        .assumptions
        .iter()
        .cloned()
        .partition(|a| a.starts_with(SAME_TIE_BREAKING_ASSUMPTION));
    let sites: Vec<String> = sites
        .iter()
        .map(|a| {
            a.trim_start_matches(SAME_TIE_BREAKING_ASSUMPTION)
                .trim_start_matches(": ")
                .to_string()
        })
        .collect();
    let findings = shared_findings(&skeleton, &sites, schema);
    let mut assumptions = context_assumptions;
    if !sites.is_empty() {
        if prove.same_tie_breaking {
            assumptions.extend(
                sites
                    .iter()
                    .map(|s| format!("{SAME_TIE_BREAKING_ASSUMPTION}: {s}")),
            );
        } else if opts.shared_choice {
            assumptions.push(SHARED_CHOICE_ASSUMPTION.to_string());
        } else {
            return Err(Fallback {
                reason: format!(
                    "the unchanged context holds {} nondeterministic site(s) that both sides share; state the shared-choice assumption to prove it",
                    sites.len()
                ),
                subtrees,
                findings,
            });
        }
    }

    // The changed subtrees.
    let defs = inlinable_definitions(&l, &r, schema);
    let mut diagnostics = Vec::new();
    for (side, unwrapped) in [("left", l_unwrapped), ("right", r_unwrapped)] {
        if unwrapped {
            diagnostics.push(format!(
                "the {side} query was read through an identity projection over a derived table"
            ));
        }
    }
    for (i, hole) in holes.iter().enumerate() {
        let outcome = prove_unit(hole, &unit, &defs);
        subtrees[i].status = if outcome.proven {
            "proven"
        } else {
            "not_proven"
        }
        .into();
        subtrees[i].proof_method = outcome.method.clone();
        subtrees[i].assumptions = outcome.assumptions.clone();
        subtrees[i].reason = outcome.reason.clone();
        if outcome.proven {
            assumptions.extend(outcome.assumptions);
            diagnostics.push(format!(
                "changed subtree {} ({}): {}",
                hole.path,
                kind_name(hole.kind),
                outcome.method.unwrap_or_else(|| outcome.reason.clone())
            ));
        } else {
            let reason = format!(
                "the changed subtree {} was not proven equivalent: {}",
                hole.path, outcome.reason
            );
            for s in subtrees.iter_mut().skip(i + 1) {
                s.status = "not_attempted".into();
            }
            return Err(Fallback {
                reason,
                subtrees,
                findings,
            });
        }
    }

    let mut assumptions = dedup(assumptions);
    li.restore_assumptions(&mut assumptions);
    let paths: Vec<&str> = holes.iter().map(|h| h.path.as_str()).collect();
    let mut result = EquivalenceResult::unknown(if holes.is_empty() {
        "no subtree changed; the unchanged context is the same on both sides".to_string()
    } else {
        format!(
            "{} changed subtree(s) ({}), each proven equivalent with the same output columns, and the context outside them is identical",
            holes.len(),
            paths.join(", ")
        )
    });
    result.status = EquivalenceStatus::Proven;
    result.proof_method = Some(CONGRUENCE_METHOD.into());
    result.assumptions = assumptions;
    result.diagnostics = diagnostics;
    if !li.interpolated() {
        result.verifier_sql = build_bag_verifier_sql(&li.sql, &ri.sql);
    }
    Ok(CongruenceResult {
        result,
        congruence: true,
        fallback_reason: None,
        subtrees,
        shared_nondeterminism: findings,
    })
}

fn kind_name(kind: SubtreeKind) -> &'static str {
    match kind {
        SubtreeKind::CteBody => "CTE body",
        SubtreeKind::DerivedTable => "derived table",
        SubtreeKind::SetOperationBranch => "set-operation branch",
        SubtreeKind::Body => "query body",
    }
}

// ------------------------------------------------------------------ identity wrappers

/// `SELECT a, b FROM (Q) AS t` where `a, b` are exactly the output names of `Q`, in order (or
/// `SELECT *`): the same rows as `Q`. A derivation query over an inlined model has this shape.
/// Returns the query read through such wrappers and whether any was removed.
fn unwrap_identity(mut q: Query) -> (Query, bool) {
    let mut removed = false;
    loop {
        let inner = match &q {
            Query {
                with: None,
                body: SetExpr::Select(select),
                order_by,
                limit: None,
                pipes,
            } if order_by.is_empty() && pipes.is_empty() => identity_inner(select),
            _ => None,
        };
        match inner {
            Some(inner) => {
                q = inner;
                removed = true;
            }
            None => return (q, removed),
        }
    }
}

fn identity_inner(select: &Select) -> Option<Query> {
    if select.distinct
        || select.select_as.is_some()
        || select.where_clause.is_some()
        || select.group_by.is_some()
        || select.having.is_some()
        || select.qualify.is_some()
        || !select.window.is_empty()
    {
        return None;
    }
    let [TableWithJoins {
        relation:
            TableFactor::Derived {
                subquery,
                alias,
                sample: None,
            },
        joins,
    }] = select.from.as_slice()
    else {
        return None;
    };
    if !joins.is_empty() {
        return None;
    }
    match select.projection.as_slice() {
        [SelectItem::Wildcard(options)] if *options == WildcardOptions::default() => {
            return Some((**subquery).clone());
        }
        _ => {}
    }
    let names = subquery.output_names()?;
    if names.len() != select.projection.len() {
        return None;
    }
    for (item, name) in select.projection.iter().zip(&names) {
        let SelectItem::Expr { expr, alias: out } = item else {
            return None;
        };
        let read = match expr {
            Expr::Identifier(id) => id.value.clone(),
            Expr::CompoundIdentifier(parts) => match parts.as_slice() {
                [t, c] if alias.as_ref() == Some(t) => c.value.clone(),
                _ => return None,
            },
            _ => return None,
        };
        let named = out.as_ref().map_or(&read, |o| &o.value);
        if read != *name || named != name {
            return None;
        }
    }
    // Duplicate output names would make a bare reference ambiguous.
    let distinct: HashSet<&String> = names.iter().collect();
    (distinct.len() == names.len()).then(|| (**subquery).clone())
}

// ------------------------------------------------------------------ alignment

struct Hole {
    path: String,
    kind: SubtreeKind,
    left: Query,
    right: Query,
    /// How many CTEs of the outermost `WITH` are in scope here (the ones before it).
    visible: usize,
}

#[derive(Default)]
struct Aligner {
    holes: Vec<Hole>,
    why: Option<String>,
}

fn join(path: &str, segment: String) -> String {
    if path.is_empty() {
        segment
    } else {
        format!("{path}/{segment}")
    }
}

fn hole_select(id: usize) -> Select {
    let mut select = Select::new(vec![SelectItem::Wildcard(WildcardOptions::default())]);
    select.from = vec![TableWithJoins::table(ObjectName(vec![Ident::new(
        format!("{HOLE_TABLE}{id}"),
    )]))];
    select
}

fn hole_query(id: usize) -> Query {
    Query::from_select(hole_select(id))
}

impl Aligner {
    fn push(
        &mut self,
        path: String,
        kind: SubtreeKind,
        left: Query,
        right: Query,
        visible: usize,
    ) -> usize {
        self.holes.push(Hole {
            path,
            kind,
            left,
            right,
            visible,
        });
        self.holes.len() - 1
    }

    fn fail<T>(&mut self, why: &str) -> Option<T> {
        self.why = Some(why.to_string());
        None
    }

    /// The tree both queries share once every changed subtree is a hole, or `None`.
    fn align_query(
        &mut self,
        l: &Query,
        r: &Query,
        path: &str,
        visible: usize,
        root: bool,
    ) -> Option<Query> {
        if l == r {
            return Some(l.clone());
        }
        let start = self.holes.len();
        let mut skeleton = l.clone();
        let mut visible_main = visible;
        match (&l.with, &r.with) {
            (None, None) => {}
            (Some(a), Some(b)) => {
                if a.recursive || b.recursive {
                    return self.fail("a recursive WITH is not aligned");
                }
                if a.ctes.len() != b.ctes.len()
                    || a.ctes.iter().zip(&b.ctes).any(|(x, y)| x.name != y.name)
                {
                    return self
                        .fail("the WITH clauses define different CTEs, or in a different order");
                }
                if root {
                    visible_main = a.ctes.len();
                }
                for (i, (x, y)) in a.ctes.iter().zip(&b.ctes).enumerate() {
                    if x.query == y.query {
                        continue;
                    }
                    let p = join(path, format!("with:{}", x.name.value));
                    let vis = if root { i } else { visible };
                    let before = self.holes.len();
                    let sub = self.align_query(&x.query, &y.query, &p, vis, false);
                    let body = match sub {
                        Some(skel) if self.holes.len() > before => skel,
                        _ => {
                            self.holes.truncate(before);
                            let id = self.push(
                                p,
                                SubtreeKind::CteBody,
                                (*x.query).clone(),
                                (*y.query).clone(),
                                vis,
                            );
                            hole_query(id)
                        }
                    };
                    if let Some(with) = skeleton.with.as_mut() {
                        *with.ctes[i].query = body;
                    }
                }
            }
            _ => return self.fail("only one of the queries has a WITH clause"),
        }
        if l.body == r.body && l.order_by == r.order_by && l.limit == r.limit && l.pipes == r.pipes
        {
            return Some(skeleton);
        }
        let cte_holes = self.holes.len() > start;
        if l.order_by == r.order_by
            && l.limit == r.limit
            && l.pipes.is_empty()
            && r.pipes.is_empty()
        {
            let before = self.holes.len();
            let mut branch = 0;
            if let Some(body) = self.align_body(
                &l.body,
                &r.body,
                &join(path, "body".into()),
                visible_main,
                false,
                &mut branch,
            ) {
                if self.holes.len() > before {
                    skeleton.body = body;
                    return Some(skeleton);
                }
            }
            self.holes.truncate(before);
        }
        // The block's own query changed. Alone, it is the whole block (the caller's unit).
        if l.with.is_none() || (!root && !cte_holes) {
            return self.fail(
                "the change is not confined to a CTE body, derived table or set-operation branch",
            );
        }
        let main = |q: &Query| Query {
            with: None,
            body: q.body.clone(),
            order_by: q.order_by.clone(),
            limit: q.limit.clone(),
            pipes: q.pipes.clone(),
        };
        let id = self.push(
            join(path, "body".into()),
            SubtreeKind::Body,
            main(l),
            main(r),
            visible_main,
        );
        skeleton.body = SetExpr::Select(Box::new(hole_select(id)));
        skeleton.order_by.clear();
        skeleton.limit = None;
        skeleton.pipes.clear();
        Some(skeleton)
    }

    fn align_body(
        &mut self,
        l: &SetExpr,
        r: &SetExpr,
        path: &str,
        visible: usize,
        in_setop: bool,
        branch: &mut usize,
    ) -> Option<SetExpr> {
        match (l, r) {
            (
                SetExpr::SetOperation {
                    op,
                    quantifier,
                    mode,
                    corresponding,
                    left: ll,
                    right: lr,
                },
                SetExpr::SetOperation {
                    op: rop,
                    quantifier: rq,
                    mode: rmode,
                    corresponding: rcorr,
                    left: rl,
                    right: rr,
                },
            ) => {
                if op != rop || quantifier != rq || mode != rmode || corresponding != rcorr {
                    return self.fail("the set operations differ");
                }
                let a = self.align_body(ll, rl, path, visible, true, branch)?;
                let b = self.align_body(lr, rr, path, visible, true, branch)?;
                Some(SetExpr::SetOperation {
                    op: *op,
                    quantifier: *quantifier,
                    mode: *mode,
                    corresponding: corresponding.clone(),
                    left: Box::new(a),
                    right: Box::new(b),
                })
            }
            (SetExpr::Select(a), SetExpr::Select(b)) => {
                let index = *branch;
                *branch += 1;
                if a == b {
                    return Some(l.clone());
                }
                let p = if in_setop {
                    join(path, format!("branch:{}", index + 1))
                } else {
                    path.to_string()
                };
                if let Some(select) = self.align_select(a, b, &p, visible) {
                    return Some(SetExpr::Select(Box::new(select)));
                }
                if !in_setop {
                    return self.fail("the change is not confined to a derived table");
                }
                let id = self.push(
                    p,
                    SubtreeKind::SetOperationBranch,
                    Query::from_body(l.clone()),
                    Query::from_body(r.clone()),
                    visible,
                );
                Some(SetExpr::Select(Box::new(hole_select(id))))
            }
            (SetExpr::Query(a), SetExpr::Query(b)) => {
                let index = *branch;
                *branch += 1;
                if a == b {
                    return Some(l.clone());
                }
                let p = if in_setop {
                    join(path, format!("branch:{}", index + 1))
                } else {
                    path.to_string()
                };
                let before = self.holes.len();
                if let Some(skel) = self.align_query(a, b, &p, visible, false) {
                    if self.holes.len() > before {
                        return Some(SetExpr::Query(Box::new(skel)));
                    }
                }
                self.holes.truncate(before);
                if !in_setop {
                    return self.fail("the change is not confined to a parenthesized query");
                }
                let id = self.push(
                    p,
                    SubtreeKind::SetOperationBranch,
                    (**a).clone(),
                    (**b).clone(),
                    visible,
                );
                Some(SetExpr::Query(Box::new(hole_query(id))))
            }
            _ => self.fail("the query bodies have different shapes"),
        }
    }

    /// A derived table that opens the `FROM` clause is uncorrelated, so it is a subtree of its
    /// own; every other difference in the select is its own.
    fn align_select(
        &mut self,
        a: &Select,
        b: &Select,
        path: &str,
        visible: usize,
    ) -> Option<Select> {
        let (first_a, first_b) = (a.from.first()?, b.from.first()?);
        let (
            TableFactor::Derived {
                subquery: sa,
                alias: aa,
                sample: pa,
            },
            TableFactor::Derived {
                subquery: sb,
                alias: ab,
                sample: pb,
            },
        ) = (&first_a.relation, &first_b.relation)
        else {
            return None;
        };
        if aa != ab || pa != pb || sa == sb {
            return None;
        }
        let start = self.holes.len();
        let name = aa
            .as_ref()
            .map_or("derived".to_string(), |i| i.value.clone());
        let p = join(path, format!("from:{name}"));
        let inner = match self.align_query(sa, sb, &p, visible, false) {
            Some(skel) if self.holes.len() > start => skel,
            _ => {
                self.holes.truncate(start);
                let id = self.push(
                    p,
                    SubtreeKind::DerivedTable,
                    (**sa).clone(),
                    (**sb).clone(),
                    visible,
                );
                hole_query(id)
            }
        };
        let swap = |select: &Select| {
            let mut s = select.clone();
            if let TableFactor::Derived { subquery, .. } = &mut s.from[0].relation {
                **subquery = inner.clone();
            }
            s
        };
        let (ka, kb) = (swap(a), swap(b));
        if ka == kb {
            Some(ka)
        } else {
            self.holes.truncate(start);
            self.fail("the select differs outside its first derived table")
        }
    }
}

/// The clauses that differ between two queries, for the report.
fn changed_parts(l: &Query, r: &Query) -> Vec<String> {
    let mut parts = Vec::new();
    if l.with != r.with {
        parts.push("WITH".to_string());
    }
    match (&l.body, &r.body) {
        (SetExpr::Select(a), SetExpr::Select(b)) => {
            if a.distinct != b.distinct || a.select_as != b.select_as {
                parts.push("DISTINCT".into());
            }
            if a.projection.len() != b.projection.len() {
                parts.push(format!(
                    "projection ({} items vs {})",
                    a.projection.len(),
                    b.projection.len()
                ));
            } else {
                for (i, (x, y)) in a.projection.iter().zip(&b.projection).enumerate() {
                    if x != y {
                        let name = x.output_name().or_else(|| y.output_name());
                        parts.push(match name {
                            Some(n) => format!("projection item {} ({n})", i + 1),
                            None => format!("projection item {}", i + 1),
                        });
                    }
                }
            }
            for (name, same) in [
                ("FROM", a.from == b.from),
                ("WHERE", a.where_clause == b.where_clause),
                ("GROUP BY", a.group_by == b.group_by),
                ("HAVING", a.having == b.having),
                ("QUALIFY", a.qualify == b.qualify),
                ("WINDOW", a.window == b.window),
            ] {
                if !same {
                    parts.push(name.into());
                }
            }
        }
        (a, b) if a != b => parts.push("query body".into()),
        _ => {}
    }
    if l.order_by != r.order_by {
        parts.push("ORDER BY".into());
    }
    if l.limit != r.limit {
        parts.push("LIMIT".into());
    }
    if parts.is_empty() {
        parts.push("query".into());
    }
    parts
}

// ------------------------------------------------------------------ the changed subtrees

struct UnitOutcome {
    proven: bool,
    method: Option<String>,
    assumptions: Vec<String>,
    reason: String,
}

/// A CTE of the outermost `WITH` that is the same on both sides and deterministic: a changed
/// subtree may read it by its definition, not only as an opaque table.
struct Definition {
    cte: Cte,
}

fn simple_name(name: &ObjectName) -> Option<String> {
    match name.0.as_slice() {
        [one] if !one.value.contains('.') => Some(one.value.to_ascii_lowercase()),
        _ => None,
    }
}

fn read_names(q: &Query) -> HashSet<String> {
    q.referenced_tables()
        .into_iter()
        .filter(|t| t.project.is_none() && t.dataset.is_none())
        .map(|t| t.name.to_ascii_lowercase())
        .collect()
}

fn defined_names(q: &Query) -> HashSet<String> {
    #[derive(Default)]
    struct Names(HashSet<String>);
    impl Visitor for Names {
        fn leave_cte(&mut self, _with: &With, cte: &Cte) {
            self.0.insert(cte.name.value.to_ascii_lowercase());
        }
    }
    let mut names = Names::default();
    walk_query(q, &mut names);
    names.0
}

fn ties_of(q: &Query, schema: Option<&ProverSchema>) -> (bool, Vec<String>) {
    let (blocking, assumptions) = crate::smt::nondeterminism(q, schema, true);
    let ties: Vec<String> = assumptions
        .into_iter()
        .filter(|a| a.starts_with(SAME_TIE_BREAKING_ASSUMPTION))
        .collect();
    (blocking.is_empty(), ties)
}

fn inlinable_definitions(
    l: &Query,
    r: &Query,
    schema: Option<&ProverSchema>,
) -> Vec<Option<Definition>> {
    let (Some(a), Some(b)) = (&l.with, &r.with) else {
        return Vec::new();
    };
    if a.ctes.len() != b.ctes.len() {
        return Vec::new();
    }
    // A name defined twice anywhere is ambiguous.
    let mut counts = std::collections::HashMap::new();
    #[derive(Default)]
    struct Count(Vec<String>);
    impl Visitor for Count {
        fn leave_cte(&mut self, _with: &With, cte: &Cte) {
            self.0.push(cte.name.value.to_ascii_lowercase());
        }
    }
    let mut all = Count::default();
    walk_query(l, &mut all);
    for n in all.0 {
        *counts.entry(n).or_insert(0usize) += 1;
    }
    a.ctes
        .iter()
        .zip(&b.ctes)
        .map(|(x, y)| {
            let unique = counts
                .get(&x.name.value.to_ascii_lowercase())
                .is_some_and(|c| *c == 1);
            let (clean, ties) = ties_of(&x.query, schema);
            (x == y && unique && clean && ties.is_empty()).then(|| Definition { cte: x.clone() })
        })
        .collect()
}

fn prove_unit(hole: &Hole, opts: &ProveOptions, defs: &[Option<Definition>]) -> UnitOutcome {
    let first = prove_parsed(&hole.left, &hole.right, opts, false, &[]);
    if first.proven() {
        return UnitOutcome {
            proven: true,
            method: first.proof_method,
            assumptions: first.assumptions,
            reason: first.reason,
        };
    }
    // Retry with the unchanged, deterministic CTEs it reads spelled out.
    let own = defined_names(&hole.left)
        .union(&defined_names(&hole.right))
        .cloned()
        .collect::<HashSet<_>>();
    let limit = hole.visible.min(defs.len());
    let mut included: Vec<bool> = vec![false; limit];
    let mut pending: Vec<String> = read_names(&hole.left)
        .union(&read_names(&hole.right))
        .cloned()
        .collect();
    while let Some(name) = pending.pop() {
        if own.contains(&name) {
            continue;
        }
        if let Some(i) = (0..limit).find(|i| {
            defs[*i]
                .as_ref()
                .is_some_and(|d| d.cte.name.value.eq_ignore_ascii_case(&name))
        }) {
            if !included[i] {
                included[i] = true;
                if let Some(d) = &defs[i] {
                    pending.extend(read_names(&d.cte.query));
                }
            }
        }
    }
    let spelled: Vec<Cte> = (0..limit)
        .filter(|i| included[*i])
        .filter_map(|i| defs[i].as_ref().map(|d| d.cte.clone()))
        .collect();
    if spelled.is_empty() {
        return UnitOutcome {
            proven: false,
            method: None,
            assumptions: Vec::new(),
            reason: unit_reason(&first),
        };
    }
    let with = |q: &Query| {
        let mut q = q.clone();
        let mut ctes = spelled.clone();
        if let Some(w) = q.with.take() {
            ctes.extend(w.ctes);
        }
        q.with = Some(With {
            recursive: false,
            ctes,
        });
        q
    };
    let second = prove_parsed(&with(&hole.left), &with(&hole.right), opts, false, &[]);
    if second.proven() {
        let names: Vec<&str> = spelled.iter().map(|c| c.name.value.as_str()).collect();
        return UnitOutcome {
            proven: true,
            method: second
                .proof_method
                .map(|m| format!("{m}; reads {} by definition", names.join(", "))),
            assumptions: second.assumptions,
            reason: second.reason,
        };
    }
    UnitOutcome {
        proven: false,
        method: None,
        assumptions: Vec::new(),
        reason: unit_reason(&first),
    }
}

fn unit_reason(result: &EquivalenceResult) -> String {
    let mut reason = if result.status == EquivalenceStatus::NotEquivalent {
        "the subtree is not equivalent (output columns or rows differ)".to_string()
    } else {
        result.reason.clone()
    };
    if let Some(d) = result.diagnostics.first() {
        reason.push_str(&format!(" ({d})"));
    }
    reason
}

// ------------------------------------------------------------------ the context

/// A CTE name that is declared in the schema: the opaque read would use the table's facts.
fn shadowed_declared_table(l: &Query, r: &Query, schema: Option<&ProverSchema>) -> Option<String> {
    let schema = schema?;
    let declared: HashSet<String> = schema
        .tables
        .keys()
        .filter_map(|n| n.rsplit('.').next().map(str::to_ascii_lowercase))
        .collect();
    defined_names(l)
        .union(&defined_names(r))
        .find(|n| declared.contains(*n))
        .cloned()
}

/// A relation that holds (or reads) a tie-dependent site and is referenced more than once.
fn multiply_read_choice(q: &Query, schema: Option<&ProverSchema>) -> Option<String> {
    // Collect every WITH by walking; the visitor cannot hold borrows, so gather owned copies.
    #[derive(Default)]
    struct Collect(Vec<With>);
    impl Visitor for Collect {
        fn visit_query(&mut self, query: &Query) {
            if let Some(with) = &query.with {
                self.0.push(with.clone());
            }
        }
    }
    let mut collect = Collect::default();
    walk_query(q, &mut collect);
    for with in &collect.0 {
        let mut tainted: HashSet<String> = HashSet::new();
        for cte in &with.ctes {
            let reads_tainted = read_names(&cte.query).iter().any(|n| tainted.contains(n));
            let (_, ties) = ties_of(&cte.query, schema);
            if reads_tainted || !ties.is_empty() {
                tainted.insert(cte.name.value.to_ascii_lowercase());
            }
        }
        for name in &tainted {
            let mut copy = q.clone();
            let mut count = 0usize;
            copy.visit_tables_mut(&mut |factor, is_cte| {
                if let TableFactor::Table { name: n, .. } = factor {
                    if is_cte && simple_name(n).as_deref() == Some(name.as_str()) {
                        count += 1;
                    }
                }
            });
            if count > 1 {
                return Some(name.clone());
            }
        }
    }
    None
}

// ------------------------------------------------------------------ findings

fn shared_findings(
    skeleton: &Query,
    sites: &[String],
    schema: Option<&ProverSchema>,
) -> Vec<SharedNondeterminism> {
    if sites.is_empty() {
        return Vec::new();
    }
    let facts = schema.map(ProverSchema::tie_facts).unwrap_or_default();
    let report = crate::tie_determinism::check_query_ties_with(skeleton, &facts);
    let mut selects: Vec<Select> = Vec::new();
    skeleton.walk_selects(|s| selects.push(s.clone()));
    let mut out = Vec::new();
    for site in sites {
        let clause = site
            .split_once(": ")
            .map(|(_, rest)| rest)
            .filter(|_| site.starts_with("tie-dependent window"))
            .unwrap_or(site.as_str())
            .to_string();
        let matched = report
            .findings
            .iter()
            .find(|f| site.contains(f.detail.as_str()) || f.detail.contains(clause.as_str()));
        let (location, function, fix) = match matched {
            Some(f) => (f.location.clone(), f.function.clone(), f.fix.clone()),
            None => ("query".to_string(), String::new(), String::new()),
        };
        let (columns, suggestion) = unstable_columns(&selects, &clause, &fix);
        let finding = SharedNondeterminism {
            location,
            function,
            clause,
            columns,
            suggestion,
        };
        if !out.contains(&finding) {
            out.push(finding);
        }
    }
    out
}

fn column_text(e: &Expr) -> String {
    kumosql_sql::printer::expr_to_sql(e).to_lowercase()
}

/// The output columns of the select that holds the clause whose values can change, and a
/// deterministic tiebreak for its window.
fn unstable_columns(selects: &[Select], clause: &str, fix: &str) -> (Vec<String>, String) {
    for select in selects {
        let mut windows: Vec<(String, WindowSpec)> = Vec::new();
        let mut collect = |e: &Expr| {
            if let Expr::Function(f) = e {
                if let Some(WindowType::Spec(spec)) = &f.over {
                    windows.push((kumosql_sql::printer::expr_to_sql(e), spec.clone()));
                }
            }
        };
        for item in &select.projection {
            if let SelectItem::Expr { expr, .. } = item {
                walk_expr(expr, &mut ExprFn(&mut collect));
            }
        }
        if let Some(q) = &select.qualify {
            walk_expr(q, &mut ExprFn(&mut collect));
        }
        let Some((_, spec)) = windows
            .iter()
            .find(|(text, _)| clause.starts_with(text.as_str()))
        else {
            continue;
        };
        let keys: HashSet<String> = spec
            .partition_by
            .iter()
            .chain(spec.order_by.iter().map(|o| &o.expr))
            .map(column_text)
            .collect();
        let mut columns = Vec::new();
        let mut extra = Vec::new();
        for item in &select.projection {
            match item {
                SelectItem::Expr { expr, alias } => {
                    let name = item.output_name().unwrap_or_else(|| column_text(expr));
                    let plain = matches!(expr, Expr::Identifier(_) | Expr::CompoundIdentifier(_));
                    let is_key = keys.contains(&column_text(expr))
                        || alias
                            .as_ref()
                            .is_some_and(|a| keys.contains(&a.value.to_lowercase()));
                    if !is_key {
                        columns.push(name.clone());
                        if plain {
                            extra.push(column_text(expr));
                        }
                    }
                }
                SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard { .. } => {
                    columns
                        .push("* (every column outside the PARTITION BY and ORDER BY keys)".into());
                }
            }
        }
        let order: Vec<String> = spec
            .order_by
            .iter()
            .map(|o| kumosql_sql::printer::expr_to_sql(&o.expr))
            .collect();
        let mut tiebreak = order.clone();
        tiebreak.extend(
            extra
                .into_iter()
                .filter(|c| !order.iter().any(|o| o.eq_ignore_ascii_case(c))),
        );
        let suggestion = if tiebreak.is_empty() {
            "add a unique key of the rows to the window's ORDER BY".to_string()
        } else {
            format!(
                "ORDER BY {} (extend it until the columns form a unique key of the input, so no two rows tie)",
                tiebreak.join(", ")
            )
        };
        return (columns, suggestion);
    }
    (
        Vec::new(),
        if fix.is_empty() {
            "order by a unique key of the rows".to_string()
        } else {
            fix.to_string()
        },
    )
}

struct ExprFn<'a, F: FnMut(&Expr)>(&'a mut F);

impl<F: FnMut(&Expr)> Visitor for ExprFn<'_, F> {
    fn visit_expr(&mut self, expr: &Expr) {
        (self.0)(expr)
    }
}
