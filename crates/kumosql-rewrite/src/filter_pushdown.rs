//! Propose moving a filter from every reader of a model into the model itself.
//!
//! A filter is proposed only when it is safe to describe as a move: every consumer of the model
//! applies the same predicate (or one that implies it, in three-valued logic) to that model's
//! rows, every consumer was parsed, the consumer set is complete (no reader outside the analysed
//! models, no model whose reads are unknown), and the predicate can be written against the
//! model's own sources. Anything else is reported as a refusal with its reason, never as a
//! proposal.
//!
//! Proposals are advice only: `ready` is always false. Verifying each consumer belongs to a later
//! step, so every consumer is labelled `unproven`. No cost data is invented: the cost rationale
//! says it is unknown.

use std::collections::{BTreeMap, BTreeSet};

use indexmap::IndexMap;
use kumosql_pipeline::{
    build_query_graph, GraphOptions, ModelKind, ObservedRead, Pipeline, SchemaFile, SourceSchema,
};
use kumosql_prover::logic::{implies, PredicateFacts};
use kumosql_sql::ast::*;
use serde::Serialize;
use serde_json::{json, Value};

use crate::ast_util::{
    and_all, collect_refs, conjuncts, expr_is_volatile, for_each_column_mut, has_aggregate,
    has_subquery, has_window, one_part,
};
use crate::cleanup::factor_name;
use crate::sqlx::{resolver, Input};

/// The kind of every proposal.
pub const KIND: &str = "upstream_filter";

const UNPARSED_CODES: &[&str] = &["parse_error", "no_query", "qualify_error"];
const BLIND_CODES: &[&str] = &["unknown_reads", "unresolved_template"];

/// Why no filter was proposed for a model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Refusal {
    pub model: String,
    /// `graph_incomplete`, `unknown_consumer`, `unsupported_target`, `target_unparsed`,
    /// `consumer_unparsed`, `unsupported_read`, `no_common_filter`, `unsafe_target`,
    /// `unmappable_filter`.
    pub reason: String,
    pub detail: String,
}

impl Refusal {
    pub fn to_json(&self) -> Value {
        json!({"model": self.model, "reason": self.reason, "detail": self.detail})
    }
}

/// A proposal to add one predicate to a model's `WHERE`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FilterProposal {
    pub id: String,
    /// The model's stable key (`table:p.d.stg`).
    pub model: String,
    /// The predicate, written against the model's own sources.
    pub predicate: String,
    /// One row per consumer: `node`, `label` (`unproven`) and `role` (`already_filters`).
    pub consumers: Vec<BTreeMap<String, String>>,
    /// Always false: proposals are advice until each consumer is verified.
    pub ready: bool,
}

impl FilterProposal {
    pub fn title(&self) -> String {
        format!("Push `{}` into {}", self.predicate, self.model)
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "kind": KIND,
            "title": self.title(),
            "cost_rationale": "Unknown: no cost data is available. Structurally, every consumer discards the rows this filter removes.",
            "cost_evidence": "none",
            "consumers": self.consumers,
            "ready": self.ready,
            "edits": [{"model": self.model, "action": "add_where", "predicate": self.predicate}],
        })
    }
}

/// Proposals and refusals, in the pipeline's dependency order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct FilterPushdownResult {
    pub proposals: Vec<FilterProposal>,
    pub refusals: Vec<Refusal>,
}

impl FilterPushdownResult {
    pub fn to_json(&self) -> Value {
        json!({
            "proposals": self.proposals.iter().map(FilterProposal::to_json).collect::<Vec<_>>(),
            "refusals": self.refusals.iter().map(Refusal::to_json).collect::<Vec<_>>(),
        })
    }
}

struct Refuse {
    reason: &'static str,
    detail: String,
}

fn refuse(reason: &'static str, detail: impl Into<String>) -> Refuse {
    Refuse {
        reason,
        detail: detail.into(),
    }
}

fn stable_key(key: &str) -> String {
    format!("table:{}", key.to_lowercase())
}

fn projection_column_name(item: &SelectItem) -> Option<String> {
    match item {
        SelectItem::Expr { expr, alias } => alias
            .as_ref()
            .map(|a| a.value.clone())
            .or_else(|| expr.implicit_name()),
        SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard { .. } => None,
    }
}

fn columns_match_query(declared: &[String], query: &Query) -> bool {
    if declared.is_empty() {
        return true;
    }
    let SetExpr::Select(select) = &query.body else {
        return false;
    };
    if select.projection.len() != declared.len() {
        return false;
    }
    declared.iter().zip(&select.projection).all(|(name, item)| {
        projection_column_name(item).is_some_and(|col| col.eq_ignore_ascii_case(name))
    })
}

fn parse_query(sql: &str) -> Option<Query> {
    match kumosql_sql::parse_statements(sql).ok()?.as_slice() {
        [Statement::Query(q)] => Some((**q).clone()),
        [Statement::CreateTable(ct)] if !ct.temporary => {
            let query = ct.query.as_deref()?;
            let declared: Vec<String> = ct.columns.iter().map(|c| c.name.value.clone()).collect();
            columns_match_query(&declared, query).then(|| query.clone())
        }
        [Statement::CreateView(cv)] => {
            let declared: Vec<String> = cv.columns.iter().map(|c| c.name.value.clone()).collect();
            columns_match_query(&declared, &cv.query).then(|| (*cv.query).clone())
        }
        _ => None,
    }
}

/// A copy of a predicate with column qualifiers removed and names lower-cased.
fn bare(expr: &Expr) -> Expr {
    let mut out = expr.clone();
    for_each_column_mut(&mut out, &mut |c| {
        let name = match c {
            Expr::Identifier(i) => i.value.to_lowercase(),
            Expr::CompoundIdentifier(p) => {
                p.last().map(|i| i.value.to_lowercase()).unwrap_or_default()
            }
            _ => return,
        };
        *c = Expr::Identifier(Ident::new(name));
    });
    out
}

/// The text a predicate is compared by: bare, then canonical when the canonicalizer reads it.
fn predicate_key(expr: &Expr) -> String {
    let b = bare(expr);
    match kumosql_prover::canonicalize_expr(&b) {
        Ok(c) => kumosql_sql::expr_to_sql(&c),
        Err(_) => kumosql_sql::expr_to_sql(&b),
    }
}

/// Whether a reader occurrence applying `conjuncts` also applies `node`.
fn implied(text: &str, node: &Expr, conjuncts: &[Expr]) -> bool {
    if conjuncts.iter().any(|c| predicate_key(c) == text) {
        return true;
    }
    let Some(have) = and_all(conjuncts.iter().map(bare).collect()) else {
        return false;
    };
    implies(&have, &bare(node), &PredicateFacts::default()).holds()
}

/// Whether a `WHERE` conjunct commutes with the rest of the select.
fn filters_safe_downstream(query: &Query, select: &Select) -> bool {
    if select.group_by.is_some()
        || select.having.is_some()
        || select.qualify.is_some()
        || select.distinct
        || query.limit.is_some()
    {
        return false;
    }
    !select.projection.iter().any(|item| match item {
        SelectItem::Expr { expr, .. } => has_aggregate(expr) || has_window(expr),
        _ => false,
    })
}

fn deterministic(expr: &Expr) -> bool {
    if expr_is_volatile(expr) {
        return false;
    }
    let scan = kumosql_prover::volatile::scan_expr(expr);
    if !scan.routines.is_empty() {
        return false; // a user-defined routine could be anything
    }
    !kumosql_sql::expr_any(expr, false, |e| matches!(e, Expr::Parameter(_)))
}

/// The filter conjuncts that apply to each read of `target` inside `query`.
fn occurrence_conjuncts(
    pipeline: &Pipeline,
    query: &Query,
    target: &str,
) -> Result<Vec<Vec<Expr>>, Refuse> {
    let mut cte_names: BTreeSet<String> = BTreeSet::new();
    struct Ctes<'a>(&'a mut BTreeSet<String>);
    impl Visitor for Ctes<'_> {
        fn visit_query(&mut self, q: &Query) {
            if let Some(w) = &q.with {
                for c in &w.ctes {
                    self.0.insert(c.name.value.to_lowercase());
                }
            }
        }
    }
    walk_query(query, &mut Ctes(&mut cte_names));
    let reads = |name: &ObjectName| -> bool {
        if one_part(name).is_some_and(|p| cte_names.contains(&p.to_lowercase())) {
            return false; // a WITH table, not the model
        }
        pipeline.resolve(&name.dotted()).as_deref() == Some(target)
    };
    let total = collect_refs(query)
        .iter()
        .filter(|(n, _, _)| reads(n))
        .count();
    let mut found = 0;
    let mut result = Vec::new();
    let res = kumosql_sql::visit_selects_cf(query, &mut |select| {
        let items: Vec<(bool, Option<JoinKind>, &TableFactor)> = select
            .from
            .iter()
            .flat_map(|t| {
                std::iter::once((true, None, &t.relation))
                    .chain(t.joins.iter().map(|j| (false, Some(j.kind), &j.relation)))
            })
            .collect();
        let single = items.len() == 1;
        let right_or_full = select.from.iter().any(|t| {
            t.joins
                .iter()
                .any(|j| matches!(j.kind, JoinKind::Right | JoinKind::Full))
        });
        for (_, kind, factor) in &items {
            let TableFactor::Table { name, .. } = factor else {
                continue;
            };
            if !reads(name) {
                continue;
            }
            found += 1;
            if right_or_full {
                return std::ops::ControlFlow::Break(refuse(
                    "unsupported_read",
                    "a consumer reads the model beside a right or full join",
                ));
            }
            if *kind == Some(JoinKind::Left) {
                return std::ops::ControlFlow::Break(refuse(
                    "unsupported_read",
                    "a consumer reads the model on the nullable side of an outer join",
                ));
            }
            let alias = factor_name(factor).unwrap_or_default();
            let mut kept = Vec::new();
            for conjunct in select
                .where_clause
                .as_ref()
                .map(conjuncts)
                .unwrap_or_default()
            {
                let columns = crate::ast_util::columns_of(&conjunct);
                if columns.is_empty() || has_subquery(&conjunct) || !deterministic(&conjunct) {
                    continue;
                }
                let own = columns.iter().all(|p| match p.as_slice() {
                    [t, _] => *t == alias,
                    [_] => single,
                    _ => false,
                });
                if own {
                    kept.push(conjunct);
                }
            }
            result.push(kept);
        }
        std::ops::ControlFlow::Continue(())
    });
    if let std::ops::ControlFlow::Break(e) = res {
        return Err(e);
    }
    if found != total {
        return Err(refuse(
            "unsupported_read",
            "a consumer reads the model in an unsupported position",
        ));
    }
    Ok(result)
}

/// A predicate on the model's output columns rewritten onto its source columns.
fn map_to_sources(
    pipeline: &Pipeline,
    key: &str,
    select: &Select,
    predicate: &Expr,
) -> Result<Expr, Refuse> {
    let mut explicit: BTreeMap<String, Vec<Option<Expr>>> = BTreeMap::new();
    let mut stars: Vec<Option<String>> = Vec::new();
    for item in &select.projection {
        match item {
            SelectItem::Expr { expr, alias } => {
                let is_column = matches!(expr, Expr::Identifier(_) | Expr::CompoundIdentifier(_));
                let name = alias.as_ref().map(|a| a.value.clone()).or_else(|| {
                    if is_column {
                        expr.implicit_name()
                    } else {
                        None
                    }
                });
                if let Some(n) = name {
                    explicit
                        .entry(n.to_lowercase())
                        .or_default()
                        .push(is_column.then(|| expr.clone()));
                }
            }
            SelectItem::Wildcard(o) => {
                if !o.except.is_empty() || !o.replace.is_empty() {
                    return Err(refuse(
                        "unmappable_filter",
                        "the model's star projection has EXCEPT or REPLACE",
                    ));
                }
                stars.push(None);
            }
            SelectItem::QualifiedWildcard { qualifier, options } => {
                if !options.except.is_empty() || !options.replace.is_empty() {
                    return Err(refuse(
                        "unmappable_filter",
                        "the model's star projection has EXCEPT or REPLACE",
                    ));
                }
                stars.push(Some(kumosql_sql::expr_to_sql(qualifier)));
            }
        }
    }
    let outputs: BTreeSet<String> = pipeline
        .output_columns(key)
        .iter()
        .map(|c| c.to_lowercase())
        .collect();
    let source_count: usize = select.from.iter().map(|t| 1 + t.joins.len()).sum();
    let mut out = predicate.clone();
    let mut problem: Option<Refuse> = None;
    for_each_column_mut(&mut out, &mut |c| {
        if problem.is_some() {
            return;
        }
        let name = match c {
            Expr::Identifier(i) => i.value.to_lowercase(),
            Expr::CompoundIdentifier(p) => {
                p.last().map(|i| i.value.to_lowercase()).unwrap_or_default()
            }
            _ => return,
        };
        if let Some(found) = explicit.get(&name) {
            match found.as_slice() {
                [Some(column)] => *c = column.clone(),
                _ => {
                    problem = Some(refuse(
                        "unmappable_filter",
                        format!("column {name} is computed or ambiguous in the model"),
                    ))
                }
            }
        } else if !stars.is_empty()
            && outputs.contains(&name)
            && (source_count == 1 || stars.iter().all(Option::is_some))
        {
            if stars.len() != 1 {
                problem = Some(refuse(
                    "unmappable_filter",
                    format!("column {name} may come from several star projections"),
                ));
                return;
            }
            *c = match &stars[0] {
                Some(q) => Expr::CompoundIdentifier(vec![Ident::new(q.clone()), Ident::new(name)]),
                None => Expr::Identifier(Ident::new(name)),
            };
        } else {
            problem = Some(refuse(
                "unmappable_filter",
                format!("column {name} is not traceable to the model's sources"),
            ));
        }
    });
    match problem {
        Some(p) => Err(p),
        None => Ok(out),
    }
}

fn unresolved_sqlx(model: &str) -> FilterPushdownResult {
    FilterPushdownResult {
        proposals: Vec::new(),
        refusals: vec![Refusal {
            model: model.to_owned(),
            reason: "graph_incomplete".into(),
            detail: "SQLX could not be resolved statically, so the consumer set is unknown".into(),
        }],
    }
}

/// Propose upstream filters for every model whose consumers all agree. Literal SQLX refs
/// resolve against the supplied models and sources. Unknown reads block all advice.
pub fn find_upstream_filter_proposals(
    pipeline: &Pipeline,
    observed_reads: &[ObservedRead],
) -> FilterPushdownResult {
    // In-memory lineage renders a full-refresh query before building the graph.
    // That query alone cannot establish the set of readers in other branches.
    // Check the source too, without replacing a caller's already prepared SQL.
    let resolver = resolver(pipeline.models.keys().chain(pipeline.sources.keys()));
    for (key, model) in &pipeline.models {
        if model.raw_text != model.sql
            && kumosql_sql::looks_like_sqlx(&model.raw_text)
            && Input::new(&model.raw_text)
                .and_then(|input| input.static_sql(&resolver, Some(&model.target)))
                .is_none()
        {
            return unresolved_sqlx(key);
        }
    }
    let mut prepared;
    let pipeline = if pipeline
        .models
        .values()
        .any(|m| kumosql_sql::looks_like_sqlx(&m.sql))
    {
        prepared = pipeline.clone();
        prepared.invalidate();
        for (key, model) in &mut prepared.models {
            if !kumosql_sql::looks_like_sqlx(&model.sql) {
                continue;
            }
            let Some(input) = Input::new(&model.sql) else {
                return unresolved_sqlx(key);
            };
            let Some(sql) = input.static_sql(&resolver, Some(&model.target)) else {
                return unresolved_sqlx(key);
            };
            if model.kind == ModelKind::Sql {
                if let Some(config) = input.config() {
                    model.kind =
                        ModelKind::parse(config.effective_type()).unwrap_or(ModelKind::Unknown);
                }
            }
            model.sql = sql;
        }
        &prepared
    } else {
        pipeline
    };
    let graph = build_query_graph(pipeline, observed_reads, &GraphOptions::default());
    let key_of: BTreeMap<String, String> = pipeline
        .models
        .keys()
        .map(|k| (k.to_lowercase(), k.clone()))
        .collect();
    let mut consumers_of: BTreeMap<String, BTreeSet<Option<String>>> = BTreeMap::new();
    for edge in &graph.edges {
        let Some(upstream) = key_of.get(&edge.upstream.to_lowercase()) else {
            continue;
        };
        let downstream = key_of.get(&edge.downstream.to_lowercase()).cloned();
        consumers_of
            .entry(upstream.clone())
            .or_default()
            .insert(downstream);
    }
    // The graph has no edge for a read without a destination table (a SELECT job), but it is a
    // reader all the same, and nothing is known about its filters.
    for read in observed_reads {
        if read
            .destination
            .as_deref()
            .is_some_and(|d| !d.trim().is_empty())
        {
            continue;
        }
        for reference in &read.referenced_tables {
            if let Some(upstream) = pipeline
                .resolve_observed(reference)
                .and_then(|key| key_of.get(&key.to_lowercase()))
            {
                consumers_of
                    .entry(upstream.clone())
                    .or_default()
                    .insert(None);
            }
        }
    }
    let diagnostics = pipeline.all_diagnostics();
    let unparsed: BTreeSet<String> = diagnostics
        .iter()
        .filter(|d| UNPARSED_CODES.contains(&d.code.as_str()))
        .map(|d| d.model.clone())
        .collect();
    let blind = diagnostics
        .iter()
        .any(|d| BLIND_CODES.contains(&d.code.as_str()));

    let mut result = FilterPushdownResult::default();
    for key in pipeline.topological_order() {
        let Some(consumers) = consumers_of.get(key) else {
            continue;
        };
        if consumers.is_empty() {
            continue;
        }
        match propose_for_model(pipeline, blind, &unparsed, key, consumers) {
            Ok(found) => result.proposals.extend(found),
            Err(r) => result.refusals.push(Refusal {
                model: key.clone(),
                reason: r.reason.to_string(),
                detail: r.detail,
            }),
        }
    }
    result
}

/// Propose upstream filters for `(name, sql)` models whose consumers all agree.
///
/// Builds an in-memory [`Pipeline`] via [`Pipeline::from_queries`] with no filesystem access and
/// delegates to [`find_upstream_filter_proposals`].
pub fn find_upstream_filter_proposals_sql(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    source_schema: Option<SourceSchema>,
    observed_reads: &[ObservedRead],
) -> FilterPushdownResult {
    let pipeline = Pipeline::from_queries(models, source_schema);
    find_upstream_filter_proposals(&pipeline, observed_reads)
}

/// Propose upstream filters across statements in a SQL script whose consumers all agree.
///
/// Builds an in-memory [`Pipeline`] via [`Pipeline::from_sql_with_schema`] with no filesystem
/// access and delegates to [`find_upstream_filter_proposals`].
pub fn find_upstream_filter_proposals_script(
    sql: &str,
    schema: Option<&SchemaFile>,
    observed_reads: &[ObservedRead],
) -> FilterPushdownResult {
    let body;
    let sql = if kumosql_sql::looks_like_sqlx(sql) {
        let Some(text) =
            Input::new(sql).and_then(|input| input.static_sql(&Default::default(), None))
        else {
            return unresolved_sqlx("script");
        };
        body = text;
        &body
    } else {
        sql
    };
    let pipeline = Pipeline::from_sql_with_schema(sql, schema);
    find_upstream_filter_proposals(&pipeline, observed_reads)
}

fn analysable(pipeline: &Pipeline, unparsed: &BTreeSet<String>, key: &str) -> Option<Query> {
    let model = pipeline.models.get(key)?;
    if unparsed.contains(key) || !model.masked_expressions.is_empty() || !model.is_query() {
        return None;
    }
    parse_query(&model.sql)
}

fn propose_for_model(
    pipeline: &Pipeline,
    blind: bool,
    unparsed: &BTreeSet<String>,
    key: &str,
    consumers: &BTreeSet<Option<String>>,
) -> Result<Vec<FilterProposal>, Refuse> {
    let model = &pipeline.models[key];
    if blind {
        return Err(refuse("graph_incomplete", "some model's reads are unknown"));
    }
    if consumers.contains(&None) {
        return Err(refuse(
            "unknown_consumer",
            "a reader outside the analysed models reads this model",
        ));
    }
    if !matches!(
        model.kind,
        ModelKind::Table | ModelKind::View | ModelKind::Sql
    ) {
        return Err(refuse(
            "unsupported_target",
            format!("a {} model is not a push target", model.kind.as_str()),
        ));
    }
    let Some(target) = analysable(pipeline, unparsed, key) else {
        return Err(refuse(
            "target_unparsed",
            "the model's own query could not be fully analysed",
        ));
    };
    let readers: Vec<String> = consumers.iter().flatten().cloned().collect();
    let mut per_reader: IndexMap<String, Vec<Vec<Expr>>> = IndexMap::new();
    for reader in &readers {
        let Some(query) = analysable(pipeline, unparsed, reader) else {
            return Err(refuse(
                "consumer_unparsed",
                format!("{reader} could not be fully analysed"),
            ));
        };
        let occurrences = occurrence_conjuncts(pipeline, &query, key)?;
        if occurrences.is_empty() {
            return Err(refuse(
                "consumer_unparsed",
                format!("{reader} declares this model but no read was found"),
            ));
        }
        per_reader.insert(reader.clone(), occurrences);
    }
    let mut candidates: IndexMap<String, Expr> = IndexMap::new();
    for occurrences in per_reader.values() {
        for conjuncts in occurrences {
            for c in conjuncts {
                candidates
                    .entry(predicate_key(c))
                    .or_insert_with(|| c.clone());
            }
        }
    }
    if candidates.is_empty() {
        return Err(refuse(
            "no_common_filter",
            "no consumer filters this model on its own columns",
        ));
    }
    let common: Vec<(String, Expr)> = candidates
        .into_iter()
        .filter(|(text, node)| {
            per_reader
                .values()
                .flatten()
                .all(|conjuncts| implied(text, node, conjuncts))
        })
        .collect();
    if common.is_empty() {
        return Err(refuse(
            "no_common_filter",
            "consumers have different or absent filters",
        ));
    }
    let SetExpr::Select(select) = &target.body else {
        return Err(refuse(
            "unsupported_target",
            "the model is not a single SELECT",
        ));
    };
    if !target.pipes.is_empty() {
        return Err(refuse(
            "unsupported_target",
            "the model is not a single SELECT",
        ));
    }
    if !filters_safe_downstream(&target, select) {
        return Err(refuse(
            "unsafe_target",
            "the model aggregates, deduplicates, windows or limits rows",
        ));
    }
    let existing: BTreeSet<String> = select
        .where_clause
        .as_ref()
        .map(|w| conjuncts(w).iter().map(predicate_key).collect())
        .unwrap_or_default();
    let consumer_rows: Vec<BTreeMap<String, String>> = readers
        .iter()
        .map(|r| {
            BTreeMap::from([
                ("node".to_string(), stable_key(r)),
                ("label".to_string(), "unproven".to_string()),
                ("role".to_string(), "already_filters".to_string()),
            ])
        })
        .collect();
    let identity = stable_key(key);
    let mut proposals = Vec::new();
    let mut skipped = Vec::new();
    let mut accepted: Vec<(String, Expr)> = Vec::new();
    for (text, node) in common {
        let equivalent = accepted.iter().any(|(t, prior)| {
            implied(&text, &node, std::slice::from_ref(prior))
                && implied(t, prior, std::slice::from_ref(&node))
        });
        if equivalent {
            continue;
        }
        accepted.push((text.clone(), node.clone()));
        let mapped = match map_to_sources(pipeline, key, select, &node) {
            Ok(m) => m,
            Err(r) => {
                skipped.push(if r.detail.is_empty() {
                    r.reason.to_string()
                } else {
                    r.detail
                });
                continue;
            }
        };
        if existing.contains(&predicate_key(&mapped)) {
            continue;
        }
        proposals.push(FilterProposal {
            id: format!("{KIND}:{identity}:{}", proposals.len() + 1),
            model: identity.clone(),
            predicate: kumosql_sql::expr_to_sql(&mapped),
            consumers: consumer_rows.clone(),
            ready: false,
        });
    }
    if proposals.is_empty() && !skipped.is_empty() {
        return Err(refuse("unmappable_filter", skipped.join("; ")));
    }
    Ok(proposals)
}
