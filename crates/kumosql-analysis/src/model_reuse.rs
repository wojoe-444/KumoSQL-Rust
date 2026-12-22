//! Answer a query from an existing model, with a replacement query that is proven equivalent.
//!
//! [`rewrite_over_model`] asks: can `query` be answered by reading the model (a view or table
//! defined by `model_sql`) instead of the base tables? It proposes replacements over the model
//! (extra filters, a column subset, computed columns, extra joined tables, aggregate roll-ups) and
//! returns one only when the prover proves
//!
//! ```text
//! query  ==  replacement   with the model's own SQL substituted for its name.
//! ```
//!
//! Proposing is heuristic and may fail; accepting is never heuristic. When no candidate is proven
//! the answer is `no_rewrite` (or `unsupported` when the query or the model uses a shape the
//! proposer does not read); a rewrite is never returned on a guess. Every proof carries the
//! prover's assumptions.
//!
//! # Shapes the proposer reads
//!
//! * Select-project-join blocks over inner joins, with an optional aggregate.
//! * Non-recursive `WITH`: each CTE that is a plain select-project-join is spliced into the block
//!   that reads it, once per reference, so queries that differ only in how they use a CTE are
//!   read as the same block. `WITH RECURSIVE` and a CTE the reader cannot splice are refused with
//!   a [`ReasonCode`].
//! * `LEFT JOIN` spines: a model and a query that join the same tables on the same keys read as
//!   the same spine. A query may add lookups the model lacks (the replacement joins them over the
//!   model). A model may carry a lookup the query lacks only when it cannot change the row count:
//!   its key is declared unique (`unique_keys`), or it is a CTE or derived table with one row per
//!   joined key by `GROUP BY` or `DISTINCT`. Otherwise the replacement is only offered as
//!   unproven, with a check (see `side_lookups`).
//! * `QUALIFY`: a query's `QUALIFY` is carried onto the replacement, and a model's `QUALIFY` is
//!   reused only when the query has the identical `QUALIFY` over the identical rows.
//!
//! Proposing is still heuristic: each of these shapes only widens what is *proposed*. The prover
//! alone accepts, so a proposal it cannot prove stays `no_rewrite`.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_prover::admission::{
    assess, decide, Admission, AdmissionCode, AdmissionPolicy, AdmissionReason, ProofOutcome,
};
use kumosql_prover::{
    prove_equivalent, EquivalenceStatus, ProveOptions, ProverSchema, TableSchema,
};
use kumosql_sql::ast::*;
use kumosql_sql::printer::{expr_to_sql, query_to_sql_compact};
use serde::{Deserialize, Serialize};

use crate::sqlutil::{self, Vars};

mod ctes;
mod shared_ctes;
mod side_lookups;
mod unproven;
use ctes::inline_ctes;
pub use shared_ctes::{SHARED_CTE_ASSUMPTION, SHARED_PREFIX};
pub use unproven::{MissingPremise, UnprovenReuse};

/// The assumption added when the query orders its rows.
pub const ORDER_ASSUMPTION: &str =
    "the rows are compared as a bag; ORDER BY keys are carried over but the order itself is not proven";

/// Why a query or model was not read, or could not answer, as a stable code. The `reason` text
/// of a [`ModelReuse`] describes the structural reason generically without naming input identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReasonCode {
    /// The SQL does not parse.
    ParseError,
    /// The SQL is not a single query.
    NotAQuery,
    /// The query reads a table named like the model.
    NameClash,
    /// A column could not be tied to one source.
    UnresolvedColumn,
    /// A set operation, a statement that is not a plain SELECT, pipe syntax or no `FROM`.
    UnsupportedQueryForm,
    /// `LIMIT` or `OFFSET`.
    LimitOrOffset,
    /// A derived table, table function or `UNNEST` in `FROM`.
    DerivedTable,
    /// A `*` that could not be expanded.
    StarProjection,
    /// `GROUP BY ALL`, `ROLLUP`, `CUBE` or `TOTALS`.
    UnsupportedGrouping,
    /// A subquery, window call or `UNNEST` inside an expression other than `QUALIFY`.
    UnsupportedExpression,
    /// A named `WINDOW` clause.
    NamedWindow,
    /// `RIGHT`, `FULL` or `NATURAL` join.
    UnsupportedJoin,
    /// A `USING` join.
    UsingJoin,
    /// `WITH RECURSIVE`.
    RecursiveCte,
    /// A CTE that is not a plain select-project-join, or that is used where its shape cannot be
    /// spliced (a computed column on the nullable side of a `LEFT JOIN`).
    CteNotInlinable,
    /// A CTE that calls a nondeterministic function, so two references need not agree.
    CteNondeterministic,
    /// An inner join written after a `LEFT JOIN` in the same chain.
    LeftJoinOrder,
    /// The model's `LEFT JOIN` lookup is not on a declared unique key, so a query that does not
    /// read it could see a different row count.
    LeftJoinNotUnique,
    /// The model's `LEFT JOIN` lookup filters or groups rows the query does not.
    LeftJoinUnmatched,
    /// The query adds a `LEFT JOIN` over a model that aggregates.
    LeftJoinOverAggregate,
    /// The query and the model have different `QUALIFY` clauses.
    QualifyDiffers,
    /// The model has a `QUALIFY` the query lacks.
    QualifyMissingInQuery,
    /// The query filters or joins rows the model's `QUALIFY` has already selected among.
    QualifyFilterConflict,
    /// `QUALIFY` together with `GROUP BY` or an aggregate.
    QualifyOverAggregate,
}

impl ReasonCode {
    /// Every code, in the order the JSON schema lists them.
    pub const ALL: [ReasonCode; 24] = [
        ReasonCode::ParseError,
        ReasonCode::NotAQuery,
        ReasonCode::NameClash,
        ReasonCode::UnresolvedColumn,
        ReasonCode::UnsupportedQueryForm,
        ReasonCode::LimitOrOffset,
        ReasonCode::DerivedTable,
        ReasonCode::StarProjection,
        ReasonCode::UnsupportedGrouping,
        ReasonCode::UnsupportedExpression,
        ReasonCode::NamedWindow,
        ReasonCode::UnsupportedJoin,
        ReasonCode::UsingJoin,
        ReasonCode::RecursiveCte,
        ReasonCode::CteNotInlinable,
        ReasonCode::CteNondeterministic,
        ReasonCode::LeftJoinOrder,
        ReasonCode::LeftJoinNotUnique,
        ReasonCode::LeftJoinUnmatched,
        ReasonCode::LeftJoinOverAggregate,
        ReasonCode::QualifyDiffers,
        ReasonCode::QualifyMissingInQuery,
        ReasonCode::QualifyFilterConflict,
        ReasonCode::QualifyOverAggregate,
    ];

    /// The code as written in JSON.
    pub fn as_str(self) -> &'static str {
        match self {
            ReasonCode::ParseError => "parse_error",
            ReasonCode::NotAQuery => "not_a_query",
            ReasonCode::NameClash => "name_clash",
            ReasonCode::UnresolvedColumn => "unresolved_column",
            ReasonCode::UnsupportedQueryForm => "unsupported_query_form",
            ReasonCode::LimitOrOffset => "limit_or_offset",
            ReasonCode::DerivedTable => "derived_table",
            ReasonCode::StarProjection => "star_projection",
            ReasonCode::UnsupportedGrouping => "unsupported_grouping",
            ReasonCode::UnsupportedExpression => "unsupported_expression",
            ReasonCode::NamedWindow => "named_window",
            ReasonCode::UnsupportedJoin => "unsupported_join",
            ReasonCode::UsingJoin => "using_join",
            ReasonCode::RecursiveCte => "recursive_cte",
            ReasonCode::CteNotInlinable => "cte_not_inlinable",
            ReasonCode::CteNondeterministic => "cte_nondeterministic",
            ReasonCode::LeftJoinOrder => "left_join_order",
            ReasonCode::LeftJoinNotUnique => "left_join_not_unique",
            ReasonCode::LeftJoinUnmatched => "left_join_unmatched",
            ReasonCode::LeftJoinOverAggregate => "left_join_over_aggregate",
            ReasonCode::QualifyDiffers => "qualify_differs",
            ReasonCode::QualifyMissingInQuery => "qualify_missing_in_query",
            ReasonCode::QualifyFilterConflict => "qualify_filter_conflict",
            ReasonCode::QualifyOverAggregate => "qualify_over_aggregate",
        }
    }
}

/// The outcome of asking whether a model can answer a query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelReuse {
    /// `rewritten`, `proven_not_admitted`, `no_rewrite`, `unsupported` or `error`.
    pub status: String,
    pub reason: String,
    /// The stable code of `reason` when the query or model was not read, or the model could not
    /// answer for a known reason (see [`ReasonCode`]). Absent when a candidate was simply not
    /// proven.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    /// The replacement query, reading the model by its name.
    pub sql: Option<String>,
    pub strategy: Option<String>,
    pub assumptions: Vec<String>,
    pub model_columns: Vec<String>,
    pub candidates_tried: usize,
    /// The replacement with the model's definition substituted for its name.
    pub inlined_sql: Option<String>,
    /// The query as compared, with normalized columns and aliases.
    pub query_sql: Option<String>,
    /// What the prover established for the returned (or refused) candidate.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<ProofOutcome>,
    /// Whether the replacement may stand in for the query automatically, under
    /// [`ReuseOptions::admission`]. Not read back from JSON: a deserialized result carries no
    /// admission and is not [`ModelReuse::rewritten`].
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub admission: Option<Admission>,
    /// What the caller let the proof rest on beyond an unconditional proof, when it narrowed
    /// the facts to those an enabled assertion states (see
    /// `kumosql_refactor::assumed_facts`). Set by the caller, never by [`rewrite_over_model`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fact_admission: Option<serde_json::Value>,
    /// A replacement that is not proven, or proven and not admitted, with the checks to run
    /// before using it. `sql` stays absent and the status is not `rewritten`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unproven: Option<Box<UnprovenReuse>>,
    /// The candidate behind a `proven_not_admitted` result.
    #[serde(skip)]
    pub(crate) candidate: Option<String>,
    /// The premises behind a `proven_not_admitted` result.
    #[serde(skip)]
    pub(crate) missing: Vec<MissingPremise>,
}

impl ModelReuse {
    fn status(status: &str, reason: impl Into<String>) -> Self {
        ModelReuse {
            status: status.into(),
            reason: reason.into(),
            reason_code: None,
            sql: None,
            strategy: None,
            assumptions: Vec::new(),
            model_columns: Vec::new(),
            candidates_tried: 0,
            inlined_sql: None,
            query_sql: None,
            outcome: None,
            admission: None,
            fact_admission: None,
            unproven: None,
            candidate: None,
            missing: Vec::new(),
        }
    }

    /// A query or model the reader did not accept, with its code.
    fn rejected(status: &str, reject: &Reject) -> Self {
        ModelReuse {
            reason_code: Some(reject.code.as_str().into()),
            ..ModelReuse::status(status, reject.message.clone())
        }
    }

    /// A replacement was proven **and** admitted. A proof that was found but refused is
    /// `proven_not_admitted`, with the refusal in `reason` and `admission`.
    pub fn rewritten(&self) -> bool {
        self.status == "rewritten" && self.admission.as_ref().is_some_and(|a| a.permitted)
    }
}

/// Options of [`rewrite_over_model`].
#[derive(Debug, Clone)]
pub struct ReuseOptions {
    /// Table -> columns of every base table the query and model read.
    pub schema: BTreeMap<String, Vec<String>>,
    /// Columns declared NOT NULL, by table.
    pub not_null: BTreeMap<String, Vec<String>>,
    /// Unique keys, by table.
    pub unique_keys: BTreeMap<String, Vec<Vec<String>>>,
    /// Declared column types (`INT64`, `STRING`, ...), by table. The prover needs the types of
    /// both sides of a join key to drop a lookup on a unique key, so a model that carries such a
    /// lookup answers a query that omits it only when the keys' types are declared.
    pub types: BTreeMap<String, BTreeMap<String, String>>,
    /// The name the replacement reads the model by.
    pub model_name: String,
    /// Only accept a replacement that returns the model's columns unchanged (a pure row filter).
    pub identity: bool,
    /// What a returned replacement may rest on beyond an unconditional proof. The default admits
    /// only unconditional proofs: one that rests on `not_null` or `unique_keys`, holds only where
    /// both queries succeed (for example a SUM that can overflow, or view merging), or compares an
    /// ordered query as a bag is reported as `proven_not_admitted`.
    pub admission: AdmissionPolicy,
}

impl Default for ReuseOptions {
    fn default() -> Self {
        ReuseOptions {
            schema: BTreeMap::new(),
            not_null: BTreeMap::new(),
            unique_keys: BTreeMap::new(),
            types: BTreeMap::new(),
            model_name: "mv0".into(),
            identity: false,
            admission: AdmissionPolicy::default(),
        }
    }
}

impl ReuseOptions {
    fn prover_schema(&self) -> ProverSchema {
        let mut schema = ProverSchema::new();
        for (table, columns) in &self.schema {
            let mut t = TableSchema::new(columns.iter().map(|c| c.to_lowercase()));
            if let Some(types) = self.types.get(table) {
                t = t.with_types(types.iter().map(|(c, ty)| (c.to_lowercase(), ty.as_str())));
            }
            if let Some(nn) = self.not_null.get(table) {
                t = t.with_not_null(nn.iter().map(|c| c.to_lowercase()));
            }
            for key in self.unique_keys.get(table).into_iter().flatten() {
                t = t.with_unique_key(key.iter().map(|c| c.to_lowercase()));
            }
            schema.add_table(table, t);
        }
        schema
    }

    fn known_tables(&self) -> BTreeSet<String> {
        self.schema
            .keys()
            .map(|t| t.rsplit('.').next().unwrap_or(t).to_lowercase())
            .collect()
    }

    fn columns_of(&self, table: &str) -> Option<Vec<String>> {
        self.schema
            .iter()
            .find(|(t, _)| {
                t.rsplit('.')
                    .next()
                    .unwrap_or(t)
                    .eq_ignore_ascii_case(table)
            })
            .map(|(_, c)| c.iter().map(|x| x.to_lowercase()).collect())
    }
}

/// Why the reader refused an input: a stable code and an explanation that names no SQL.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Reject {
    code: ReasonCode,
    message: String,
}

impl Reject {
    fn new(code: ReasonCode, message: impl Into<String>) -> Self {
        Reject {
            code,
            message: message.into(),
        }
    }

    /// The same refusal, said about the model.
    fn of_model(self) -> Self {
        Reject {
            message: format!("model: {}", self.message),
            ..self
        }
    }
}

impl std::fmt::Display for Reject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

type Unsupported = Reject;

// ------------------------------------------------------------------ preparation

fn parse_one(sql: &str) -> Result<Query, Unsupported> {
    let statements = kumosql_sql::parse_statements(sql)
        .map_err(|_| Reject::new(ReasonCode::ParseError, "parse error"))?;
    match <[Statement; 1]>::try_from(statements) {
        Ok([Statement::Query(q)]) => Ok(*q),
        _ => Err(Reject::new(ReasonCode::NotAQuery, "not a single query")),
    }
}

fn lowercase_query(q: &mut Query) {
    kumosql_sql::ast::walk_query_exprs_mut(q, &mut |x| match x {
        Expr::Identifier(i) => {
            i.value = i.value.to_lowercase();
            i.quoted = false;
        }
        Expr::CompoundIdentifier(parts) => {
            for p in parts.iter_mut() {
                p.value = p.value.to_lowercase();
                p.quoted = false;
            }
        }
        Expr::Function(f) => {
            for p in &mut f.name.0 {
                p.value = p.value.to_ascii_uppercase();
            }
        }
        _ => {}
    });
    q.visit_tables_mut(&mut |factor, _| {
        if let TableFactor::Table { alias, .. } = factor {
            if let Some(a) = alias {
                a.value = a.value.to_lowercase();
                a.quoted = false;
            }
        } else if let Some(a) = factor.alias().cloned() {
            factor.set_alias(Some(Ident::new(a.value.to_lowercase())));
        }
    });
    lowercase_names(q);
}

fn lowercase_names(q: &mut Query) {
    if let Some(with) = &mut q.with {
        for cte in &mut with.ctes {
            cte.name = Ident::new(cte.name.value.to_lowercase());
            lowercase_names(&mut cte.query);
        }
    }
    fn body(b: &mut SetExpr) {
        match b {
            SetExpr::Select(s) => {
                for item in &mut s.projection {
                    if let SelectItem::Expr { alias: Some(a), .. } = item {
                        *a = Ident::new(a.value.to_lowercase());
                    }
                }
            }
            SetExpr::Query(q) => lowercase_names(q),
            SetExpr::SetOperation { left, right, .. } => {
                body(left);
                body(right);
            }
            SetExpr::From(_) => {}
        }
    }
    body(&mut q.body);
}

/// Normalize columns and aliases without changing physical table identities.
fn plain(sql: &str) -> Result<Query, Unsupported> {
    let mut q = parse_one(sql)?;
    lowercase_query(&mut q);
    Ok(q)
}

/// `plain` with every column qualified by its source and `*` expanded where the schema allows.
fn prepare(sql: &str, options: &ReuseOptions) -> Result<Query, Unsupported> {
    let mut q = plain(sql)?;
    inline_ctes(&mut q, options)?;
    qualify_plain(q, options)
}

/// `prepare` without splicing CTEs: a query with a `WITH` keeps it.
fn prepare_unspliced(sql: &str, options: &ReuseOptions) -> Result<Query, Unsupported> {
    qualify_plain(plain(sql)?, options)
}

fn qualify_plain(mut q: Query, options: &ReuseOptions) -> Result<Query, Unsupported> {
    if let SetExpr::Select(select) = &mut q.body {
        qualify_select(select, options)?;
        let order: Vec<(String, String)> = source_list(select);
        for o in &mut q.order_by {
            qualify_expr(&mut o.expr, &order, options, &select_aliases(select))?;
        }
    }
    Ok(q)
}

fn source_list(select: &Select) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for t in &select.from {
        for f in std::iter::once(&t.relation).chain(t.joins.iter().map(|j| &j.relation)) {
            if let TableFactor::Table { name, alias, .. } = f {
                let table = name.parts().join(".");
                let a = alias
                    .as_ref()
                    .map(|a| a.value.clone())
                    .unwrap_or_else(|| name.parts().last().cloned().unwrap_or_default());
                out.push((a, table));
            } else if let Some(a) = f.alias() {
                out.push((a.value.clone(), String::new()));
            }
        }
    }
    out
}

fn select_aliases(select: &Select) -> BTreeSet<String> {
    select
        .projection
        .iter()
        .filter_map(|i| match i {
            SelectItem::Expr { alias: Some(a), .. } => Some(a.value.clone()),
            _ => None,
        })
        .collect()
}

fn qualify_expr(
    e: &mut Expr,
    sources: &[(String, String)],
    options: &ReuseOptions,
    aliases: &BTreeSet<String>,
) -> Result<(), Unsupported> {
    let mut problem: Option<String> = None;
    let _ = sqlutil::replace_columns(e, &mut |col: &Expr| -> Result<Expr, ()> {
        if let Expr::Identifier(i) = col {
            let owners: Vec<&(String, String)> = sources
                .iter()
                .filter(|(_, t)| options.columns_of(t).is_some_and(|c| c.contains(&i.value)))
                .collect();
            if owners.len() == 1 {
                return Ok(Expr::CompoundIdentifier(vec![
                    Ident::new(owners[0].0.clone()),
                    i.clone(),
                ]));
            }
            if owners.is_empty() && sources.len() == 1 && !aliases.contains(&i.value) {
                return Ok(Expr::CompoundIdentifier(vec![
                    Ident::new(sources[0].0.clone()),
                    i.clone(),
                ]));
            }
            if owners.len() > 1 {
                problem = Some("ambiguous column".to_string());
            }
        }
        Ok(col.clone())
    });
    match problem {
        Some(p) => Err(Reject::new(
            ReasonCode::UnresolvedColumn,
            format!("could not resolve the query: {p}"),
        )),
        None => Ok(()),
    }
}

fn qualify_select(select: &mut Select, options: &ReuseOptions) -> Result<(), Unsupported> {
    let sources = source_list(select);
    let aliases = select_aliases(select);
    let mut expanded: Vec<SelectItem> = Vec::new();
    for item in std::mem::take(&mut select.projection) {
        match item {
            SelectItem::Wildcard(o) if o.except.is_empty() && o.replace.is_empty() => {
                let mut all = Vec::new();
                for (alias, table) in &sources {
                    let Some(columns) = options.columns_of(table) else {
                        return Err(Reject::new(
                            ReasonCode::StarProjection,
                            "could not resolve the query: a * over a table with unknown columns",
                        ));
                    };
                    for c in columns {
                        all.push(SelectItem::Expr {
                            expr: Expr::CompoundIdentifier(vec![
                                Ident::new(alias.clone()),
                                Ident::new(c.clone()),
                            ]),
                            alias: None,
                        });
                    }
                }
                expanded.extend(all);
            }
            other => expanded.push(other),
        }
    }
    select.projection = expanded;
    for item in &mut select.projection {
        if let SelectItem::Expr { expr, alias } = item {
            let before = expr.implicit_name();
            qualify_expr(expr, &sources, options, &BTreeSet::new())?;
            if alias.is_none() {
                if let Some(name) = before {
                    if expr.implicit_name().as_deref() != Some(name.as_str()) {
                        *alias = Some(Ident::new(name));
                    }
                }
            }
        }
    }
    for t in &mut select.from {
        for j in &mut t.joins {
            if let JoinConstraint::On(e) = &mut j.constraint {
                qualify_expr(e, &sources, options, &BTreeSet::new())?;
            }
        }
    }
    if let Some(e) = &mut select.where_clause {
        qualify_expr(e, &sources, options, &BTreeSet::new())?;
    }
    if let Some(GroupBy::Items(items)) = &mut select.group_by {
        for item in items {
            if let GroupByItem::Expr(e) = item {
                qualify_expr(e, &sources, options, &aliases)?;
            }
        }
    }
    for e in [&mut select.having, &mut select.qualify]
        .into_iter()
        .flatten()
    {
        qualify_expr(e, &sources, options, &aliases)?;
    }
    Ok(())
}

// ------------------------------------------------------------------ blocks
/// A table joined with `LEFT JOIN`: it keeps every row of what precedes it.
#[derive(Debug, Clone)]
struct OuterJoin {
    alias: String,
    table: String,
    /// The conjuncts of the `ON` condition.
    on: Vec<Expr>,
}

#[derive(Debug, Clone)]
struct Block {
    /// `(alias, table)` of the base tables and inner-joined tables.
    tables: Vec<(String, String)>,
    /// `LEFT JOIN`s, in the order written. They follow every inner table.
    outer: Vec<OuterJoin>,
    conjuncts: Vec<Expr>,
    /// `(expression, alias)`.
    outputs: Vec<(Expr, Option<String>)>,
    group: Vec<Expr>,
    having: Option<Expr>,
    qualify: Option<Expr>,
    distinct: bool,
    order: Vec<OrderByExpr>,
}

impl Block {
    fn is_aggregate(&self) -> bool {
        !self.group.is_empty()
            || self.outputs.iter().any(|(o, _)| sqlutil::has_aggregate(o))
            || self.having.is_some()
    }

    fn outer_aliases(&self) -> BTreeSet<String> {
        self.outer.iter().map(|o| o.alias.clone()).collect()
    }
}

fn unsupported_in(e: &Expr, allow_window: bool) -> Option<Reject> {
    if sqlutil::has_subquery(e) {
        return Some(Reject::new(
            ReasonCode::UnsupportedExpression,
            "unsupported construct: Subquery",
        ));
    }
    if !allow_window && sqlutil::has_window(e) {
        return Some(Reject::new(
            ReasonCode::UnsupportedExpression,
            "unsupported construct: Window",
        ));
    }
    let mut found = None;
    sqlutil::walk(e, &mut |n| {
        if matches!(n, Expr::InUnnest { .. }) {
            found = Some(Reject::new(
                ReasonCode::UnsupportedExpression,
                "unsupported construct: Unnest",
            ));
        }
    });
    found
}

/// `QUALIFY` may hold window calls but no subquery or `UNNEST`.
fn unsupported_in_qualify(e: &Expr) -> Option<Reject> {
    if sqlutil::has_subquery(e) {
        return Some(Reject::new(
            ReasonCode::UnsupportedExpression,
            "unsupported construct: Subquery",
        ));
    }
    let mut found = None;
    sqlutil::walk(e, &mut |n| {
        if matches!(n, Expr::InUnnest { .. }) {
            found = Some(Reject::new(
                ReasonCode::UnsupportedExpression,
                "unsupported construct: Unnest",
            ));
        }
    });
    found
}

fn block_of(q: &Query) -> Result<Block, Unsupported> {
    block_with(q, false)
}

/// The block of a query. With `mining`, a query with LIMIT or window functions is read as well,
/// and a `WITH` is ignored (the caller reads each CTE as its own query): what view mining needs
/// is the join under them, not their semantics.
fn block_with(q: &Query, mining: bool) -> Result<Block, Unsupported> {
    if !mining && q.with.is_some() {
        return Err(Reject::new(
            ReasonCode::CteNotInlinable,
            "a WITH that was not spliced into the query",
        ));
    }
    if (!mining && q.limit.is_some()) || !q.pipes.is_empty() {
        return Err(Reject::new(
            ReasonCode::LimitOrOffset,
            "LIMIT, OFFSET or pipe syntax",
        ));
    }
    let SetExpr::Select(select) = &q.body else {
        return Err(Reject::new(
            ReasonCode::UnsupportedQueryForm,
            "not a plain SELECT (set operation, CTE or other statement)",
        ));
    };
    if !select.window.is_empty() {
        return Err(Reject::new(
            ReasonCode::NamedWindow,
            "a named WINDOW clause",
        ));
    }
    if select.from.is_empty() {
        return Err(Reject::new(ReasonCode::UnsupportedQueryForm, "no FROM"));
    }
    let mut tables = Vec::new();
    let mut outer: Vec<OuterJoin> = Vec::new();
    let mut conjuncts = Vec::new();
    for t in &select.from {
        let factors = std::iter::once((&t.relation, None))
            .chain(t.joins.iter().map(|j| (&j.relation, Some(j))));
        let mut chain_has_outer = false;
        for (factor, join) in factors {
            let mut left = false;
            if let Some(j) = join {
                if j.natural
                    || !matches!(j.kind, JoinKind::Inner | JoinKind::Cross | JoinKind::Left)
                {
                    return Err(Reject::new(
                        ReasonCode::UnsupportedJoin,
                        "outer or special join: only INNER, CROSS and LEFT joins are read",
                    ));
                }
                left = j.kind == JoinKind::Left;
                if chain_has_outer && !left {
                    return Err(Reject::new(
                        ReasonCode::LeftJoinOrder,
                        "an inner join written after a LEFT JOIN of the same chain",
                    ));
                }
                match &j.constraint {
                    JoinConstraint::Using(_) => {
                        return Err(Reject::new(
                            ReasonCode::UsingJoin,
                            "USING join not resolved",
                        ))
                    }
                    JoinConstraint::On(e) if !left => {
                        conjuncts.extend(sqlutil::split_and(e).into_iter().cloned())
                    }
                    JoinConstraint::None if left => {
                        return Err(Reject::new(
                            ReasonCode::UnsupportedJoin,
                            "a LEFT JOIN without an ON condition",
                        ))
                    }
                    _ => {}
                }
            }
            let TableFactor::Table {
                name,
                alias,
                system_time: None,
                sample: None,
            } = factor
            else {
                return Err(Reject::new(
                    ReasonCode::DerivedTable,
                    "derived table or table function",
                ));
            };
            let table = name.parts().join(".");
            let a = alias
                .as_ref()
                .map(|a| a.value.clone())
                .unwrap_or_else(|| name.parts().last().cloned().unwrap_or_default());
            if left {
                let on = match join.map(|j| &j.constraint) {
                    Some(JoinConstraint::On(e)) => {
                        sqlutil::split_and(e).into_iter().cloned().collect()
                    }
                    _ => Vec::new(),
                };
                chain_has_outer = true;
                outer.push(OuterJoin {
                    alias: a,
                    table,
                    on,
                });
            } else {
                tables.push((a, table));
            }
        }
    }
    conjuncts.extend(
        sqlutil::split_and_opt(select.where_clause.as_ref())
            .into_iter()
            .cloned(),
    );
    let mut outputs = Vec::new();
    for item in &select.projection {
        match item {
            SelectItem::Expr { expr, alias } => {
                outputs.push((expr.clone(), alias.as_ref().map(|a| a.value.clone())))
            }
            _ => {
                return Err(Reject::new(
                    ReasonCode::StarProjection,
                    "unsupported construct: Star",
                ))
            }
        }
    }
    let group: Vec<Expr> = match &select.group_by {
        None => Vec::new(),
        Some(GroupBy::All) => {
            return Err(Reject::new(ReasonCode::UnsupportedGrouping, "GROUP BY ALL"))
        }
        Some(GroupBy::Items(items)) => {
            let mut g = Vec::new();
            for item in items {
                match item {
                    GroupByItem::Expr(e) => g.push(e.clone()),
                    _ => {
                        return Err(Reject::new(
                            ReasonCode::UnsupportedGrouping,
                            "WITH ROLLUP, WITH CUBE or WITH TOTALS",
                        ))
                    }
                }
            }
            g
        }
    };
    let having = select.having.clone();
    for part in conjuncts
        .iter()
        .chain(outer.iter().flat_map(|o| o.on.iter()))
        .chain(outputs.iter().map(|(e, _)| e))
        .chain(group.iter())
        .chain(having.iter())
    {
        if let Some(problem) = unsupported_in(part, mining) {
            return Err(problem);
        }
    }
    if let Some(problem) = select.qualify.as_ref().and_then(unsupported_in_qualify) {
        return Err(problem);
    }
    Ok(Block {
        tables,
        outer,
        conjuncts,
        outputs,
        group,
        having,
        qualify: select.qualify.clone(),
        distinct: select.distinct,
        order: q.order_by.clone(),
    })
}

/// Canonical key: spellings that differ only in operand order or parentheses compare equal.
fn key(e: &Expr) -> String {
    let mut copy = e.clone();
    strip_parens(&mut copy);
    sqlutil::canon_sql(&copy)
}

fn strip_parens(e: &mut Expr) {
    sqlutil::transform_bottom_up(e, &mut |x| {
        if let Expr::Nested(inner) = x {
            if !matches!(**inner, Expr::BinaryOp { .. } | Expr::UnaryOp { .. }) {
                let inner = (**inner).clone();
                *x = inner;
            }
        }
    });
}

fn expand_conjuncts(conjuncts: &[Expr]) -> Vec<Expr> {
    let mut out = Vec::new();
    for c in conjuncts {
        for part in sqlutil::split_and(c) {
            match part {
                Expr::Between {
                    expr,
                    negated: false,
                    low,
                    high,
                } => {
                    out.push(Expr::binary(
                        (**expr).clone(),
                        BinaryOperator::GtEq,
                        (**low).clone(),
                    ));
                    out.push(Expr::binary(
                        (**expr).clone(),
                        BinaryOperator::LtEq,
                        (**high).clone(),
                    ));
                }
                other => out.push(other.clone()),
            }
        }
    }
    out
}

fn output_names(block: &Block) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for (index, (expr, alias)) in block.outputs.iter().enumerate() {
        let mut name = alias
            .clone()
            .or_else(|| expr.implicit_name())
            .unwrap_or_else(|| format!("_col{index}"));
        if names.contains(&name) {
            let mut n = 2;
            while names.contains(&format!("{name}_{n}")) {
                n += 1;
            }
            name = format!("{name}_{n}");
        }
        names.push(name);
    }
    names
}

fn column(table: &str, name: &str) -> Expr {
    Expr::CompoundIdentifier(vec![Ident::new(table), Ident::new(name)])
}

fn qualifier(e: &Expr) -> Option<String> {
    match e {
        Expr::CompoundIdentifier(parts) if parts.len() == 2 => Some(parts[0].value.clone()),
        _ => None,
    }
}

fn rename(e: &Expr, mapping: &BTreeMap<String, String>) -> Expr {
    let mut copy = e.clone();
    sqlutil::transform_bottom_up(&mut copy, &mut |x| {
        if let Expr::CompoundIdentifier(parts) = x {
            if parts.len() == 2 {
                if let Some(new) = mapping.get(&parts[0].value) {
                    parts[0] = Ident::new(new.clone());
                }
            }
        }
    });
    copy
}

/// Rewrite expressions over base tables into expressions over the model's columns.
struct Rewriter {
    alias: String,
    extras: BTreeSet<String>,
    available: BTreeMap<String, String>,
    constants: BTreeMap<String, Expr>,
}

impl Rewriter {
    fn new(
        outputs: &[(Expr, Option<String>)],
        names: &[String],
        alias: &str,
        extras: BTreeSet<String>,
    ) -> Self {
        let mut available = BTreeMap::new();
        for ((expr, _), name) in outputs.iter().zip(names) {
            available.entry(key(expr)).or_insert_with(|| name.clone());
        }
        Rewriter {
            alias: alias.into(),
            extras,
            available,
            constants: BTreeMap::new(),
        }
    }

    /// Equalities the model's rows satisfy let a column be read as its partner or a constant.
    fn learn_equalities(&mut self, conjuncts: &[Expr]) {
        let mut changed = true;
        while changed {
            changed = false;
            for c in conjuncts {
                let Expr::BinaryOp {
                    left,
                    op: BinaryOperator::Eq,
                    right,
                } = c.unnested()
                else {
                    continue;
                };
                for (l, r) in [(left, right), (right, left)] {
                    let (l, r) = (l.unnested(), r.unnested());
                    if matches!(r, Expr::Literal(_)) && sqlutil::is_column(l) {
                        if let std::collections::btree_map::Entry::Vacant(v) =
                            self.constants.entry(key(l))
                        {
                            v.insert(r.clone());
                            changed = true;
                        }
                    } else if sqlutil::is_column(l) && sqlutil::is_column(r) {
                        let (kl, kr) = (key(l), key(r));
                        if let Some(name) = self.available.get(&kr).cloned() {
                            if let std::collections::btree_map::Entry::Vacant(v) =
                                self.available.entry(kl)
                            {
                                v.insert(name);
                                changed = true;
                            }
                        }
                    }
                }
            }
        }
    }

    fn rewrite(&self, e: &Expr) -> Option<Expr> {
        let k = key(e);
        if let Some(name) = self.available.get(&k) {
            return Some(column(&self.alias, name));
        }
        if let Some(c) = self.constants.get(&k) {
            return Some(c.clone());
        }
        match e {
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                return qualifier(e)
                    .filter(|q| self.extras.contains(q))
                    .map(|_| e.clone());
            }
            Expr::Literal(_) => return Some(e.clone()),
            _ => {}
        }
        if sqlutil::has_subquery(e) {
            return None;
        }
        let mut copy = e.clone();
        for child in copy.children_mut() {
            let new = self.rewrite(child)?;
            *child = new;
        }
        Some(copy)
    }
}

fn agg_available(outputs: &[(Expr, Option<String>)], names: &[String]) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    for ((expr, _), name) in outputs.iter().zip(names) {
        if let Expr::Function(f) = expr.unnested() {
            if sqlutil::is_aggregate_call(f) {
                found
                    .entry(key(expr.unnested()))
                    .or_insert_with(|| name.clone());
            }
        }
    }
    found
}

/// Each way to place the model's tables on distinct query tables of the same name
/// (query alias -> model alias).
fn mappings(
    model_tables: &[(String, String)],
    query_tables: &[(String, String)],
) -> Vec<BTreeMap<String, String>> {
    let mut by_name: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (alias, table) in query_tables {
        by_name.entry(table).or_default().push(alias);
    }
    let mut groups: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (alias, table) in model_tables {
        groups.entry(table).or_default().push(alias);
    }
    let mut options: Vec<Vec<Vec<(String, String)>>> = Vec::new();
    for (table, aliases) in &groups {
        let candidates = by_name.get(table).cloned().unwrap_or_default();
        if candidates.len() < aliases.len() {
            return Vec::new();
        }
        let mut placements = Vec::new();
        for perm in permutations(&candidates, aliases.len()) {
            placements.push(
                aliases
                    .iter()
                    .zip(perm.iter())
                    .map(|(m, q)| (q.to_string(), m.to_string()))
                    .collect(),
            );
        }
        options.push(placements);
    }
    let mut out: Vec<BTreeMap<String, String>> = vec![BTreeMap::new()];
    for group in options {
        let mut next = Vec::new();
        for partial in &out {
            for placement in &group {
                let mut m = partial.clone();
                m.extend(placement.iter().cloned());
                next.push(m);
            }
        }
        out = next;
    }
    out
}

fn permutations<'a>(items: &[&'a str], k: usize) -> Vec<Vec<&'a str>> {
    if k == 0 {
        return vec![Vec::new()];
    }
    let mut out = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let mut rest: Vec<&str> = items.to_vec();
        rest.remove(i);
        for mut tail in permutations(&rest, k - 1) {
            tail.insert(0, item);
            out.push(tail);
        }
    }
    out
}

fn combine(parts: Vec<Expr>) -> Option<Expr> {
    let many = parts.len() > 1;
    Expr::and_all(
        parts
            .into_iter()
            .map(|p| if many { p.parenthesized_if_or() } else { p }),
    )
}

/// A proposed replacement.
#[derive(Debug, Clone)]
struct Candidate {
    sql: String,
    strategy: String,
}

fn item(expr: Expr, alias: Option<String>) -> SelectItem {
    SelectItem::Expr {
        expr,
        alias: alias.map(Ident::new),
    }
}

fn propose(
    query: &Block,
    model: &Block,
    names: &[String],
    model_name: &str,
    options: &ReuseOptions,
    notes: &mut Vec<Reject>,
) -> Vec<Candidate> {
    let mut out = Vec::new();
    for mapping in mappings(&model.tables, &query.tables) {
        out.extend(candidates_for(
            query, model, names, model_name, &mapping, options, notes,
        ));
    }
    out
}

fn conjunct_keys(e: Option<&Expr>) -> Vec<Expr> {
    sqlutil::split_and_opt(e).into_iter().cloned().collect()
}

/// The declared unique keys of `table`, lower case.
fn unique_keys_of(table: &str, options: &ReuseOptions) -> Vec<Vec<String>> {
    let last = |t: &str| t.rsplit('.').next().unwrap_or(t).to_lowercase();
    options
        .unique_keys
        .iter()
        .filter(|(t, _)| t.eq_ignore_ascii_case(table) || last(t) == last(table))
        .flat_map(|(_, keys)| keys.iter())
        .map(|k| k.iter().map(|c| c.to_lowercase()).collect())
        .collect()
}

/// Whether a `LEFT JOIN` can match at most one row per row before it: its `ON` pins every column
/// of a declared unique key of the table to something that is not the table itself. Such a
/// lookup neither adds nor drops rows, so a model that carries it answers a query that does not.
fn is_unique_lookup(outer: &OuterJoin, options: &ReuseOptions) -> bool {
    let mut pinned: BTreeSet<String> = BTreeSet::new();
    for c in expand_conjuncts(&outer.on) {
        let Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } = c.unnested()
        else {
            continue;
        };
        for (side, other) in [(left, right), (right, left)] {
            let Expr::CompoundIdentifier(parts) = side.unnested() else {
                continue;
            };
            if parts.len() != 2 || parts[0].value != outer.alias {
                continue;
            }
            let reads_itself = sqlutil::columns_of(other).iter().any(|col| {
                matches!(col, Expr::CompoundIdentifier(p) if p.first().is_some_and(|q| q.value == outer.alias))
            });
            if !reads_itself {
                pinned.insert(parts[1].value.to_lowercase());
            }
        }
    }
    unique_keys_of(&outer.table, options)
        .iter()
        .any(|key| !key.is_empty() && key.iter().all(|c| pinned.contains(c)))
}

/// Whether any expression of `model` other than its outputs reads the alias.
fn reads_alias(e: &Expr, alias: &str) -> bool {
    sqlutil::columns_of(e).iter().any(
        |c| matches!(c, Expr::CompoundIdentifier(p) if p.first().is_some_and(|q| q.value == alias)),
    )
}

/// How the model's `LEFT JOIN`s sit against the query's: the query alias each matched one maps
/// to, and the model's lookups the query does not read (which the model may carry only when they
/// cannot change the row count).
struct SpineMatch {
    /// Model alias -> query alias, extended with the matched `LEFT JOIN`s.
    model_in_query: BTreeMap<String, String>,
    /// Query `LEFT JOIN`s the model does not carry, in query order.
    extra_outer: Vec<usize>,
}

/// Match `LEFT JOIN`s of the model to those of the query: same table, same `ON` once the aliases
/// are translated. A model lookup with no counterpart is dropped only when it is a unique lookup
/// that nothing in the model filters, groups or deduplicates on.
fn match_spine(
    query: &Block,
    model: &Block,
    mut model_in_query: BTreeMap<String, String>,
    options: &ReuseOptions,
) -> Result<SpineMatch, Reject> {
    let mut used: BTreeSet<usize> = BTreeSet::new();
    let mut dropped: Vec<&OuterJoin> = Vec::new();
    for mo in &model.outer {
        let found = query.outer.iter().enumerate().find(|(i, qo)| {
            if used.contains(i) || qo.table != mo.table {
                return false;
            }
            let mut trial = model_in_query.clone();
            trial.insert(mo.alias.clone(), qo.alias.clone());
            let mine: BTreeSet<String> = expand_conjuncts(&mo.on)
                .iter()
                .map(|c| key(&rename(c, &trial)))
                .collect();
            let theirs: BTreeSet<String> = expand_conjuncts(&qo.on).iter().map(key).collect();
            mine == theirs
        });
        match found {
            Some((i, qo)) => {
                used.insert(i);
                model_in_query.insert(mo.alias.clone(), qo.alias.clone());
            }
            None => {
                // a name no query alias can take, so the lookup's columns never match a query's
                model_in_query.insert(mo.alias.clone(), format!("__dropped__{}", mo.alias));
                dropped.push(mo);
            }
        }
    }
    for mo in dropped {
        if !is_unique_lookup(mo, options) {
            return Err(Reject::new(
                ReasonCode::LeftJoinNotUnique,
                "the model LEFT JOINs a table on a key that is not declared unique, so it may repeat rows the query does not",
            ));
        }
        let alias = &mo.alias;
        let filters = model.conjuncts.iter().any(|c| reads_alias(c, alias))
            || model.group.iter().any(|g| reads_alias(g, alias))
            || model.having.iter().any(|h| reads_alias(h, alias))
            || model.qualify.iter().any(|h| reads_alias(h, alias))
            || model
                .outer
                .iter()
                .filter(|o| o.alias != *alias)
                .any(|o| o.on.iter().any(|c| reads_alias(c, alias)))
            || (model.distinct && model.outputs.iter().any(|(e, _)| reads_alias(e, alias)));
        if filters {
            return Err(Reject::new(
                ReasonCode::LeftJoinUnmatched,
                "the model filters, groups or deduplicates on a LEFT JOIN table, which the query does not read",
            ));
        }
    }
    let extra_outer = (0..query.outer.len())
        .filter(|i| !used.contains(i))
        .collect();
    Ok(SpineMatch {
        model_in_query,
        extra_outer,
    })
}

fn candidates_for(
    query: &Block,
    model: &Block,
    names: &[String],
    model_name: &str,
    mapping: &BTreeMap<String, String>,
    options: &ReuseOptions,
    notes: &mut Vec<Reject>,
) -> Vec<Candidate> {
    let inner_in_query: BTreeMap<String, String> = mapping
        .iter()
        .map(|(q, m)| (m.clone(), q.clone()))
        .collect();
    let spine = match match_spine(query, model, inner_in_query, options) {
        Ok(spine) => spine,
        Err(reject) => {
            notes.push(reject);
            return Vec::new();
        }
    };
    let model_in_query = spine.model_in_query;
    let extra_outer: Vec<&OuterJoin> = spine.extra_outer.iter().map(|i| &query.outer[*i]).collect();
    let extra_inner: BTreeSet<String> = query
        .tables
        .iter()
        .map(|(a, _)| a.clone())
        .filter(|a| !mapping.contains_key(a))
        .collect();
    let extras: BTreeSet<String> = extra_inner
        .iter()
        .cloned()
        .chain(extra_outer.iter().map(|o| o.alias.clone()))
        .collect();
    if !extra_outer.is_empty() && model.is_aggregate() {
        notes.push(Reject::new(
            ReasonCode::LeftJoinOverAggregate,
            "the query LEFT JOINs a lookup the model lacks, and the model aggregates before that lookup could join",
        ));
        return Vec::new();
    }
    let model_conj: Vec<Expr> = expand_conjuncts(&model.conjuncts)
        .iter()
        .map(|c| rename(c, &model_in_query))
        .collect();
    let model_keys: BTreeSet<String> = model_conj.iter().map(key).collect();
    let query_conj = expand_conjuncts(&query.conjuncts);
    let residual_all: Vec<Expr> = query_conj
        .iter()
        .filter(|c| !model_keys.contains(&key(c)))
        .cloned()
        .collect();
    // QUALIFY keeps the first rows of each window over the rows before it: a model's QUALIFY can
    // be reused only for the same QUALIFY over the same rows
    let model_qualify = model.qualify.as_ref().map(|e| rename(e, &model_in_query));
    if (model_qualify.is_some() || query.qualify.is_some())
        && (model.is_aggregate() || query.is_aggregate())
    {
        notes.push(Reject::new(
            ReasonCode::QualifyOverAggregate,
            "QUALIFY together with GROUP BY or an aggregate is not read",
        ));
        return Vec::new();
    }
    let carry_query_qualify = match (&model_qualify, &query.qualify) {
        (None, _) => true,
        (Some(m), Some(q)) if key(m) == key(q) => {
            if !residual_all.is_empty() || !extras.is_empty() {
                notes.push(Reject::new(
                    ReasonCode::QualifyFilterConflict,
                    "the query filters or joins rows the model's QUALIFY has already selected among",
                ));
                return Vec::new();
            }
            false
        }
        (Some(_), Some(_)) => {
            notes.push(Reject::new(
                ReasonCode::QualifyDiffers,
                "the query and the model have different QUALIFY clauses",
            ));
            return Vec::new();
        }
        (Some(_), None) => {
            notes.push(Reject::new(
                ReasonCode::QualifyMissingInQuery,
                "the model keeps only the rows its QUALIFY selects, and the query has no QUALIFY",
            ));
            return Vec::new();
        }
    };
    let renamed_outputs: Vec<(Expr, Option<String>)> = model
        .outputs
        .iter()
        .map(|(e, a)| (rename(e, &model_in_query), a.clone()))
        .collect();
    let renamed_group: Vec<Expr> = model
        .group
        .iter()
        .map(|g| rename(g, &model_in_query))
        .collect();
    let renamed_having = model.having.as_ref().map(|h| rename(h, &model_in_query));
    let mut rewriter = Rewriter::new(&renamed_outputs, names, model_name, extras.clone());
    rewriter.learn_equalities(&model_conj);

    // lookups the query adds over the model: each joins on its own keys, read from the model
    let mut outer_joins: Vec<Join> = Vec::new();
    for qo in &extra_outer {
        let on: Option<Vec<Expr>> = expand_conjuncts(&qo.on)
            .iter()
            .map(|c| rewriter.rewrite(c))
            .collect();
        let Some(on) = on.and_then(combine) else {
            return Vec::new();
        };
        outer_joins.push(Join {
            kind: JoinKind::Left,
            natural: false,
            relation: TableFactor::table(
                ObjectName::new(qo.table.split('.')),
                Some(Ident::new(qo.alias.clone())),
            ),
            constraint: JoinConstraint::On(on),
        });
    }
    let build_from = |select: &mut Select| {
        let mut joins = Vec::new();
        for (a, t) in &query.tables {
            if extra_inner.contains(a) {
                joins.push(Join {
                    kind: JoinKind::Cross,
                    natural: false,
                    relation: TableFactor::table(
                        ObjectName::new(t.split('.')),
                        Some(Ident::new(a.clone())),
                    ),
                    constraint: JoinConstraint::None,
                });
            }
        }
        joins.extend(outer_joins.iter().cloned());
        select.from = vec![TableWithJoins {
            relation: TableFactor::table(ObjectName::new([model_name]), None),
            joins,
        }];
    };
    let with_filters = |select: &mut Select, residuals: &[Expr]| -> bool {
        let mut rewritten = Vec::new();
        for r in residuals {
            match rewriter.rewrite(r) {
                Some(n) => rewritten.push(n),
                None => return false,
            }
        }
        select.where_clause = combine(rewritten);
        true
    };
    let ordered = |rewrite: &dyn Fn(&Expr) -> Option<Expr>| -> Option<Vec<OrderByExpr>> {
        let mut keys = Vec::new();
        for o in &query.order {
            let mut copy = o.clone();
            copy.expr = rewrite(&o.expr)?;
            keys.push(copy);
        }
        Some(keys)
    };
    let readable: Vec<Expr> = residual_all
        .iter()
        .filter(|r| rewriter.rewrite(r).is_some())
        .cloned()
        .collect();
    let mut residual_options: Vec<(&str, Vec<Expr>)> = vec![("filter", residual_all.clone())];
    if readable.len() != residual_all.len() {
        residual_options.push(("filter-implied-dropped", readable));
    }
    let finish = |select: Select, order: Vec<OrderByExpr>| -> String {
        let mut q = Query::from_select(select);
        q.order_by = order;
        query_to_sql_compact(&q)
    };
    let mut out = Vec::new();
    if !model.is_aggregate() {
        for (label, residuals) in &residual_options {
            let mut outputs = Vec::new();
            let mut ok = true;
            for (expr, alias) in &query.outputs {
                match rewriter.rewrite(expr) {
                    Some(n) => outputs.push(item(n, alias.clone())),
                    None => {
                        ok = false;
                        break;
                    }
                }
            }
            if !ok {
                continue;
            }
            let mut select = Select::new(outputs);
            select.distinct = query.distinct;
            build_from(&mut select);
            if !with_filters(&mut select, residuals) {
                continue;
            }
            if !query.group.is_empty() {
                let groups: Option<Vec<Expr>> =
                    query.group.iter().map(|g| rewriter.rewrite(g)).collect();
                let Some(groups) = groups else { continue };
                select.group_by = Some(GroupBy::Items(
                    groups.into_iter().map(GroupByItem::Expr).collect(),
                ));
            }
            if let Some(h) = &query.having {
                let Some(h) = rewriter.rewrite(h) else {
                    continue;
                };
                select.having = Some(h);
            }
            if carry_query_qualify {
                if let Some(q) = &query.qualify {
                    // QUALIFY runs on the rows the WHERE leaves, which are the query's rows
                    let Some(q) = rewriter.rewrite(q) else {
                        continue;
                    };
                    select.qualify = Some(q);
                }
            }
            let Some(order) = ordered(&|e| rewriter.rewrite(e)) else {
                continue;
            };
            out.push(Candidate {
                sql: finish(select, order),
                strategy: format!("spj-{label}"),
            });
        }
        return out;
    }
    let model_group_keys: BTreeSet<String> = renamed_group.iter().map(key).collect();
    let model_aggs = agg_available(&renamed_outputs, names);
    let model_having: Vec<String> = conjunct_keys(renamed_having.as_ref())
        .iter()
        .map(key)
        .collect();
    let mut fixed: BTreeSet<String> = BTreeSet::new();
    for c in &query_conj {
        if let Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } = c.unnested()
        {
            for (side, other) in [(left, right), (right, left)] {
                if sqlutil::is_column(side.unnested())
                    && matches!(other.unnested(), Expr::Literal(_))
                {
                    fixed.insert(key(side));
                }
            }
        }
    }
    let no_group = query.group.is_empty();
    let query_group_keys: BTreeSet<String> = query.group.iter().map(key).collect();
    let union: BTreeSet<String> = query_group_keys.union(&fixed).cloned().collect();
    let same = extras.is_empty()
        && (query_group_keys == model_group_keys
            || (!query.group.is_empty()
                && query_group_keys.is_subset(&model_group_keys)
                && model_group_keys.is_subset(&union)));
    // a model key pinned by an equality makes the grains equal; re-aggregating over the model
    // is proposed as well, since it is what the prover can merge
    let grains: Vec<bool> =
        if same && query_group_keys != model_group_keys && model_having.is_empty() {
            vec![true, false]
        } else {
            vec![same]
        };
    for (_, residuals) in &residual_options {
        for &same_grain in &grains {
            let mut query_having = conjunct_keys(query.having.as_ref());
            if !model_having.is_empty() {
                let mine: BTreeSet<String> = query_having.iter().map(key).collect();
                if !same_grain || !model_having.iter().all(|h| mine.contains(h)) {
                    continue;
                }
                query_having.retain(|h| !model_having.contains(&key(h)));
            }
            let regroup = std::cell::RefCell::new(Vec::new());
            let agg = AggRewriter {
                rewriter: &rewriter,
                model_aggs: &model_aggs,
                same_grain,
                alias: model_name,
                no_group,
                regroup: &regroup,
            };
            let mut outputs = Vec::new();
            let mut ok = true;
            for (expr, alias) in &query.outputs {
                match agg.visit(expr) {
                    Some(n) => outputs.push(item(n, alias.clone())),
                    None => {
                        ok = false;
                        break;
                    }
                }
            }
            if !ok {
                continue;
            }
            let mut select = Select::new(outputs);
            select.distinct = query.distinct;
            build_from(&mut select);
            if !with_filters(&mut select, residuals) {
                continue;
            }
            if !same_grain && !query.group.is_empty() {
                let groups: Option<Vec<Expr>> =
                    query.group.iter().map(|g| rewriter.rewrite(g)).collect();
                let Some(groups) = groups else { continue };
                select.group_by = Some(GroupBy::Items(
                    groups.into_iter().map(GroupByItem::Expr).collect(),
                ));
            }
            if !query_having.is_empty() {
                let parts: Option<Vec<Expr>> = query_having.iter().map(|h| agg.visit(h)).collect();
                let Some(parts) = parts else { continue };
                let having = combine(parts);
                if same_grain {
                    let mut all: Vec<Expr> = select.where_clause.take().into_iter().collect();
                    all.extend(having);
                    select.where_clause = combine(all);
                } else {
                    select.having = having;
                }
            }
            let Some(order) = ordered(&|e| agg.visit(e)) else {
                continue;
            };
            if !regroup.borrow().is_empty()
                && !regroup_by_model_keys(&mut select, &renamed_group, &rewriter)
            {
                continue;
            }
            out.push(Candidate {
                sql: finish(select, order),
                strategy: if same_grain {
                    "aggregate-same-grain"
                } else {
                    "aggregate-rollup"
                }
                .into(),
            });
        }
    }
    out
}

/// Group a same-grain replacement by the model's keys (one model row per group).
fn regroup_by_model_keys(select: &mut Select, model_group: &[Expr], rewriter: &Rewriter) -> bool {
    let keys: Option<Vec<Expr>> = model_group.iter().map(|g| rewriter.rewrite(g)).collect();
    let Some(mut keys) = keys else { return false };
    for item in &select.projection {
        if let SelectItem::Expr { expr, .. } = item {
            if !sqlutil::has_aggregate(expr) && !keys.iter().any(|k| key(k) == key(expr)) {
                keys.push(expr.clone());
            }
        }
    }
    select.group_by = Some(GroupBy::Items(
        keys.into_iter().map(GroupByItem::Expr).collect(),
    ));
    true
}

struct AggRewriter<'r> {
    rewriter: &'r Rewriter,
    model_aggs: &'r BTreeMap<String, String>,
    same_grain: bool,
    alias: &'r str,
    no_group: bool,
    regroup: &'r std::cell::RefCell<Vec<Expr>>,
}

impl AggRewriter<'_> {
    fn lookup(&self, agg: &Expr) -> Option<Expr> {
        self.model_aggs
            .get(&key(agg))
            .map(|name| column(self.alias, name))
    }

    fn visit(&self, e: &Expr) -> Option<Expr> {
        if let Expr::Function(f) = e {
            if sqlutil::is_aggregate_call(f) {
                return self.aggregate(e, f);
            }
        }
        let k = key(e);
        if let Some(name) = self.rewriter.available.get(&k) {
            return Some(column(self.alias, name));
        }
        match e {
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => return None,
            Expr::Literal(_) => return Some(e.clone()),
            _ => {}
        }
        let mut copy = e.clone();
        for child in copy.children_mut() {
            *child = self.visit(child)?;
        }
        Some(copy)
    }

    fn aggregate(&self, e: &Expr, f: &Function) -> Option<Expr> {
        let name = sqlutil::base_function_name(f);
        let arg = match f.args.first() {
            Some(FunctionArg::Expr(x)) => Some(x.clone()),
            _ => None,
        };
        let call = |n: &str, a: Expr| Expr::function(n, vec![a]);
        if f.distinct {
            if self.same_grain {
                if let Some(direct) = self.lookup(e) {
                    return Some(direct);
                }
            }
            if matches!(name.as_str(), "COUNT" | "SUM") {
                let args: Option<Vec<Expr>> = f
                    .args
                    .iter()
                    .map(|a| match a {
                        FunctionArg::Expr(x) => self.rewriter.rewrite(x),
                        _ => None,
                    })
                    .collect();
                let args = args?;
                if self.same_grain {
                    self.regroup.borrow_mut().push(e.clone());
                }
                let mut g = Function::new(&name, args);
                g.distinct = true;
                return Some(Expr::Function(Box::new(g)));
            }
            return None;
        }
        let direct = self.lookup(e);
        if self.same_grain {
            return direct;
        }
        if direct.is_none() || name == "AVG" {
            if name == "AVG" {
                let a = arg?;
                let total = self.lookup(&call("SUM", a.clone()));
                let count = self.lookup(&call("COUNT", a.clone())).or_else(|| {
                    self.lookup(&Expr::Function(Box::new(Function {
                        args: vec![FunctionArg::Wildcard],
                        ..Function::new("COUNT", vec![])
                    })))
                })?;
                let total = match total {
                    Some(t) => t,
                    None => {
                        let mean = self.lookup(&call("AVG", a))?;
                        Expr::binary(mean, BinaryOperator::Multiply, count.clone())
                    }
                };
                return Some(Expr::binary(
                    call("SUM", total),
                    BinaryOperator::Divide,
                    Expr::function(
                        "NULLIF",
                        vec![call("SUM", count), Expr::Literal(Literal::int(0))],
                    ),
                ));
            }
            if name == "MIN" || name == "MAX" {
                return self.rewriter.rewrite(&arg?).map(|a| call(&name, a));
            }
            return None;
        }
        let direct = direct?;
        match name.as_str() {
            "COUNT" | "COUNTIF" => {
                let total = call("SUM", direct);
                Some(if self.no_group {
                    Expr::function("COALESCE", vec![total, Expr::Literal(Literal::int(0))])
                } else {
                    total
                })
            }
            "SUM" | "MIN" | "MAX" => Some(call(&name, direct)),
            _ => None,
        }
    }
}

fn is_identity(q: &Query, model_name: &str, names: &[String]) -> bool {
    let Some(select) = sqlutil::single_select(q) else {
        return false;
    };
    if select.group_by.is_some()
        || select.having.is_some()
        || select.distinct
        || select.from.len() != 1
        || !select.from[0].joins.is_empty()
    {
        return false;
    }
    let outputs: Vec<&Expr> = select
        .projection
        .iter()
        .filter_map(|i| match i {
            SelectItem::Expr { expr, .. } => Some(expr),
            _ => None,
        })
        .collect();
    outputs.len() == names.len()
        && outputs.iter().zip(names).all(|(o, n)| {
            matches!(o, Expr::CompoundIdentifier(p) if p.len() == 2 && p[0].value == model_name && p[1].value == *n)
        })
}

/// The model's SQL with every output given the name the replacement uses.
fn named_model_sql(block: &Block, names: &[String], prepared: &Query) -> String {
    let mut q = prepared.clone();
    q.order_by.clear();
    if let SetExpr::Select(select) = &mut q.body {
        select.projection = block
            .outputs
            .iter()
            .zip(names)
            .map(|((e, _), n)| item(e.clone(), Some(n.clone())))
            .collect();
    }
    query_to_sql_compact(&q)
}

/// The replacement with the model's definition substituted for its name.
fn inline(replacement: &Query, model_name: &str, named_model: &str) -> Option<String> {
    let model = parse_one(named_model).ok()?;
    Some(inline_parsed(replacement, model_name, &model))
}

fn inline_parsed(replacement: &Query, model_name: &str, model: &Query) -> String {
    let mut tree = replacement.clone();
    tree.visit_tables_mut(&mut |factor, bound| {
        if bound {
            return;
        }
        if let TableFactor::Table { name, alias, .. } = factor {
            if name.parts().len() == 1 && name.parts()[0] == model_name {
                let a = alias.clone().unwrap_or_else(|| Ident::new(model_name));
                *factor = TableFactor::Derived {
                    subquery: Box::new(model.clone()),
                    alias: Some(a),
                    sample: None,
                };
            }
        }
    });
    query_to_sql_compact(&tree)
}

fn captures_model_reads_parsed(
    replacement: &Query,
    model_unqualified_refs: &BTreeSet<String>,
) -> bool {
    let Some(with) = &replacement.with else {
        return false;
    };
    with.ctes
        .iter()
        .any(|c| model_unqualified_refs.contains(&c.name.value.to_lowercase()))
}

fn name_clash(sqls: &[&str], options: &ReuseOptions) -> Result<String, Reject> {
    let known = options.known_tables();
    let mut spellings: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for sql in sqls {
        let q = parse_one(sql)?;
        for t in q.referenced_tables() {
            let name = t.name.to_lowercase();
            if name == options.model_name.to_lowercase() {
                return Ok("the SQL reads a table with the same name as the model".to_string());
            }
            let prefix: Vec<String> = [t.project.clone(), t.dataset.clone()]
                .into_iter()
                .flatten()
                .map(|p| p.to_lowercase())
                .collect();
            spellings.entry(name).or_default().insert(prefix.join("."));
        }
        q.walk_selects(|_| {});
        if let Some(with) = &q.with {
            for cte in &with.ctes {
                spellings
                    .entry(cte.name.value.to_lowercase())
                    .or_default()
                    .insert("<with>".into());
            }
        }
    }
    for (name, found) in &spellings {
        if known.contains(name) && found.len() > 1 {
            return Ok(
                "a CTE or qualified table clashes with another table sharing the same short name"
                    .to_string(),
            );
        }
    }
    Ok(String::new())
}

fn lineage_candidates(
    query: &Query,
    model: &Query,
    names: &[String],
    model_name: &str,
) -> Vec<Candidate> {
    let (Some(qs), Some(ms)) = (sqlutil::single_select(query), sqlutil::first_select(model)) else {
        return Vec::new();
    };
    // a column is read by its name, so every output of the model needs a known name: an opaque
    // model with a `*` or an unnamed expression has none to read
    if names.len() != ms.projection.len() || names.iter().any(String::is_empty) {
        return Vec::new();
    }
    let model_keys: Vec<String> = ms
        .projection
        .iter()
        .map(|i| match i {
            SelectItem::Expr { expr, .. } => key(expr),
            _ => String::new(),
        })
        .collect();
    let mut items = Vec::new();
    for i in &qs.projection {
        let SelectItem::Expr { expr, alias } = i else {
            return Vec::new();
        };
        let Some(name) = model_keys
            .iter()
            .position(|k| *k == key(expr))
            .and_then(|position| names.get(position))
            .filter(|n| !n.is_empty())
        else {
            return Vec::new();
        };
        items.push(item(
            column(model_name, name),
            alias.as_ref().map(|a| a.value.clone()),
        ));
    }
    let mut select = Select::new(items);
    select.from = vec![TableWithJoins::table(ObjectName::new([model_name]))];
    vec![Candidate {
        sql: query_to_sql_compact(&Query::from_select(select)),
        strategy: "projection-by-lineage".into(),
    }]
}

/// The note a proof through merged derived tables carries.
pub const VIEW_MERGING_ASSUMPTION: &str =
    "derived tables merged into the queries that read them (view merging)";

/// A prover answer and the exact pair it answers.
struct Proof {
    result: kumosql_prover::EquivalenceResult,
    left: String,
    right: String,
    /// The pair is the view-merged form of the queries asked about.
    merged: bool,
}

fn prove_options(options: &ReuseOptions) -> ProveOptions {
    ProveOptions {
        compare_names: false,
        schema: Some(options.prover_schema()),
        ..ProveOptions::default()
    }
}

fn prove(query_sql: &str, replacement_sql: &str, options: &ReuseOptions) -> Proof {
    let prove_options = prove_options(options);
    let first = prove_equivalent(query_sql, replacement_sql, &prove_options);
    let asked = |result| Proof {
        result,
        left: query_sql.to_string(),
        right: replacement_sql.to_string(),
        merged: false,
    };
    if first.status != EquivalenceStatus::Unknown {
        return asked(first);
    }
    // View merging keeps the meaning on successful runs; the prover may see through the merged
    // forms.
    let merged = |sql: &str| {
        parse_one(sql)
            .ok()
            .map(|q| query_to_sql_compact(&merge_derived_all(q)))
    };
    match (merged(query_sql), merged(replacement_sql)) {
        (Some(l), Some(r)) if l != query_sql || r != replacement_sql => {
            let mut second = prove_equivalent(&l, &r, &prove_options);
            if second.status == EquivalenceStatus::Proven {
                second.assumptions.push(VIEW_MERGING_ASSUMPTION.into());
                return Proof {
                    result: second,
                    left: l,
                    right: r,
                    merged: true,
                };
            }
            asked(first)
        }
        _ => asked(first),
    }
}

/// Lower-case output names of `sql`, when every one is known.
fn known_names(sql: &str) -> Option<Vec<String>> {
    let names = parse_one(sql).ok()?.output_names()?;
    if names.iter().any(String::is_empty) {
        return None;
    }
    Some(names.iter().map(|n| n.to_lowercase()).collect())
}

/// What `proof` establishes and whether a caller may substitute the replacement automatically
/// under [`ReuseOptions::admission`]. The positional proof covers names only when both output
/// name lists are known and equal; a proof through view merging holds only where both queries
/// succeed (merging can drop or move a failing expression); a query with ORDER BY is compared as
/// a bag, so its order is never admitted.
fn admit(proof: &Proof, options: &ReuseOptions, ordered: bool) -> (ProofOutcome, Admission) {
    let mut assessment = assess(
        &proof.left,
        &proof.right,
        &proof.result,
        &prove_options(options),
    );
    let outcome = assessment.outcome;
    let mut notes: Vec<AdmissionReason> = Vec::new();
    if !assessment.observation.names {
        if let (Some(l), Some(r)) = (known_names(&proof.left), known_names(&proof.right)) {
            if l == r {
                assessment.observation.names = true;
                notes.push(AdmissionReason::new(
                    AdmissionCode::Proven,
                    "the output names are the same in the same order, so the positional proof covers them",
                ));
            }
        }
    }
    // the note is a consumer premise, judged below
    assessment
        .premises
        .retain(|p| !(proof.merged && p.text == VIEW_MERGING_ASSUMPTION));
    let mut admission = decide(&assessment, &options.admission);
    if proof.merged {
        admission = admission.and(if options.admission.accept_error_scope {
            Admission::permit(AdmissionReason::new(
                AdmissionCode::AuthorizedPremise,
                VIEW_MERGING_ASSUMPTION,
            ))
        } else {
            Admission::refuse(AdmissionReason::new(
                AdmissionCode::OutOfScope,
                format!("{VIEW_MERGING_ASSUMPTION}: only inputs on which both queries succeed"),
            ))
        });
    }
    if ordered {
        admission = admission.and(Admission::refuse(AdmissionReason::new(
            AdmissionCode::OutOfScope,
            ORDER_ASSUMPTION,
        )));
    }
    if admission.permitted {
        admission.reasons.extend(notes);
    }
    (outcome, admission)
}

/// Merge every plain projection-and-filter over one derived table into that table, repeatedly.
pub(crate) fn merge_derived_all(mut q: Query) -> Query {
    for _ in 0..8 {
        match merge_derived(&q) {
            Some(next) => q = next,
            None => break,
        }
    }
    q
}

/// `SELECT f(d.c) FROM (inner) AS d WHERE p(d.c)` as one SELECT: the outer expressions read the
/// inner definitions, and the filter joins the inner WHERE (or its HAVING when the inner select
/// groups). Only sound shapes are merged: one source, no outer grouping, distinct, window or
/// limit; an inner select without DISTINCT, LIMIT or volatile calls (and without windows or
/// QUALIFY when a filter moves in).
fn merge_derived(q: &Query) -> Option<Query> {
    if q.limit.is_some() || !q.pipes.is_empty() {
        return None;
    }
    let SetExpr::Select(outer) = &q.body else {
        return None;
    };
    if outer.from.len() != 1
        || !outer.from[0].joins.is_empty()
        || outer.group_by.is_some()
        || outer.having.is_some()
        || outer.qualify.is_some()
        || outer.distinct
        || !outer.window.is_empty()
    {
        return None;
    }
    let TableFactor::Derived {
        subquery,
        alias,
        sample: None,
    } = &outer.from[0].relation
    else {
        return None;
    };
    if subquery.limit.is_some() || !subquery.pipes.is_empty() {
        return None;
    }
    let SetExpr::Select(inner) = &subquery.body else {
        return None;
    };
    if inner.distinct || inner.select_as.is_some() {
        return None;
    }
    let volatile = kumosql_prover::volatile::scan_query(subquery);
    if !volatile.per_row.is_empty() || !volatile.stable.is_empty() {
        return None;
    }
    let mut defs: BTreeMap<String, Expr> = BTreeMap::new();
    for item in &inner.projection {
        let SelectItem::Expr { expr, .. } = item else {
            return None;
        };
        let name = item.output_name()?.to_lowercase();
        if defs.insert(name, expr.clone()).is_some() {
            return None;
        }
    }
    let alias = alias.as_ref().map(|a| a.value.to_lowercase());
    let grouped = inner.group_by.is_some()
        || inner.having.is_some()
        || inner
            .projection
            .iter()
            .any(|i| matches!(i, SelectItem::Expr { expr, .. } if sqlutil::has_aggregate(expr)));
    let substitute = |e: &Expr| -> Option<Expr> {
        if sqlutil::has_subquery(e) || sqlutil::has_aggregate(e) || sqlutil::has_window(e) {
            return None;
        }
        let mut copy = e.clone();
        sqlutil::replace_columns(&mut copy, &mut |c: &Expr| -> Result<Expr, ()> {
            let parts = sqlutil::column_parts(c).ok_or(())?;
            let name = match parts.as_slice() {
                [n] => n.to_lowercase(),
                [t, n] if alias.as_deref() == Some(t.to_lowercase().as_str()) => n.to_lowercase(),
                _ => return Err(()),
            };
            let def = defs.get(&name).ok_or(())?;
            Ok(
                if matches!(
                    def,
                    Expr::Identifier(_)
                        | Expr::CompoundIdentifier(_)
                        | Expr::Literal(_)
                        | Expr::Function(_)
                        | Expr::Nested(_)
                ) {
                    def.clone()
                } else {
                    Expr::Nested(Box::new(def.clone()))
                },
            )
        })
        .ok()?;
        Some(copy)
    };
    let mut merged = (**inner).clone();
    let mut projection = Vec::new();
    for item in &outer.projection {
        let SelectItem::Expr {
            expr,
            alias: out_alias,
        } = item
        else {
            return None;
        };
        let new = substitute(expr)?;
        let name = out_alias
            .as_ref()
            .map(|a| a.value.clone())
            .or_else(|| expr.implicit_name());
        let keeps_name = name.is_some() && new.implicit_name() == name;
        projection.push(SelectItem::Expr {
            expr: new,
            alias: if keeps_name {
                None
            } else {
                name.map(Ident::new)
            },
        });
    }
    merged.projection = projection;
    if let Some(filter) = &outer.where_clause {
        if sqlutil::has_window(&Expr::Subquery(subquery.clone())) || inner.qualify.is_some() {
            return None;
        }
        let condition = substitute(filter)?;
        if grouped {
            let mut parts: Vec<Expr> = merged.having.take().into_iter().collect();
            parts.push(condition);
            merged.having = combine(parts);
        } else {
            let mut parts: Vec<Expr> = merged.where_clause.take().into_iter().collect();
            parts.push(condition);
            merged.where_clause = combine(parts);
        }
    }
    if inner
        .projection
        .iter()
        .any(|i| matches!(i, SelectItem::Expr { expr, .. } if sqlutil::has_window(expr)))
        && outer.where_clause.is_some()
    {
        return None;
    }
    let mut out = Query::from_select(merged);
    out.with = match (&q.with, &subquery.with) {
        (None, None) => None,
        (Some(w), None) | (None, Some(w)) => Some(w.clone()),
        (Some(_), Some(_)) => return None,
    };
    out.order_by = q.order_by.clone();
    if !out.order_by.is_empty() {
        return None;
    }
    Some(out)
}

/// A verified replacement for `query_sql` that reads the model, or why not.
///
/// When the query or the model has a CTE the splicer cannot read (`cte_not_inlinable`), a CTE of
/// the query that is proven equivalent to one of the model's is read on both sides as one opaque
/// relation, and the pair is tried again (see `shared_ctes`).
pub fn rewrite_over_model(query_sql: &str, model_sql: &str, options: &ReuseOptions) -> ModelReuse {
    let shared = rewrite_shared(query_sql, model_sql, options);
    let mut reuse =
        if shared.rewritten() || shared.status == "proven_not_admitted" || options.identity {
            shared
        } else {
            side_lookups::answer(query_sql, model_sql, options, shared)
        };
    if reuse.status == "proven_not_admitted" {
        reuse.unproven = unproven::not_admitted(query_sql, model_sql, options, &reuse);
    }
    reuse
}

/// The result of a candidate the prover proved: `rewritten`, or `proven_not_admitted` when the
/// options do not admit what the proof rests on.
fn proven(
    candidate: Candidate,
    inlined_sql: String,
    query_sql: String,
    model_columns: Vec<String>,
    proof: &Proof,
    options: &ReuseOptions,
    ordered: bool,
) -> ModelReuse {
    let mut assumptions = proof.result.assumptions.clone();
    if ordered {
        assumptions.push(ORDER_ASSUMPTION.into());
    }
    let (outcome, admission) = admit(proof, options, ordered);
    let permitted = admission.permitted;
    let missing = unproven::missing_premises(&admission, &options.admission, |admission| {
        let options = ReuseOptions {
            admission,
            ..options.clone()
        };
        admit(proof, &options, ordered).1
    });
    let reason = if permitted {
        "proven equivalent to the query with the model's definition substituted".into()
    } else {
        format!(
            "candidate `{}` is proven equivalent but not admitted for automatic use: {}",
            candidate.sql,
            admission
                .reasons
                .iter()
                .map(|r| r.detail.as_str())
                .collect::<Vec<_>>()
                .join("; ")
        )
    };
    ModelReuse {
        sql: permitted.then(|| candidate.sql.clone()),
        candidate: Some(candidate.sql),
        missing,
        strategy: Some(candidate.strategy),
        assumptions,
        model_columns,
        inlined_sql: Some(inlined_sql),
        query_sql: Some(query_sql),
        outcome: Some(outcome),
        admission: Some(admission),
        ..ModelReuse::status(
            if permitted {
                "rewritten"
            } else {
                "proven_not_admitted"
            },
            reason,
        )
    }
}

/// [`rewrite_over_model`] reading every lookup the model has.
fn rewrite_shared(query_sql: &str, model_sql: &str, options: &ReuseOptions) -> ModelReuse {
    let direct = rewrite_with(query_sql, model_sql, options, &[]);
    if direct.rewritten()
        || direct.status == "proven_not_admitted"
        || direct.reason_code.as_deref() != Some(ReasonCode::CteNotInlinable.as_str())
    {
        return direct;
    }
    match shared_ctes::share(query_sql, model_sql, options) {
        Ok(shared) => {
            let mut reuse = rewrite_with(
                &shared.query_sql,
                &shared.model_sql,
                &shared.options,
                &shared.relations,
            );
            if !matches!(reuse.status.as_str(), "rewritten" | "proven_not_admitted") {
                return ModelReuse {
                    reason: format!(
                        "{}; reading the CTEs shared with the model as one relation did not prove a replacement either",
                        direct.reason
                    ),
                    candidates_tried: direct.candidates_tried + reuse.candidates_tried,
                    ..direct
                };
            }
            shared.apply(&mut reuse, options);
            reuse
        }
        Err(shared_ctes::NotShared::NotEquivalent) => ModelReuse {
            reason: format!(
                "{}; no CTE of the query was proven equivalent to a CTE of the model, so none is read as a shared relation",
                direct.reason
            ),
            ..direct
        },
        Err(shared_ctes::NotShared::NoOpaqueCte) => direct,
    }
}

/// [`rewrite_over_model`] without CTE sharing. A candidate that reads one of `opaque_relations`
/// directly is not tried.
fn rewrite_with(
    query_sql: &str,
    model_sql: &str,
    options: &ReuseOptions,
    opaque_relations: &[String],
) -> ModelReuse {
    let model_name = options.model_name.to_lowercase();
    match name_clash(&[query_sql, model_sql], options) {
        Err(e) => return ModelReuse::rejected("unsupported", &e),
        Ok(clash) if !clash.is_empty() => {
            return ModelReuse::rejected("unsupported", &Reject::new(ReasonCode::NameClash, clash))
        }
        Ok(_) => {}
    }
    // a model whose CTEs cannot be spliced is still read whole, as an opaque model
    let (model_tree, spliced_error) = match prepare(model_sql, options) {
        Ok(t) => (t, None),
        Err(e) => match prepare_unspliced(model_sql, options) {
            Ok(t) if t.with.is_some() => (t, Some(e)),
            _ => return ModelReuse::rejected("unsupported", &e.of_model()),
        },
    };
    let (model, names, named_model, opaque) =
        match spliced_error.map_or_else(|| block_of(&model_tree), Err) {
            Ok(block) => {
                let names = output_names(&block);
                let named = named_model_sql(&block, &names, &model_tree);
                (Some(block), names, named, None)
            }
            Err(error) => {
                let names = model_tree.output_names().unwrap_or_default();
                (
                    None,
                    names,
                    query_to_sql_compact(&model_tree),
                    Some(error.of_model()),
                )
            }
        };
    let plain_query = match plain(query_sql) {
        Ok(q) => q,
        Err(e) => return ModelReuse::rejected("unsupported", &e),
    };
    let plain_query_sql = query_to_sql_compact(&plain_query);
    let mut whole_reason: Option<Reject> = None;
    let mut notes: Vec<Reject> = Vec::new();
    let mut proposed = 0usize;
    let mut candidates: Vec<Candidate> = Vec::new();
    let explicit_width = sqlutil::single_select(&plain_query)
        .filter(|s| !s.projection.iter().any(SelectItem::is_star))
        .map(|s| s.projection.len());
    if !names.is_empty()
        && !names.iter().any(String::is_empty)
        && explicit_width.is_none_or(|w| w == names.len())
    {
        let items = names
            .iter()
            .map(|n| item(column(&model_name, n), None))
            .collect();
        let mut select = Select::new(items);
        select.from = vec![TableWithJoins::table(ObjectName::new(
            [model_name.as_str()],
        ))];
        candidates.push(Candidate {
            sql: query_to_sql_compact(&Query::from_select(select)),
            strategy: "same-as-model".into(),
        });
    }
    match &model {
        None => {
            if !matches!(model_tree.body, SetExpr::Select(_)) {
                candidates.push(Candidate {
                    sql: format!("SELECT * FROM {model_name}"),
                    strategy: "same-as-model".into(),
                });
            }
            if let Ok(prepared) = prepare(query_sql, options) {
                candidates.extend(lineage_candidates(
                    &prepared,
                    &model_tree,
                    &names,
                    &model_name,
                ));
            }
        }
        Some(model_block) => match prepare(query_sql, options).and_then(|q| block_of(&q)) {
            Ok(query_block) => {
                let found = propose(
                    &query_block,
                    model_block,
                    &names,
                    &model_name,
                    options,
                    &mut notes,
                );
                proposed = found.len();
                candidates.extend(found)
            }
            Err(e) => whole_reason = Some(e),
        },
    }
    if options.identity {
        candidates
            .retain(|c| parse_one(&c.sql).is_ok_and(|q| is_identity(&q, &model_name, &names)));
    } else if let Some(model_block) = &model {
        candidates.extend(nested_pieces(
            &plain_query,
            model_block,
            &names,
            &model_name,
            options,
        ));
    }
    let named_model_parsed = parse_one(&named_model).ok();
    let model_unqualified_refs: BTreeSet<String> = named_model_parsed
        .as_ref()
        .map(|m| {
            m.referenced_tables()
                .into_iter()
                .filter(|t| t.project.is_none() && t.dataset.is_none())
                .map(|t| t.name.to_lowercase())
                .collect()
        })
        .unwrap_or_default();
    let mut tried = 0;
    let mut refused: Option<ModelReuse> = None;
    for candidate in &candidates {
        let Ok(replacement) = parse_one(&candidate.sql) else {
            continue;
        };
        if !opaque_relations.is_empty()
            && replacement
                .referenced_tables()
                .iter()
                .any(|t| opaque_relations.contains(&t.name.to_lowercase()))
        {
            continue;
        }
        tried += 1;
        if captures_model_reads_parsed(&replacement, &model_unqualified_refs) {
            continue;
        }
        let Some(model_parsed) = named_model_parsed.as_ref() else {
            continue;
        };
        let replacement_sql = inline_parsed(&replacement, &model_name, model_parsed);
        let proof = prove(&plain_query_sql, &replacement_sql, options);
        if proof.result.status == EquivalenceStatus::Proven {
            let found = ModelReuse {
                candidates_tried: tried,
                ..proven(
                    candidate.clone(),
                    replacement_sql,
                    plain_query_sql.clone(),
                    names.clone(),
                    &proof,
                    options,
                    !plain_query.order_by.is_empty(),
                )
            };
            if found.status == "rewritten" {
                return found;
            }
            // proved but not admitted: keep the first such proof for the report and try the
            // other candidates, which may be admitted
            refused.get_or_insert(found);
        }
    }
    if let Some(mut refused) = refused {
        refused.candidates_tried = tried;
        return refused;
    }
    let base = |status: &str, reason: String| ModelReuse {
        model_columns: names.clone(),
        candidates_tried: tried,
        ..ModelReuse::status(status, reason)
    };
    if let Some(reject) = &opaque {
        return ModelReuse {
            model_columns: names.clone(),
            candidates_tried: tried,
            ..ModelReuse::rejected("unsupported", reject)
        };
    }
    if let Some(reject) = &whole_reason {
        // the query was not read as one block; only pieces of it could be offered to the prover
        if tried <= 1 {
            return ModelReuse {
                model_columns: names.clone(),
                candidates_tried: tried,
                ..ModelReuse::rejected("unsupported", reject)
            };
        }
        return ModelReuse {
            model_columns: names.clone(),
            candidates_tried: tried,
            reason_code: Some(reject.code.as_str().into()),
            ..ModelReuse::status(
                "no_rewrite",
                format!(
                    "{tried} candidate replacement(s) were not proven equivalent; the query as a whole was not read: {reject}"
                ),
            )
        };
    }
    // both were read, and the model cannot answer for a known reason
    if proposed == 0 {
        if let Some(reject) = notes.first() {
            return ModelReuse {
                model_columns: names.clone(),
                candidates_tried: tried,
                ..ModelReuse::rejected("no_rewrite", reject)
            };
        }
    }
    base(
        "no_rewrite",
        format!("{tried} candidate replacement(s) were not proven equivalent"),
    )
}

/// Replace sub-selects of the query (CTE bodies, derived tables) by answers from the model.
fn nested_pieces(
    plain_query: &Query,
    model: &Block,
    names: &[String],
    model_name: &str,
    options: &ReuseOptions,
) -> Vec<Candidate> {
    let sites = sqlutil::select_sites(plain_query);
    let mut pieces: Vec<(usize, Select, Vec<usize>, usize)> = Vec::new();
    for (index, site) in sites.iter().enumerate() {
        if index == 0 && site.location == "query" && site.with.is_none() {
            continue;
        }
        let mut unit = Query::from_select(site.select.clone());
        if let Some(q) = site.query {
            unit.order_by = q.order_by.clone();
            unit.limit = q.limit.clone();
        }
        let Ok(prepared) = prepare(&query_to_sql_compact(&unit), options) else {
            continue;
        };
        let Ok(block) = block_of(&prepared) else {
            continue;
        };
        let found = propose(&block, model, names, model_name, options, &mut Vec::new())
            .into_iter()
            .find(|c| c.strategy.starts_with("spj") || c.strategy.starts_with("aggregate"));
        if let Some(c) = found {
            if let Ok(q) = parse_one(&c.sql) {
                if let Some(s) = sqlutil::single_select(&q) {
                    pieces.push((
                        index,
                        s.clone(),
                        site.ancestors.clone(),
                        sqlutil::addr(site.select),
                    ));
                }
            }
        }
    }
    let mut chosen: Vec<(usize, Select)> = Vec::new();
    let addresses: Vec<usize> = pieces.iter().map(|p| p.3).collect();
    for (index, select, ancestors, _) in &pieces {
        if ancestors.iter().any(|a| {
            addresses.contains(a)
                && chosen
                    .iter()
                    .any(|(i, _)| sqlutil::addr(sites[*i].select) == *a)
        }) {
            continue;
        }
        chosen.push((*index, select.clone()));
    }
    let swapped = |picked: &[(usize, Select)]| -> Option<Candidate> {
        let mut tree = plain_query.clone();
        let mut ordered: Vec<&(usize, Select)> = picked.iter().collect();
        ordered.sort_by_key(|item| std::cmp::Reverse(item.0));
        for (index, select) in ordered {
            if !crate::shared_logic::replace_select(&mut tree, *index, select.clone()) {
                return None;
            }
        }
        Some(Candidate {
            sql: query_to_sql_compact(&tree),
            strategy: "partial:nested".into(),
        })
    };
    let mut out = Vec::new();
    if chosen.is_empty() {
        return out;
    }
    out.extend(swapped(&chosen));
    if chosen.len() > 1 {
        for one in &chosen {
            out.extend(swapped(std::slice::from_ref(one)));
        }
    }
    out
}

/// The verdict on a replacement someone else proposed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplacementCheck {
    /// `proven` (admitted), `proven_with_assumptions`, `refuted`, `unknown` or `unsupported`.
    pub status: String,
    pub reason: String,
    /// The counterexample's description when refuted.
    pub witness: Option<String>,
    pub assumptions: Vec<String>,
    /// What the prover established (absent when the input was not read).
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<ProofOutcome>,
    /// Whether the replacement may stand in for the query automatically. `proven` is reported
    /// only when this permits it; a proof it refuses is `proven_with_assumptions`. Not read back
    /// from JSON.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub admission: Option<Admission>,
}

/// Is `replacement_sql` (reading the model by name) equal to `query_sql` once the model is
/// substituted? A replacement the prover shows different, with a checked counterexample, is
/// `refuted`.
pub fn check_replacement(
    query_sql: &str,
    model_sql: &str,
    replacement_sql: &str,
    options: &ReuseOptions,
) -> ReplacementCheck {
    let unsupported = |reason: String| ReplacementCheck {
        status: "unsupported".into(),
        reason,
        witness: None,
        assumptions: Vec::new(),
        outcome: None,
        admission: None,
    };
    let model_name = options.model_name.to_lowercase();
    let model_tree = match prepare(model_sql, options) {
        Ok(t) => t,
        Err(e) => return unsupported(format!("model: {e}")),
    };
    let block = match block_of(&model_tree) {
        Ok(b) => b,
        Err(e) => return unsupported(format!("model: {e}")),
    };
    let names = output_names(&block);
    let named = named_model_sql(&block, &names, &model_tree);
    let plain_query = match plain(query_sql) {
        Ok(q) => q,
        Err(e) => return unsupported(e.to_string()),
    };
    let replacement = match plain(replacement_sql) {
        Ok(q) => q,
        Err(e) => return unsupported(format!("parse error in the replacement: {e}")),
    };
    let Some(inlined) = inline(&replacement, &model_name, &named) else {
        return unsupported("the model could not be inlined".into());
    };
    let proof = prove(&query_to_sql_compact(&plain_query), &inlined, options);
    let (outcome, admission) = admit(&proof, options, !plain_query.order_by.is_empty());
    let result = proof.result;
    let check =
        |status: &str, reason: String, witness: Option<String>, assumptions: Vec<String>| {
            ReplacementCheck {
                status: status.into(),
                reason,
                witness,
                assumptions,
                outcome: Some(outcome),
                admission: Some(admission.clone()),
            }
        };
    match result.status {
        // `proven` only with a proof automatic use admits; otherwise the proof is reported with
        // what it rests on
        EquivalenceStatus::Proven => check(
            if admission.permitted {
                "proven"
            } else {
                "proven_with_assumptions"
            },
            result.reason,
            None,
            result.assumptions,
        ),
        EquivalenceStatus::NotEquivalent => check(
            "refuted",
            "a database on which the two return different rows".into(),
            result.counterexample.map(|c| c.description),
            Vec::new(),
        ),
        EquivalenceStatus::Unknown => check(
            "unknown",
            result.reason,
            None,
            result.conditional_assumptions,
        ),
    }
}

/// The text of an expression over the model (for reports).
pub fn describe_expr(e: &Expr) -> String {
    Vars::new().render(e)
}

// --------------------------------------------------------------- for view mining

/// The join graph inputs of one query: `(tables, conjuncts, columns read)`.
pub(crate) struct ReadQuery {
    pub tables: Vec<(String, String)>,
    pub conjuncts: Vec<Expr>,
    pub roots: Vec<Expr>,
}

/// What view mining read from one workload query.
pub(crate) struct MinedRead {
    /// The query's own SELECT and, for each CTE, the CTE's SELECT: every one that could be read.
    pub units: Vec<ReadQuery>,
    /// Features of the query that keep the reuse engine from proving a rewrite of it over a view
    /// (`with`, `window`, `qualify`, `limit`). The join under them is still mined.
    pub features: BTreeSet<&'static str>,
}

fn collect_units(q: Query, cte_names: &mut BTreeSet<String>, units: &mut Vec<Query>) {
    let mut q = q;
    let with = q.with.take();
    units.push(q);
    if let Some(with) = with {
        for cte in &with.ctes {
            cte_names.insert(cte.name.value.clone());
        }
        for cte in with.ctes {
            collect_units(*cte.query, cte_names, units);
        }
    }
}

/// The stable skip code of a query the mining reader could not read.
fn mining_code(reject: &Reject) -> &'static str {
    match reject.code {
        ReasonCode::ParseError => "parse_error",
        ReasonCode::NotAQuery => "not_a_single_query",
        ReasonCode::UnresolvedColumn | ReasonCode::NameClash => "unresolved_columns",
        ReasonCode::UnsupportedQueryForm if reject.message == "no FROM" => "no_from",
        ReasonCode::DerivedTable => "derived_table",
        ReasonCode::StarProjection => "star",
        ReasonCode::UnsupportedGrouping => "grouping",
        ReasonCode::UnsupportedExpression if reject.message.contains("Unnest") => "unnest",
        ReasonCode::UnsupportedExpression => "subquery",
        ReasonCode::NamedWindow => "named_window",
        ReasonCode::UnsupportedJoin
        | ReasonCode::LeftJoinOrder
        | ReasonCode::LeftJoinNotUnique
        | ReasonCode::LeftJoinUnmatched
        | ReasonCode::LeftJoinOverAggregate => "outer_join",
        ReasonCode::UsingJoin => "using_join",
        ReasonCode::RecursiveCte => "recursive_cte",
        ReasonCode::LimitOrOffset => "pipe_syntax",
        _ => "set_operation",
    }
}

/// Read a workload query for view mining, or the stable code of why it cannot be read. A
/// non-recursive `WITH` is read as one query per CTE plus the main query (a CTE's own name is not
/// a table); window functions, `QUALIFY` and `LIMIT` do not change the join under them. A `LEFT
/// JOIN` is not part of the inner join a view could hold: its keys are read, and a condition that
/// reads it is no join edge.
pub(crate) fn read_for_mining(
    sql: &str,
    options: &ReuseOptions,
) -> Result<MinedRead, &'static str> {
    let statements = kumosql_sql::parse_statements(sql).map_err(|_| "parse_error")?;
    let Ok([Statement::Query(q)]) = <[Statement; 1]>::try_from(statements) else {
        return Err("not_a_single_query");
    };
    read_for_mining_query(*q, options)
}

pub(crate) fn read_for_mining_query(
    mut q: Query,
    options: &ReuseOptions,
) -> Result<MinedRead, &'static str> {
    lowercase_query(&mut q);
    if q.with.as_ref().is_some_and(|w| w.recursive) {
        return Err("recursive_cte");
    }
    let mut features: BTreeSet<&'static str> = BTreeSet::new();
    if q.with.is_some() {
        features.insert("with");
    }
    let mut cte_names = BTreeSet::new();
    let mut parsed = Vec::new();
    collect_units(q, &mut cte_names, &mut parsed);
    let mut units = Vec::new();
    let mut first_error: Option<&'static str> = None;
    for (index, unit) in parsed.into_iter().enumerate() {
        let limited = unit.limit.is_some();
        let read = qualify_plain(unit, options)
            .and_then(|prepared| block_with(&prepared, true))
            .map_err(|e| mining_code(&e));
        let block = match read {
            Ok(found) => found,
            Err(code) => {
                // The main query decides the code a skipped query is reported with.
                if index == 0 || first_error.is_none() {
                    first_error = Some(code);
                }
                continue;
            }
        };
        if limited {
            features.insert("limit");
        }
        if block.qualify.is_some() {
            features.insert("qualify");
        }
        let windowed = block
            .outputs
            .iter()
            .map(|(e, _)| e)
            .chain(block.conjuncts.iter())
            .chain(block.group.iter())
            .chain(block.having.iter())
            .chain(block.qualify.iter())
            .any(sqlutil::has_window);
        if windowed {
            features.insert("window");
        }
        let mut roots: Vec<Expr> = block.outputs.iter().map(|(e, _)| e.clone()).collect();
        roots.extend(block.conjuncts.iter().cloned());
        roots.extend(block.group.iter().cloned());
        roots.extend(block.order.iter().map(|o| o.expr.clone()));
        roots.extend(block.having.iter().cloned());
        roots.extend(block.qualify.iter().cloned());
        roots.extend(block.outer.iter().flat_map(|o| o.on.iter().cloned()));
        let outer = block.outer_aliases();
        let conjuncts = expand_conjuncts(&block.conjuncts)
            .into_iter()
            .filter(|c| !outer.iter().any(|a| reads_alias(c, a)))
            .collect();
        units.push(ReadQuery {
            tables: block
                .tables
                .into_iter()
                .filter(|(_, table)| !cte_names.contains(table))
                .collect(),
            conjuncts,
            roots,
        });
    }
    if units.is_empty() {
        return Err(first_error.unwrap_or("unresolved_columns"));
    }
    Ok(MinedRead { units, features })
}

#[allow(dead_code)]
fn debug_sql(e: &Expr) -> String {
    expr_to_sql(e)
}
