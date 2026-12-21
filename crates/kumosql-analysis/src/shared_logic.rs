//! Proposals to extract logic repeated across models into one shared model.
//!
//! A proposal is a report only: nothing here edits a model. `ready` is true only when the
//! refactor was applied to every copy ([`refactor_sql`]) and each edited model was shown to
//! return the same rows (by identity of canonical text, by merging the shared SELECT back, or
//! by the prover), so every consumer reads exactly what it read before. Anything that cannot be
//! shown, and any proposal whose reader list is incomplete, stays `unknown` and not ready.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use kumosql_pipeline::{build_query_graph, GraphOptions, GraphResult, ObservedRead, Pipeline};
use kumosql_prover::{prove_equivalent, EquivalenceStatus, ProveOptions};
use kumosql_sql::ast::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::duplicates::{self, DuplicateGroup, NearDuplicateCluster};
use crate::sqlutil::{self, digest16, select_sites, SelectSite};

pub const UNKNOWN: &str = "unknown";
/// The alias the shared SELECT is read under.
pub const SHARED_ALIAS: &str = "_shared";
const UNRESOLVED_CONSUMERS: &str = "<unresolved readers>";
const READY_LABELS: [&str; 2] = ["proven", "unchanged"];

/// A model a proposal affects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Consumer {
    pub node: String,
    /// `edit_site` (holds a copy) or `downstream` (reads an edit site).
    pub role: String,
    pub label: String,
    /// Edit sites this consumer reads, directly or not.
    pub via: Vec<String>,
}

impl Consumer {
    pub fn to_json(&self) -> Value {
        let mut v = json!({"node": self.node, "label": self.label, "role": self.role});
        if !self.via.is_empty() {
            v["via"] = json!(self.via);
        }
        v
    }
}

/// One extraction proposal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedLogicProposal {
    pub id: String,
    pub title: String,
    /// `exact_duplicate` or the near-duplicate cluster kind.
    pub origin: String,
    pub shared_sql: String,
    /// `(model, location)` of every copy to replace.
    pub sites: Vec<(String, String)>,
    pub consumers: Vec<Consumer>,
    pub incomplete_reasons: Vec<String>,
    pub cost_rationale: String,
    pub observed_reads_included: bool,
    /// Per-site filters a copy still applies after the extraction.
    pub residual_filters: BTreeMap<(String, String), Vec<String>>,
    /// Fingerprint of the copy at each site, to find it again inside its model.
    pub site_fingerprints: BTreeMap<(String, String), String>,
    /// Verification label per model, filled by [`verify_proposal`]; empty means unverified.
    pub verification: BTreeMap<String, String>,
    pub unready_reasons: Vec<String>,
}

impl SharedLogicProposal {
    pub fn ready(&self) -> bool {
        !self.verification.is_empty() && self.unready_reasons.is_empty()
    }

    pub fn consumers_complete(&self) -> bool {
        self.incomplete_reasons.is_empty()
    }

    pub fn to_json(&self) -> Value {
        let consumers: Vec<Value> = self
            .consumers
            .iter()
            .map(|c| {
                let mut v = c.to_json();
                if let Some(label) = self.verification.get(&c.node) {
                    v["label"] = json!(label);
                }
                v
            })
            .collect();
        let mut data = json!({
            "id": self.id,
            "kind": "shared_logic",
            "title": self.title,
            "origin": self.origin,
            "cost_rationale": self.cost_rationale,
            "consumers": consumers,
            "consumers_complete": self.consumers_complete(),
            "incomplete_reasons": self.incomplete_reasons,
            "observed_reads_included": self.observed_reads_included,
            "shared_sql": self.shared_sql,
            "sites": self.sites.iter().map(|(m, l)| json!({"node": m, "location": l})).collect::<Vec<_>>(),
            "ready": self.ready(),
        });
        if !self.unready_reasons.is_empty() {
            data["not_ready_reasons"] = json!(self.unready_reasons);
        }
        if !self.residual_filters.is_empty() {
            data["residual_filters"] = json!(self
                .residual_filters
                .iter()
                .map(|((m, l), f)| json!({"node": m, "location": l, "filters": f}))
                .collect::<Vec<_>>());
        }
        data
    }
}

/// Options of [`propose_shared_logic`].
#[derive(Debug, Clone)]
pub struct SharedLogicOptions {
    pub min_nodes: usize,
    pub threshold: f64,
    pub verify: bool,
    /// At most this many proposals (largest first) are verified.
    pub verify_limit: usize,
}

impl Default for SharedLogicOptions {
    fn default() -> Self {
        SharedLogicOptions {
            min_nodes: 12,
            threshold: 0.7,
            verify: true,
            verify_limit: 200,
        }
    }
}

/// Propose extracting repeated SELECTs across `(name, sql)` pairs into shared models.
pub fn propose_shared_logic_sql(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    source_schema: Option<kumosql_pipeline::SourceSchema>,
    observed_reads: &[ObservedRead],
    options: &SharedLogicOptions,
) -> Vec<SharedLogicProposal> {
    let pipeline = Pipeline::from_queries(models, source_schema);
    propose_shared_logic(&pipeline, observed_reads, options)
}

/// Propose extracting repeated SELECTs, exact and near, into shared models.
pub fn propose_shared_logic(
    pipeline: &Pipeline,
    observed_reads: &[ObservedRead],
    options: &SharedLogicOptions,
) -> Vec<SharedLogicProposal> {
    let graph = build_query_graph(pipeline, observed_reads, &GraphOptions::default());
    let readers = reader_map(pipeline, &graph);
    let gaps = gap_reasons(pipeline, &graph);
    let observed = !observed_reads.is_empty();
    let masked: BTreeMap<String, Vec<String>> = pipeline
        .models
        .iter()
        .map(|(k, m)| (k.clone(), m.masked_expressions.clone()))
        .collect();
    let shared_sites = duplicates::precompute_sites(pipeline.parsed_queries(), options.min_nodes);
    let mut proposals: Vec<SharedLogicProposal> =
        duplicates::find_duplicates_with_sites(&shared_sites, options.min_nodes, &masked)
            .iter()
            .map(|g| from_group(g, &readers, &gaps, observed))
            .collect();
    for cluster in duplicates::find_near_duplicates_with_sites(
        &shared_sites,
        &duplicates::NearOptions {
            min_nodes: options.min_nodes,
            threshold: options.threshold,
            ..duplicates::NearOptions::default()
        },
    ) {
        if let Some(p) = from_cluster(&cluster, &readers, &gaps, observed) {
            proposals.push(p);
        }
    }
    if options.verify {
        proposals = proposals
            .into_iter()
            .enumerate()
            .map(|(i, p)| {
                if i < options.verify_limit {
                    verify_proposal(pipeline, &p)
                } else {
                    p
                }
            })
            .collect();
    }
    proposals
}

/// `{"proposals": [...]}`.
pub fn proposals_json(proposals: &[SharedLogicProposal]) -> Value {
    json!({"proposals": proposals.iter().map(SharedLogicProposal::to_json).collect::<Vec<_>>()})
}

// ------------------------------------------------------------- refactoring

fn find_copy<'a>(sites: &[SelectSite<'a>], location: &str, fingerprint: &str) -> Option<usize> {
    sites
        .iter()
        .position(|s| s.location == location && duplicates::fingerprint(s).0 == fingerprint)
}

fn parse_model_query(sql: &str) -> Option<Query> {
    match kumosql_sql::parse_statement(sql).ok()? {
        Statement::Query(q) => Some(*q),
        _ => None,
    }
}

fn parse_shared(sql: &str) -> Option<Query> {
    let q = kumosql_sql::parse_query(sql).ok()?;
    sqlutil::single_select(&q)?;
    Some(q)
}

fn item_names(select: &Select) -> Vec<String> {
    select
        .projection
        .iter()
        .map(|i| {
            if i.is_star() {
                "*".into()
            } else {
                i.output_name().unwrap_or_default()
            }
        })
        .collect()
}

/// `model_sql` with the copy at `site` replaced by a read of the shared SELECT.
///
/// The shared SELECT is inlined as a derived table (or, with `shared_model`, read from that
/// table). The copy keeps its own output columns and applies its residual filters. `None` when
/// the copy cannot be replaced safely (a star or unnamed projection, the copy is not found, or
/// the shared SELECT does not parse).
pub fn refactor_sql(
    proposal: &SharedLogicProposal,
    model_sql: &str,
    site: &(String, String),
    shared_model: Option<&str>,
) -> Option<String> {
    let fingerprint = proposal.site_fingerprints.get(site)?;
    if proposal.shared_sql.is_empty() {
        return None;
    }
    let mut tree = parse_model_query(model_sql)?;
    let shared = parse_shared(&proposal.shared_sql)?;
    let shared_select = sqlutil::single_select(&shared)?;
    let (index, names) = {
        let sites = select_sites(&tree);
        let index = find_copy(&sites, &site.1, fingerprint)?;
        (index, item_names(sites[index].select))
    };
    if names.is_empty() || names.iter().any(|n| n.is_empty() || n == "*") {
        return None;
    }
    let shared_columns: BTreeSet<String> = item_names(shared_select)
        .iter()
        .map(|n| n.to_lowercase())
        .collect();
    if !names
        .iter()
        .all(|n| shared_columns.contains(&n.to_lowercase()))
    {
        return None;
    }
    let relation = match shared_model {
        Some(table) => TableFactor::table(ObjectName::new([table]), Some(Ident::new(SHARED_ALIAS))),
        None => TableFactor::Derived {
            subquery: Box::new(shared),
            alias: Some(Ident::new(SHARED_ALIAS)),
            sample: None,
        },
    };
    let mut replacement = Select::new(
        names
            .iter()
            .map(|n| SelectItem::expr(Expr::ident(n), None))
            .collect(),
    );
    replacement.from = vec![TableWithJoins {
        relation,
        joins: Vec::new(),
    }];
    let mut conditions = Vec::new();
    for text in proposal.residual_filters.get(site).into_iter().flatten() {
        conditions.push(kumosql_sql::parse_expr(text).ok()?);
    }
    replacement.where_clause = sqlutil::and_all(conditions);
    if !replace_select(&mut tree, index, replacement) {
        return None;
    }
    Some(kumosql_sql::to_sql_compact(&Statement::Query(Box::new(
        tree,
    ))))
}

/// Replace the `index`-th select (in [`select_sites`] order) with `replacement`; a select that is
/// the body of a query takes that query's `ORDER BY` and `LIMIT` with it.
pub(crate) fn replace_select(query: &mut Query, index: usize, replacement: Select) -> bool {
    let mut walker = ReplaceWalker {
        target: index,
        seen: 0,
        replacement: Some(replacement),
    };
    walker.query(query);
    walker.replacement.is_none()
}

struct ReplaceWalker {
    target: usize,
    seen: usize,
    replacement: Option<Select>,
}

impl ReplaceWalker {
    fn done(&self) -> bool {
        self.replacement.is_none()
    }

    fn hit(&mut self) -> Option<Select> {
        let hit = self.seen == self.target;
        self.seen += 1;
        if hit {
            self.replacement.take()
        } else {
            None
        }
    }

    fn query(&mut self, q: &mut Query) {
        if self.done() {
            return;
        }
        if let Some(with) = &mut q.with {
            for cte in &mut with.ctes {
                self.query(&mut cte.query);
            }
        }
        if q.pipes.is_empty() && matches!(q.body, SetExpr::Select(_)) {
            if let Some(r) = self.hit() {
                q.body = SetExpr::Select(Box::new(r));
                q.order_by.clear();
                q.limit = None;
                return;
            }
            if let SetExpr::Select(s) = &mut q.body {
                self.select_children(s);
            }
        } else {
            self.set_expr(&mut q.body);
        }
        for pipe in &mut q.pipes {
            match pipe {
                PipeOperator::Where(e) => self.expr(e),
                PipeOperator::Join(j) => self.join(j),
                PipeOperator::SetOperation { queries, .. } => {
                    for q in queries {
                        self.query(q);
                    }
                }
                _ => {}
            }
        }
        for o in &mut q.order_by {
            self.expr(&mut o.expr);
        }
    }

    fn set_expr(&mut self, body: &mut SetExpr) {
        if self.done() {
            return;
        }
        match body {
            SetExpr::Select(_) => {
                if let Some(r) = self.hit() {
                    *body = SetExpr::Select(Box::new(r));
                    return;
                }
                if let SetExpr::Select(s) = body {
                    self.select_children(s);
                }
            }
            SetExpr::Query(q) => self.query(q),
            SetExpr::SetOperation { left, right, .. } => {
                for side in [left, right] {
                    match side.as_mut() {
                        SetExpr::Query(q) => self.query(q),
                        other => self.set_expr(other),
                    }
                }
            }
            SetExpr::From(items) => {
                for t in items {
                    self.twj(t);
                }
            }
        }
    }

    fn select_children(&mut self, s: &mut Select) {
        for item in &mut s.projection {
            match item {
                SelectItem::Expr { expr, .. } => self.expr(expr),
                SelectItem::Wildcard(o) | SelectItem::QualifiedWildcard { options: o, .. } => {
                    for r in &mut o.replace {
                        self.expr(&mut r.expr);
                    }
                }
            }
        }
        for t in &mut s.from {
            self.twj(t);
        }
        for e in [&mut s.where_clause, &mut s.having, &mut s.qualify]
            .into_iter()
            .flatten()
        {
            self.expr(e);
        }
        if let Some(GroupBy::Items(items)) = &mut s.group_by {
            for item in items {
                self.group_item(item);
            }
        }
    }

    fn group_item(&mut self, item: &mut GroupByItem) {
        match item {
            GroupByItem::Expr(e) => self.expr(e),
            GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
                for e in es {
                    self.expr(e);
                }
            }
            GroupByItem::GroupingSets(items) => {
                for i in items {
                    self.group_item(i);
                }
            }
            GroupByItem::Empty => {}
        }
    }

    fn twj(&mut self, t: &mut TableWithJoins) {
        self.factor(&mut t.relation);
        for j in &mut t.joins {
            self.join(j);
        }
    }

    fn join(&mut self, j: &mut Join) {
        self.factor(&mut j.relation);
        if let JoinConstraint::On(e) = &mut j.constraint {
            self.expr(e);
        }
    }

    fn factor(&mut self, f: &mut TableFactor) {
        if self.done() {
            return;
        }
        match f {
            TableFactor::Derived { subquery, .. } => self.query(subquery),
            TableFactor::NestedJoin { table, .. } => self.twj(table),
            TableFactor::Unnest { array, .. } => self.expr(array),
            TableFactor::Pivot { table, .. }
            | TableFactor::Unpivot { table, .. }
            | TableFactor::MatchRecognize { table, .. }
            | TableFactor::Align { table, .. } => self.factor(table),
            TableFactor::TableFunction { function, .. } => {
                for a in &mut function.args {
                    if let FunctionArg::Expr(e) = a {
                        self.expr(e);
                    }
                }
            }
            TableFactor::Table { .. } => {}
        }
    }

    fn expr(&mut self, e: &mut Expr) {
        if self.done() {
            return;
        }
        match e {
            Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) => self.query(q),
            Expr::InSubquery { expr, subquery, .. } => {
                self.expr(expr);
                self.query(subquery);
            }
            Expr::LikeQuantified {
                expr,
                patterns: LikePatterns::Subquery(q),
                ..
            } => {
                self.expr(expr);
                self.query(q);
            }
            other => {
                for child in sqlutil::children_mut(other) {
                    self.expr(child);
                }
            }
        }
    }
}

/// CTEs the copies read that their model defines outside them; a shared model could not see these.
fn outside_reads(
    proposal: &SharedLogicProposal,
    model_sql: &str,
    sites: &[(String, String)],
) -> Vec<String> {
    let Some(tree) = parse_model_query(model_sql) else {
        return Vec::new();
    };
    let all = select_sites(&tree);
    let mut names = BTreeSet::new();
    for site in sites {
        let Some(fp) = proposal.site_fingerprints.get(site) else {
            continue;
        };
        let Some(index) = find_copy(&all, &site.1, fp) else {
            continue;
        };
        let copy = &all[index];
        let unit = duplicates::Unit::of(copy);
        let own: BTreeSet<String> = copy
            .with
            .map(|w| w.ctes.iter().map(|c| c.name.value.to_lowercase()).collect())
            .unwrap_or_default();
        let mut q = unit.query();
        q.visit_tables_mut(&mut |factor, bound| {
            if bound {
                return;
            }
            if let TableFactor::Table { name, .. } = factor {
                let parts = name.parts();
                if parts.len() == 1 {
                    let n = parts[0].to_lowercase();
                    if copy.visible_ctes.contains(&n) && !own.contains(&n) {
                        names.insert(n);
                    }
                }
            }
        });
    }
    names.into_iter().collect()
}

fn select_fingerprint(q: &Query) -> Option<String> {
    select_sites(q)
        .first()
        .map(|s| duplicates::fingerprint(s).0)
}

/// Whether every copy is the shared SELECT itself and reads it back column for column.
fn identical_copies(
    proposal: &SharedLogicProposal,
    model_sql: &str,
    sites: &[(String, String)],
) -> bool {
    let (Some(tree), Some(shared)) = (
        parse_model_query(model_sql),
        parse_shared(&proposal.shared_sql),
    ) else {
        return false;
    };
    let Some(shared_select) = sqlutil::single_select(&shared) else {
        return false;
    };
    let shared_names: Vec<String> = item_names(shared_select)
        .iter()
        .map(|n| n.to_lowercase())
        .collect();
    let Some(shared_fp) = select_fingerprint(&shared) else {
        return false;
    };
    let all = select_sites(&tree);
    for site in sites {
        let Some(fp) = proposal.site_fingerprints.get(site) else {
            return false;
        };
        let Some(index) = find_copy(&all, &site.1, fp) else {
            return false;
        };
        if *fp != shared_fp {
            return false;
        }
        let names: Vec<String> = item_names(all[index].select)
            .iter()
            .map(|n| n.to_lowercase())
            .collect();
        let unique: BTreeSet<&String> = names.iter().collect();
        if names != shared_names
            || unique.len() != names.len()
            || names.iter().any(|n| n.is_empty() || n == "*")
        {
            return false;
        }
    }
    true
}

/// Whether reading the shared SELECT and filtering it is the copy itself, by view merging.
fn merges_back(
    proposal: &SharedLogicProposal,
    model_sql: &str,
    sites: &[(String, String)],
) -> bool {
    let (Some(tree), Some(shared)) = (
        parse_model_query(model_sql),
        parse_shared(&proposal.shared_sql),
    ) else {
        return false;
    };
    let Some(shared_select) = sqlutil::single_select(&shared) else {
        return false;
    };
    if shared_select.distinct
        || shared_select.group_by.is_some()
        || shared_select.having.is_some()
        || shared_select.qualify.is_some()
        || shared.limit.is_some()
    {
        return false;
    }
    let mut by_name: BTreeMap<String, Expr> = BTreeMap::new();
    for item in &shared_select.projection {
        let SelectItem::Expr { expr, .. } = item else {
            return false;
        };
        if sqlutil::has_aggregate(expr) || sqlutil::has_window(expr) {
            return false;
        }
        let name = item.output_name().unwrap_or_default().to_lowercase();
        if name.is_empty() || by_name.contains_key(&name) {
            return false;
        }
        by_name.insert(name, expr.clone());
    }
    let all = select_sites(&tree);
    for site in sites {
        let Some(fp) = proposal.site_fingerprints.get(site) else {
            return false;
        };
        let Some(index) = find_copy(&all, &site.1, fp) else {
            return false;
        };
        let copy = all[index].select;
        let names: Vec<String> = item_names(copy).iter().map(|n| n.to_lowercase()).collect();
        let unique: BTreeSet<&String> = names.iter().collect();
        if names.is_empty()
            || names.iter().any(|n| !by_name.contains_key(n))
            || unique.len() != names.len()
        {
            return false;
        }
        let mut merged = shared_select.clone();
        merged.projection = copy
            .projection
            .iter()
            .zip(names.iter())
            .map(|(item, name)| {
                let expr = by_name[name].clone();
                let written = item.output_name().unwrap_or_default();
                let plain = matches!(sqlutil::column_parts(&expr), Some(p) if p.last().is_some_and(|l| l.eq_ignore_ascii_case(name)));
                SelectItem::Expr {
                    expr,
                    alias: if plain { None } else { Some(Ident::new(written)) },
                }
            })
            .collect();
        let mut conditions: Vec<Expr> = merged.where_clause.take().into_iter().collect();
        for text in proposal.residual_filters.get(site).into_iter().flatten() {
            let Ok(mut condition) = kumosql_sql::parse_expr(text) else {
                return false;
            };
            let replaced =
                sqlutil::replace_columns(&mut condition, &mut |c: &Expr| -> Result<Expr, ()> {
                    match c {
                        Expr::Identifier(i) => {
                            by_name.get(&i.value.to_lowercase()).cloned().ok_or(())
                        }
                        _ => Err(()),
                    }
                });
            if replaced.is_err() {
                return false;
            }
            conditions.push(condition);
        }
        merged.where_clause = sqlutil::and_all(conditions);
        let merged_query = Query::from_select(merged);
        if select_fingerprint(&merged_query).as_deref() != Some(fp.as_str()) {
            return false;
        }
    }
    true
}

/// Why one shared table cannot stand in for the copies whatever their text, or `""`.
fn not_shareable(proposal: &SharedLogicProposal, pipeline: &Pipeline) -> String {
    let text = &proposal.shared_sql;
    if text.contains("__sqlx_") || text.contains("${") {
        return "the shared SELECT holds a Dataform expression that was not resolved".into();
    }
    let Ok(shared) = kumosql_sql::parse_query(text) else {
        return "the shared SELECT does not parse".into();
    };
    let found = kumosql_prover::volatile::scan_query(&shared);
    if let Some(call) = found.per_row.first().or(found.stable.first()) {
        return format!("the shared SELECT computes {call}, which each build evaluates again");
    }
    let nested = proposal.sites.iter().any(|(_, l)| {
        !(l.starts_with("query") || l.starts_with("cte:") || l.starts_with("subquery:"))
            || l == "subquery:<anonymous>"
    });
    let ctes: BTreeMap<String, Query> = shared
        .with
        .iter()
        .flat_map(|w| w.ctes.iter())
        .map(|c| (c.name.value.to_lowercase(), (*c.query).clone()))
        .collect();
    let sites = select_sites(&shared);
    for (index, site) in sites.iter().enumerate() {
        let mut scopes: Vec<&SelectSite<'_>> = vec![site];
        for a in site.ancestors.iter().rev() {
            if let Some(s) = sites.iter().find(|s| sqlutil::addr(s.select) == *a) {
                scopes.push(s);
            }
        }
        let declared: BTreeSet<String> = scopes
            .iter()
            .flat_map(|s| declared_names(s.select))
            .collect();
        for column in own_columns(sites[index].select) {
            let Some(parts) = sqlutil::column_parts(column) else {
                continue;
            };
            if parts.len() >= 2 {
                let qualifier = parts[0].to_lowercase();
                if !declared.contains(&qualifier)
                    && !scopes
                        .iter()
                        .any(|s| item_aliases(s.select).contains(&qualifier))
                {
                    let probably_column = scopes
                        .iter()
                        .any(|s| binding(&qualifier, s.select, &ctes, pipeline) == Binding::Bound);
                    if !probably_column {
                        return format!(
                            "the shared SELECT reads {} from the query around it",
                            kumosql_sql::expr_to_sql(column)
                        );
                    }
                }
                continue;
            }
            let name = parts[0].to_lowercase();
            let mut verdict = Binding::Free;
            for scope in &scopes {
                match binding(&name, scope.select, &ctes, pipeline) {
                    Binding::Bound => {
                        verdict = Binding::Bound;
                        break;
                    }
                    Binding::Unknown => {
                        verdict = Binding::Unknown;
                        break;
                    }
                    Binding::Free => {
                        if item_aliases(scope.select).contains(&name) {
                            verdict = Binding::Bound;
                            break;
                        }
                    }
                }
            }
            match verdict {
                Binding::Free => return format!("the shared SELECT reads {name} from the query around it"),
                Binding::Unknown if nested => {
                    return "a copy sits inside an expression and reads a column it does not qualify, which may belong to the query around it".into()
                }
                _ => {}
            }
        }
    }
    String::new()
}

#[derive(Debug, PartialEq, Eq)]
enum Binding {
    Bound,
    Free,
    Unknown,
}

fn declared_names(select: &Select) -> BTreeSet<String> {
    duplicates::source_names(&duplicates::Unit {
        select: select.clone(),
        with: None,
        order_by: Vec::new(),
        limit: None,
    })
    .into_iter()
    .filter(|n| !n.is_empty())
    .collect()
}

fn item_aliases(select: &Select) -> BTreeSet<String> {
    select
        .projection
        .iter()
        .filter_map(|i| match i {
            SelectItem::Expr { alias: Some(a), .. } => Some(a.value.to_lowercase()),
            _ => None,
        })
        .collect()
}

fn own_columns(select: &Select) -> Vec<&Expr> {
    let mut out = Vec::new();
    for item in &select.projection {
        if let SelectItem::Expr { expr, .. } = item {
            sqlutil::visit_columns(expr, &mut |c| out.push(c));
        }
    }
    for t in &select.from {
        for j in &t.joins {
            if let JoinConstraint::On(e) = &j.constraint {
                sqlutil::visit_columns(e, &mut |c| out.push(c));
            }
        }
    }
    for e in [&select.where_clause, &select.having, &select.qualify]
        .into_iter()
        .flatten()
    {
        sqlutil::visit_columns(e, &mut |c| out.push(c));
    }
    if let Some(GroupBy::Items(items)) = &select.group_by {
        for item in items {
            if let GroupByItem::Expr(e) = item {
                sqlutil::visit_columns(e, &mut |c| out.push(c));
            }
        }
    }
    out
}

/// Where an unqualified column comes from, looking at one select's sources.
fn binding(
    name: &str,
    scope: &Select,
    ctes: &BTreeMap<String, Query>,
    pipeline: &Pipeline,
) -> Binding {
    let mut unknown = false;
    let factors: Vec<&TableFactor> = scope
        .from
        .iter()
        .flat_map(|t| std::iter::once(&t.relation).chain(t.joins.iter().map(|j| &j.relation)))
        .collect();
    for factor in factors {
        let names: Option<Vec<String>> = match factor {
            TableFactor::Table { name: table, .. } => {
                let parts = table.parts();
                if parts.len() == 1 && ctes.contains_key(&parts[0].to_lowercase()) {
                    ctes[&parts[0].to_lowercase()].output_names()
                } else {
                    known_columns(pipeline, &parts.join("."))
                }
            }
            TableFactor::Derived { subquery, .. } => subquery.output_names(),
            TableFactor::Unnest { alias: Some(a), .. } => Some(vec![a.value.clone()]),
            _ => None,
        };
        match names {
            None => unknown = true,
            Some(n) if n.iter().any(|c| c.eq_ignore_ascii_case(name)) => return Binding::Bound,
            Some(_) => {}
        }
    }
    if unknown {
        Binding::Unknown
    } else {
        Binding::Free
    }
}

fn known_columns(pipeline: &Pipeline, written: &str) -> Option<Vec<String>> {
    let key = pipeline
        .resolve(written)
        .unwrap_or_else(|| written.to_string());
    if let Some((_, cols)) = pipeline
        .source_schema
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(&key))
    {
        return Some(cols.keys().cloned().collect());
    }
    let outs = pipeline.output_columns(&key);
    if outs.is_empty() || outs.iter().any(|o| o == "*") {
        None
    } else {
        Some(outs)
    }
}

/// One consumer's verification outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsumerResult {
    pub node: String,
    pub label: String,
    pub reason: String,
}

impl ConsumerResult {
    fn new(node: &str, label: &str, reason: impl Into<String>) -> Self {
        ConsumerResult {
            node: node.into(),
            label: label.into(),
            reason: reason.into(),
        }
    }
}

/// Verify one consumer: the prover must show its query unchanged.
pub fn verify_consumer(before: Option<&str>, after: Option<&str>, node: &str) -> ConsumerResult {
    let (Some(before), Some(after)) = (before, after) else {
        return ConsumerResult::new(
            node,
            UNKNOWN,
            "The consumer's before/after query is not available.",
        );
    };
    let options = ProveOptions::default();
    let result = prove_equivalent(before, after, &options);
    // `proven` is a ready label, so it needs a proof automatic use admits; a proof that only holds
    // on successful runs or under other premises is reported with them and is not ready
    let admission = kumosql_prover::admission::decide(
        &kumosql_prover::admission::assess(before, after, &result, &options),
        &kumosql_prover::admission::AdmissionPolicy::default(),
    );
    match result.status {
        EquivalenceStatus::Proven => {
            if admission.permitted {
                return ConsumerResult::new(node, "proven", result.reason);
            }
            let refused: Vec<String> = admission.reasons.iter().map(|r| r.detail.clone()).collect();
            ConsumerResult::new(
                node,
                "proven_with_assumptions",
                format!(
                    "{} (not admitted for automatic use: {})",
                    result.reason,
                    refused.join("; ")
                ),
            )
        }
        EquivalenceStatus::NotEquivalent => ConsumerResult::new(node, "changed", result.reason),
        EquivalenceStatus::Unknown => ConsumerResult::new(node, UNKNOWN, result.reason),
    }
}

/// The readiness gate: labels per consumer and the reasons a proposal is not ready.
pub fn assess_proposal(
    consumers: &[Consumer],
    consumers_complete: bool,
    results: &BTreeMap<String, ConsumerResult>,
) -> (Vec<(String, String)>, bool, Vec<String>) {
    let mut labels: Vec<(String, String)> = Vec::new();
    let mut reasons = Vec::new();
    let mut seen = BTreeSet::new();
    for consumer in consumers {
        if !seen.insert(consumer.node.clone()) {
            continue;
        }
        let (label, reason) = match results.get(&consumer.node) {
            None => (
                UNKNOWN.to_string(),
                "No verification result for this consumer.".to_string(),
            ),
            Some(r) => (r.label.clone(), r.reason.clone()),
        };
        if !READY_LABELS.contains(&label.as_str()) {
            reasons.push(if reason.is_empty() {
                format!("{}: {label}", consumer.node)
            } else {
                format!("{}: {label} ({reason})", consumer.node)
            });
        }
        labels.push((consumer.node.clone(), label));
    }
    if consumers.is_empty() {
        reasons.push("The proposal has no consumer list, so its effect is unknown.".into());
    } else if !consumers_complete {
        reasons.push("The consumer list is incomplete; some readers were not identified.".into());
    }
    if consumers.is_empty() || !consumers_complete {
        labels.push((UNRESOLVED_CONSUMERS.into(), UNKNOWN.into()));
    }
    let ready = !labels.is_empty()
        && labels
            .iter()
            .all(|(_, l)| READY_LABELS.contains(&l.as_str()));
    (labels, ready, reasons)
}

/// Apply the refactor to every copy and label each consumer by what can be shown.
pub fn verify_proposal(pipeline: &Pipeline, proposal: &SharedLogicProposal) -> SharedLogicProposal {
    let mut results: BTreeMap<String, ConsumerResult> = BTreeMap::new();
    let mut by_model: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for site in &proposal.sites {
        by_model
            .entry(site.0.clone())
            .or_default()
            .push(site.clone());
    }
    let blocked = not_shareable(proposal, pipeline);
    for (model_key, sites) in &by_model {
        if !blocked.is_empty() {
            results.insert(
                model_key.clone(),
                ConsumerResult::new(model_key, UNKNOWN, blocked.clone()),
            );
            continue;
        }
        let before = pipeline.models.get(model_key).map(|m| m.sql.clone());
        let Some(before) = before else {
            results.insert(
                model_key.clone(),
                ConsumerResult::new(model_key, UNKNOWN, "the model is not in the project"),
            );
            continue;
        };
        let outside = outside_reads(proposal, &before, sites);
        if !outside.is_empty() {
            results.insert(
                model_key.clone(),
                ConsumerResult::new(
                    model_key,
                    UNKNOWN,
                    format!(
                        "the copy reads {}, defined in the model outside the copy",
                        outside.join(", ")
                    ),
                ),
            );
            continue;
        }
        let mut after = Some(before.clone());
        for site in sites {
            after = after.and_then(|sql| refactor_sql(proposal, &sql, site, None));
        }
        if after.is_some()
            && proposal.origin == "exact_duplicate"
            && identical_copies(proposal, &before, sites)
        {
            results.insert(
                model_key.clone(),
                ConsumerResult::new(
                    model_key,
                    "proven",
                    "every copy is the shared SELECT itself once aliases and clause order are ignored",
                ),
            );
            continue;
        }
        if after.is_some() && merges_back(proposal, &before, sites) {
            results.insert(
                model_key.clone(),
                ConsumerResult::new(
                    model_key,
                    "proven",
                    "merging the shared SELECT back into each copy gives the copy itself",
                ),
            );
            continue;
        }
        results.insert(
            model_key.clone(),
            verify_consumer(Some(&before), after.as_deref(), model_key),
        );
    }
    for consumer in &proposal.consumers {
        if consumer.role != "downstream" {
            continue;
        }
        let proven = consumer.via.iter().all(|origin| {
            results
                .get(origin)
                .is_some_and(|r| READY_LABELS.contains(&r.label.as_str()))
        });
        results.insert(
            consumer.node.clone(),
            if proven {
                ConsumerResult::new(
                    &consumer.node,
                    "unchanged",
                    "every model it reads through returns the same rows",
                )
            } else {
                ConsumerResult::new(
                    &consumer.node,
                    UNKNOWN,
                    "an edited model it reads was not proven unchanged",
                )
            },
        );
    }
    let (labels, _, reasons) =
        assess_proposal(&proposal.consumers, proposal.consumers_complete(), &results);
    let mut out = proposal.clone();
    out.verification = labels.into_iter().collect();
    out.unready_reasons = reasons;
    out
}

// ----------------------------------------------------------------- internals

fn from_group(
    group: &DuplicateGroup,
    readers: &BTreeMap<String, BTreeSet<String>>,
    gaps: &[String],
    observed: bool,
) -> SharedLogicProposal {
    let sites: Vec<(String, String)> = group
        .occurrences
        .iter()
        .map(|o| (o.model.clone(), o.location.clone()))
        .collect();
    let models: BTreeSet<String> = sites.iter().map(|(m, _)| m.clone()).collect();
    SharedLogicProposal {
        id: format!("shared-{}", group.fingerprint),
        title: format!(
            "Extract a SELECT repeated in {} places into one shared model",
            sites.len()
        ),
        origin: "exact_duplicate".into(),
        shared_sql: group.sql.clone(),
        consumers: consumers(&models, readers),
        incomplete_reasons: gaps.to_vec(),
        cost_rationale: UNKNOWN.into(),
        observed_reads_included: observed,
        residual_filters: BTreeMap::new(),
        site_fingerprints: sites
            .iter()
            .map(|s| (s.clone(), group.fingerprint.clone()))
            .collect(),
        sites,
        verification: BTreeMap::new(),
        unready_reasons: Vec::new(),
    }
}

fn from_cluster(
    cluster: &NearDuplicateCluster,
    readers: &BTreeMap<String, BTreeSet<String>>,
    gaps: &[String],
    observed: bool,
) -> Option<SharedLogicProposal> {
    if matches!(cluster.kind.as_str(), "literal_parameters" | "mixed") {
        return None;
    }
    let shared_sql = cluster.shared_sql.clone()?;
    let sites: Vec<(String, String)> = cluster
        .variants
        .iter()
        .flat_map(|v| v.occurrences.iter().cloned())
        .collect();
    let models: BTreeSet<String> = sites.iter().map(|(m, _)| m.clone()).collect();
    let mut residual = BTreeMap::new();
    let mut fingerprints = BTreeMap::new();
    for v in &cluster.variants {
        for occ in &v.occurrences {
            if !v.residual_filters.is_empty() {
                residual.insert(occ.clone(), v.residual_filters.clone());
            }
            fingerprints.insert(occ.clone(), v.fingerprint.clone());
        }
    }
    let mut fps: Vec<String> = cluster
        .variants
        .iter()
        .map(|v| v.fingerprint.clone())
        .collect();
    fps.sort();
    Some(SharedLogicProposal {
        id: format!("shared-{}", digest16(&fps.join("|"))),
        title: format!(
            "Extract a near-identical SELECT repeated in {} places into one shared model",
            sites.len()
        ),
        origin: cluster.kind.clone(),
        shared_sql,
        consumers: consumers(&models, readers),
        incomplete_reasons: gaps.to_vec(),
        cost_rationale: UNKNOWN.into(),
        observed_reads_included: observed,
        residual_filters: residual,
        site_fingerprints: fingerprints,
        sites,
        verification: BTreeMap::new(),
        unready_reasons: Vec::new(),
    })
}

/// Direct readers per node, named by model key where the node is a model.
fn reader_map(pipeline: &Pipeline, graph: &GraphResult) -> BTreeMap<String, BTreeSet<String>> {
    let name_of: BTreeMap<String, String> = pipeline
        .models
        .keys()
        .map(|k| (k.to_lowercase(), k.clone()))
        .collect();
    let name = |id: &str| {
        name_of
            .get(&id.to_lowercase())
            .cloned()
            .unwrap_or_else(|| id.to_string())
    };
    let mut readers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for edge in &graph.edges {
        readers
            .entry(name(&edge.upstream))
            .or_default()
            .insert(name(&edge.downstream));
    }
    for (parent, children) in pipeline.downstream() {
        readers.entry(parent).or_default().extend(children);
    }
    readers
}

fn consumers(
    edit_models: &BTreeSet<String>,
    readers: &BTreeMap<String, BTreeSet<String>>,
) -> Vec<Consumer> {
    let mut via: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for start in edit_models {
        let mut seen: BTreeSet<String> = BTreeSet::from([start.clone()]);
        let mut queue: VecDeque<String> = VecDeque::from([start.clone()]);
        while let Some(current) = queue.pop_front() {
            for child in readers.get(&current).into_iter().flatten() {
                if seen.insert(child.clone()) {
                    queue.push_back(child.clone());
                    via.entry(child.clone()).or_default().insert(start.clone());
                }
            }
        }
    }
    let mut out: Vec<Consumer> = edit_models
        .iter()
        .map(|m| Consumer {
            node: m.clone(),
            role: "edit_site".into(),
            label: UNKNOWN.into(),
            via: Vec::new(),
        })
        .collect();
    for (node, origins) in via {
        if edit_models.contains(&node) {
            continue;
        }
        out.push(Consumer {
            node,
            role: "downstream".into(),
            label: UNKNOWN.into(),
            via: origins.into_iter().collect(),
        });
    }
    out
}

fn gap_reasons(pipeline: &Pipeline, graph: &GraphResult) -> Vec<String> {
    let mut reasons: Vec<String> = Vec::new();
    let mut push = |r: String| {
        if !reasons.contains(&r) {
            reasons.push(r);
        }
    };
    for diag in pipeline.all_diagnostics() {
        if diag.code == "parse_error" || diag.code == "no_query" {
            push(format!(
                "{} could not be parsed, so its reads are unknown",
                diag.model
            ));
        }
    }
    for (key, model) in &pipeline.models {
        if !model.is_query() && model.dependencies.is_empty() && !model.sql.trim().is_empty() {
            push(format!("{key} is not a query and declares no dependencies"));
        }
    }
    if graph.unresolved_observation_count > 0 {
        push(format!(
            "{} observed reads referenced tables the graph could not identify",
            graph.unresolved_observation_count
        ));
    }
    if graph.unattributed_observation_count > 0 {
        push(format!(
            "{} observed reads had no destination to attribute them to",
            graph.unattributed_observation_count
        ));
    }
    reasons
}
