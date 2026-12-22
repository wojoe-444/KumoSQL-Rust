//! Exact and near-duplicate SELECT logic across a pipeline.
//!
//! **Exact duplicates** ([`find_duplicates`]) are SELECT subtrees whose canonical text (the
//! prover's canonicalizer: aliases by position, CTEs inlined, operands ordered) is the same,
//! together with the bodies of the outside CTEs they read. Only maximal duplicates are reported:
//! a group is dropped when every copy sits inside one larger duplicate.
//!
//! **Near duplicates** ([`find_near_duplicates`]) are copies that drifted: one gained a filter,
//! another an extra column, a third a different constant.
//!
//! 1. every SELECT is taken one query level at a time (each nested query collapses to a token
//!    naming its fingerprint); levels of at least `min_nodes` nodes become a multiset of tree
//!    shingles (node labels plus parent/child and grandparent/parent/child label paths, with
//!    literal values kept as separate tokens so a changed constant costs little);
//! 2. candidate pairs come from MinHash signatures with locality-sensitive banding (or from all
//!    pairs, for small pipelines), and every candidate is confirmed with the exact multiset
//!    Jaccard similarity;
//! 3. confirmed pairs are clustered around centres, and each cluster is compared clause by clause
//!    against its centre;
//! 4. when the differences have a shape a shared model can absorb, the cluster carries a
//!    suggested shared SELECT (`literal_parameters`, `extra_filters`, `extra_columns`,
//!    `extra_columns_and_filters`). Anything else has its differences but no SQL, a `kind` naming
//!    what stands in the way (`conflicting_columns`, `distinct_rows`, `grouped_filters`,
//!    `unabsorbable_filters`, or `mixed` when other clauses differ) and a `reason` saying it.
//!
//! Suggestions are candidates, not proven rewrites: check them with the prover.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::OnceLock;

use kumosql_pipeline::Pipeline;
use kumosql_prover::{canonicalize_query, CanonOptions};
use kumosql_sql::ast::*;
use kumosql_sql::printer::expr_to_sql;
use rand::{Rng, SeedableRng};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::sqlutil::{self, digest16, select_sites, SelectSite, Vars};

// ------------------------------------------------------------------ results

/// One place a duplicated SELECT occurs.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DuplicateOccurrence {
    pub model: String,
    /// `query`, `cte:<name>`, `subquery:<alias>` or `nested:<kind>`.
    pub location: String,
}

/// SELECTs that are the same after normalization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateGroup {
    pub fingerprint: String,
    pub node_count: usize,
    pub sql: String,
    pub occurrences: Vec<DuplicateOccurrence>,
}

impl DuplicateGroup {
    pub fn to_json(&self) -> Value {
        json!({
            "fingerprint": self.fingerprint,
            "node_count": self.node_count,
            "sql": self.sql,
            "occurrences": self.occurrences.iter().map(|o| json!({"model": o.model, "location": o.location})).collect::<Vec<_>>(),
        })
    }
}

/// One clause-level difference between a variant and its cluster's representative.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClauseDifference {
    /// `columns`, `where`, `having`, `qualify`, `from`, `joins`, `group`, `distinct`, `order`, `limit`.
    pub clause: String,
    /// `added`, `removed` or `changed`.
    pub change: String,
    pub representative: Option<String>,
    pub variant: Option<String>,
}

/// A constant that differs between the variants of a `literal_parameters` cluster.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryParameter {
    pub name: String,
    pub r#type: String,
    /// The constant each variant uses, keyed by variant fingerprint.
    pub values: BTreeMap<String, String>,
}

/// One distinct SELECT (up to normalization) and everywhere it occurs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NearDuplicateVariant {
    pub fingerprint: String,
    pub sql: String,
    pub node_count: usize,
    /// `(model, location)`.
    pub occurrences: Vec<(String, String)>,
    /// Multiset Jaccard similarity to the representative.
    pub similarity: f64,
    pub differences: Vec<ClauseDifference>,
    /// Filters this variant applies on top of the shared model, if suggested.
    pub residual_filters: Vec<String>,
}

/// Variants clustered around a representative (listed first).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NearDuplicateCluster {
    /// The shape of the difference (see the module documentation).
    pub kind: String,
    /// Why no shared SELECT is suggested. Empty when one is. Names no SQL.
    #[serde(default)]
    pub reason: String,
    pub representative: NearDuplicateVariant,
    pub variants: Vec<NearDuplicateVariant>,
    pub shared_sql: Option<String>,
    pub parameters: Vec<QueryParameter>,
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

impl NearDuplicateCluster {
    pub fn min_similarity(&self) -> f64 {
        self.variants
            .iter()
            .map(|v| v.similarity)
            .fold(f64::INFINITY, f64::min)
    }

    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "kind": self.kind,
            "min_similarity": round3(self.min_similarity()),
            "variants": self.variants.iter().map(|v| {
                let mut row = json!({
                    "fingerprint": v.fingerprint,
                    "node_count": v.node_count,
                    "similarity": round3(v.similarity),
                    "occurrences": v.occurrences.iter().map(|(m, l)| format!("{m} ({l})")).collect::<Vec<_>>(),
                    "sql": v.sql,
                    "differences": v.differences.iter().map(|d| json!({
                        "clause": d.clause, "change": d.change,
                        "representative": d.representative, "variant": d.variant,
                    })).collect::<Vec<_>>(),
                });
                if !v.residual_filters.is_empty() {
                    row["residual_filters"] = json!(v.residual_filters);
                }
                row
            }).collect::<Vec<_>>(),
            "shared_sql": self.shared_sql,
            "parameters": self.parameters.iter().map(|p| json!({"name": p.name, "type": p.r#type, "values": p.values})).collect::<Vec<_>>(),
        });
        if !self.reason.is_empty() {
            out["reason"] = json!(self.reason);
        }
        out
    }
}

// ----------------------------------------------------------------- units

/// A SELECT with the `ORDER BY` / `LIMIT` of the query it is the body of (sqlglot keeps them on
/// the select).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Unit {
    pub select: Select,
    pub with: Option<With>,
    pub order_by: Vec<OrderByExpr>,
    pub limit: Option<Limit>,
}

impl Unit {
    pub(crate) fn of(site: &SelectSite<'_>) -> Unit {
        Unit {
            select: site.select.clone(),
            with: site.with.cloned(),
            order_by: site.query.map(|q| q.order_by.clone()).unwrap_or_default(),
            limit: site.query.and_then(|q| q.limit.clone()),
        }
    }

    pub(crate) fn query(&self) -> Query {
        Query {
            with: self.with.clone(),
            body: SetExpr::Select(Box::new(self.select.clone())),
            order_by: self.order_by.clone(),
            limit: self.limit.clone(),
            pipes: Vec::new(),
        }
    }

    /// The unit's expressions, mutably, in clause order.
    fn exprs_mut(&mut self) -> Vec<&mut Expr> {
        let mut out: Vec<&mut Expr> = Vec::new();
        let s = &mut self.select;
        for item in &mut s.projection {
            match item {
                SelectItem::Expr { expr, .. } => out.push(expr),
                SelectItem::QualifiedWildcard { qualifier, options } => {
                    out.push(qualifier);
                    for r in &mut options.replace {
                        out.push(&mut r.expr);
                    }
                }
                SelectItem::Wildcard(options) => {
                    for r in &mut options.replace {
                        out.push(&mut r.expr);
                    }
                }
            }
        }
        for t in &mut s.from {
            for j in &mut t.joins {
                if let JoinConstraint::On(e) = &mut j.constraint {
                    out.push(e);
                }
            }
        }
        if let Some(e) = &mut s.where_clause {
            out.push(e);
        }
        if let Some(GroupBy::Items(items)) = &mut s.group_by {
            for item in items {
                if let GroupByItem::Expr(e) = item {
                    out.push(e);
                }
            }
        }
        if let Some(e) = &mut s.having {
            out.push(e);
        }
        if let Some(e) = &mut s.qualify {
            out.push(e);
        }
        for o in &mut self.order_by {
            out.push(&mut o.expr);
        }
        if let Some(l) = &mut self.limit {
            out.push(&mut l.count);
            if let Some(o) = &mut l.offset {
                out.push(o);
            }
        }
        out
    }
}

/// Normalized text of a query: function names upper case, unquoted column names lower case.
pub(crate) fn plain(q: &Query) -> String {
    sqlutil::plain_query_sql(q)
}

fn canonical_text(q: &Query) -> Option<String> {
    canonicalize_query(q, &CanonOptions::default())
        .ok()
        .map(|c| c.text)
}

/// The outside CTE bodies a select reads, so the same text over two different CTEs is not one
/// logic.
fn scope_key(
    site: &SelectSite<'_>,
    unit_query: &Query,
    cte_plain_cache: &mut HashMap<usize, String>,
) -> String {
    if site.cte_bodies.is_empty() {
        return String::new();
    }
    let own: BTreeSet<String> = site
        .with
        .map(|w| w.ctes.iter().map(|c| c.name.value.to_lowercase()).collect())
        .unwrap_or_default();
    let mut names: BTreeSet<String> = BTreeSet::new();
    collect_single_part_tables(unit_query, &mut names);
    let mut out = String::new();
    for name in names {
        if own.contains(&name) {
            continue;
        }
        if let Some(body) = site.cte_bodies.get(&name) {
            let text = cte_plain_cache
                .entry(sqlutil::addr(*body))
                .or_insert_with(|| plain(body));
            out.push('|');
            out.push_str(&name);
            out.push('=');
            out.push_str(text);
        }
    }
    out
}

fn collect_single_part_tables(q: &Query, out: &mut BTreeSet<String>) {
    fn visit_query(q: &Query, scopes: &mut Vec<Vec<String>>, out: &mut BTreeSet<String>) {
        if let Some(with) = &q.with {
            let mut local = Vec::with_capacity(with.ctes.len());
            for cte in &with.ctes {
                if with.recursive {
                    local.push(cte.name.value.to_lowercase());
                }
                scopes.push(local.clone());
                visit_query(&cte.query, scopes, out);
                scopes.pop();
                if !with.recursive {
                    local.push(cte.name.value.to_lowercase());
                }
            }
            scopes.push(local);
            visit_set_expr(&q.body, scopes, out);
            for o in &q.order_by {
                visit_expr(&o.expr, scopes, out);
            }
            scopes.pop();
        } else {
            visit_set_expr(&q.body, scopes, out);
            for o in &q.order_by {
                visit_expr(&o.expr, scopes, out);
            }
        }
    }
    fn visit_set_expr(b: &SetExpr, scopes: &mut Vec<Vec<String>>, out: &mut BTreeSet<String>) {
        match b {
            SetExpr::Select(s) => {
                for item in &s.projection {
                    match item {
                        SelectItem::Expr { expr, .. } => visit_expr(expr, scopes, out),
                        SelectItem::Wildcard(o)
                        | SelectItem::QualifiedWildcard { options: o, .. } => {
                            for r in &o.replace {
                                visit_expr(&r.expr, scopes, out);
                            }
                        }
                    }
                }
                for t in &s.from {
                    visit_twj(t, scopes, out);
                }
                for e in s
                    .where_clause
                    .iter()
                    .chain(s.having.iter())
                    .chain(s.qualify.iter())
                {
                    visit_expr(e, scopes, out);
                }
                if let Some(GroupBy::Items(items)) = &s.group_by {
                    for item in items {
                        if let GroupByItem::Expr(e) = item {
                            visit_expr(e, scopes, out);
                        }
                    }
                }
            }
            SetExpr::Query(q) => visit_query(q, scopes, out),
            SetExpr::SetOperation { left, right, .. } => {
                visit_set_expr(left, scopes, out);
                visit_set_expr(right, scopes, out);
            }
            SetExpr::From(from) => {
                for t in from {
                    visit_twj(t, scopes, out);
                }
            }
        }
    }
    fn visit_twj(t: &TableWithJoins, scopes: &mut Vec<Vec<String>>, out: &mut BTreeSet<String>) {
        visit_factor(&t.relation, scopes, out);
        for j in &t.joins {
            visit_factor(&j.relation, scopes, out);
            if let JoinConstraint::On(e) = &j.constraint {
                visit_expr(e, scopes, out);
            }
        }
    }
    fn is_bound(name: &str, scopes: &[Vec<String>]) -> bool {
        scopes.iter().any(|s| s.iter().any(|c| c == name))
    }
    fn visit_factor(f: &TableFactor, scopes: &mut Vec<Vec<String>>, out: &mut BTreeSet<String>) {
        match f {
            TableFactor::Table { name, .. } => {
                let parts = name.parts();
                if parts.len() == 1 {
                    let lower = parts[0].to_lowercase();
                    if !is_bound(&lower, scopes) {
                        out.insert(lower);
                    }
                }
            }
            TableFactor::Derived { subquery, .. } => visit_query(subquery, scopes, out),
            TableFactor::NestedJoin { table, .. } => visit_twj(table, scopes, out),
            TableFactor::Pivot { table, .. }
            | TableFactor::Unpivot { table, .. }
            | TableFactor::MatchRecognize { table, .. }
            | TableFactor::Align { table, .. } => visit_factor(table, scopes, out),
            TableFactor::Unnest { array, .. } => visit_expr(array, scopes, out),
            TableFactor::TableFunction { function, .. } => {
                for a in &function.args {
                    if let FunctionArg::Expr(e) = a {
                        visit_expr(e, scopes, out);
                    }
                }
            }
        }
    }
    fn visit_expr(e: &Expr, scopes: &mut Vec<Vec<String>>, out: &mut BTreeSet<String>) {
        match e {
            Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) => {
                visit_query(q, scopes, out);
            }
            Expr::InSubquery { expr, subquery, .. } => {
                visit_expr(expr, scopes, out);
                visit_query(subquery, scopes, out);
            }
            Expr::LikeQuantified {
                expr,
                patterns: LikePatterns::Subquery(q),
                ..
            } => {
                visit_expr(expr, scopes, out);
                visit_query(q, scopes, out);
            }
            other => {
                for child in sqlutil::children(other) {
                    visit_expr(child, scopes, out);
                }
            }
        }
    }
    let mut scopes = Vec::new();
    visit_query(q, &mut scopes, out);
}

/// `(fingerprint, own text, scope key)` of a select site, reusing per-run caches.
fn fingerprint_with_caches(
    site: &SelectSite<'_>,
    cte_plain_cache: &mut HashMap<usize, String>,
    text_cache: &mut HashMap<String, (String, Option<String>)>,
) -> (String, String, String) {
    let unit = Unit::of(site);
    let q = unit.query();
    let compact = kumosql_sql::printer::query_to_sql_compact(&q);
    let scope = scope_key(site, &q, cte_plain_cache);
    let (text, canon_opt) = if let Some(cached) = text_cache.get(&compact) {
        (cached.0.as_str(), cached.1.as_deref())
    } else {
        let c = canonical_text(&q);
        let mut owned_q = q;
        kumosql_sql::ast::walk_query_exprs_mut(&mut owned_q, &mut |x| match x {
            Expr::Identifier(i) if !i.quoted => i.value = i.value.to_lowercase(),
            Expr::CompoundIdentifier(parts) => {
                for p in parts.iter_mut().filter(|p| !p.quoted) {
                    p.value = p.value.to_lowercase();
                }
            }
            Expr::FieldAccess { field, .. } if !field.quoted => {
                field.value = field.value.to_lowercase();
            }
            Expr::Function(f) => {
                for part in &mut f.name.0 {
                    if !part.quoted {
                        part.value = part.value.to_ascii_uppercase();
                    }
                }
            }
            _ => {}
        });
        let t = kumosql_sql::printer::query_to_sql_compact(&owned_q);
        let entry = text_cache.entry(compact).or_insert((t, c));
        (entry.0.as_str(), entry.1.as_deref())
    };
    let canonical = if scope.is_empty() {
        digest16(canon_opt.unwrap_or(text))
    } else {
        let base = canon_opt.unwrap_or(text);
        let mut buf = String::with_capacity(base.len() + scope.len());
        buf.push_str(base);
        buf.push_str(&scope);
        digest16(&buf)
    };
    (canonical, text.to_string(), scope)
}

/// `(fingerprint, own text)` of a select site.
pub(crate) fn fingerprint(site: &SelectSite<'_>) -> (String, String) {
    let mut cte_plain_cache = HashMap::new();
    let mut text_cache = HashMap::new();
    let (fp, text, _) = fingerprint_with_caches(site, &mut cte_plain_cache, &mut text_cache);
    (fp, text)
}

pub(crate) fn query_fingerprint_cached(
    q: &Query,
    text_cache: &HashMap<String, (String, Option<String>)>,
    local_fp_cache: &mut HashMap<String, String>,
) -> String {
    let compact = kumosql_sql::printer::query_to_sql_compact(q);
    if let Some(fp) = local_fp_cache.get(&compact) {
        return fp.clone();
    }
    let fp = if let Some((text, canon_opt)) = text_cache.get(&compact) {
        digest16(canon_opt.as_deref().unwrap_or(text))
    } else {
        digest16(&canonical_text(q).unwrap_or_else(|| plain(q)))
    };
    local_fp_cache.insert(compact, fp.clone());
    fp
}

pub(crate) fn query_fingerprint(q: &Query) -> String {
    digest16(&canonical_text(q).unwrap_or_else(|| plain(q)))
}

/// Nodes of a select, as sqlglot counts its tree (the `WITH` it carries included).
pub(crate) fn site_nodes(site: &SelectSite<'_>) -> usize {
    let mut n = sqlutil::select_node_count(site.select);
    if let Some(with) = site.with {
        for cte in &with.ctes {
            n += 2 + sqlutil::query_nodes(&cte.query);
        }
    }
    if let Some(q) = site.query {
        n += q
            .order_by
            .iter()
            .map(|o| 2 + sqlutil::query_expr_nodes(&o.expr))
            .sum::<usize>();
        if let Some(l) = &q.limit {
            n += 1 + sqlutil::query_expr_nodes(&l.count);
        }
    }
    n
}

fn token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"__sqlx_token_(\d+)__").expect("valid regex"))
}

/// The Dataform expressions behind the loader's placeholders in a select's text.
fn masked_suffix(text: &str, masked: &[String]) -> String {
    token_re()
        .captures_iter(text)
        .map(|c| {
            let n: usize = c[1].parse().unwrap_or(usize::MAX);
            masked
                .get(n)
                .cloned()
                .unwrap_or_else(|| format!("?{}", &c[1]))
        })
        .collect::<Vec<_>>()
        .join("|")
}

/// A select site of one model with its size, fingerprint, own text and scope key.
pub(crate) struct Fingerprinted<'a> {
    pub site: SelectSite<'a>,
    pub size: usize,
    pub fingerprint: String,
    pub sql: String,
    pub scope_key: String,
}

/// The sites of one model at least `min_nodes` large, fingerprinted. A select whose fingerprint
/// equals that of a select nested in it (a thin wrapper the canonicalizer merges into what it
/// wraps) is left out: the nested select holds the logic.
pub(crate) fn fingerprinted_sites(query: &Query, min_nodes: usize) -> Vec<Fingerprinted<'_>> {
    let mut found: Vec<Fingerprinted<'_>> = Vec::new();
    let mut cte_plain_cache = HashMap::new();
    let mut text_cache = HashMap::new();
    for site in select_sites(query) {
        let size = site_nodes(&site);
        if size < min_nodes {
            continue;
        }
        let (fingerprint, sql, scope_key) =
            fingerprint_with_caches(&site, &mut cte_plain_cache, &mut text_cache);
        found.push(Fingerprinted {
            site,
            size,
            fingerprint,
            sql,
            scope_key,
        });
    }
    remove_wrappers(&mut found);
    found
}

fn remove_wrappers(found: &mut Vec<Fingerprinted<'_>>) {
    if found.len() < 2 {
        return;
    }
    let fp_of: HashMap<usize, &str> = found
        .iter()
        .map(|f| (sqlutil::addr(f.site.select), f.fingerprint.as_str()))
        .collect();
    let mut wrappers: BTreeSet<usize> = BTreeSet::new();
    for inner in found.iter() {
        for &anc in &inner.site.ancestors {
            if fp_of.get(&anc).copied() == Some(inner.fingerprint.as_str()) {
                wrappers.insert(anc);
            }
        }
    }
    if !wrappers.is_empty() {
        found.retain(|f| !wrappers.contains(&sqlutil::addr(f.site.select)));
    }
}

/// Precomputed fingerprinted SELECT sites across a pipeline, reusable between exact and
/// near-duplicate passes so `canonicalize_query` only runs once per distinct SELECT shape.
pub(crate) struct PrecomputedSites<'a> {
    pub(crate) by_model: Vec<(&'a String, Vec<Fingerprinted<'a>>)>,
    pub(crate) text_cache: HashMap<String, (String, Option<String>)>,
}

/// Collect fingerprinted SELECT sites (at least `min_nodes` large) for a single query, reusing
/// caller-owned caches. Call [`filtered_unwrapped`] on the result to drop thin wrappers.
pub(crate) fn collect_query_sites<'a>(
    query: &'a Query,
    min_nodes: usize,
    cte_plain_cache: &mut HashMap<usize, String>,
    text_cache: &mut HashMap<String, (String, Option<String>)>,
) -> Vec<Fingerprinted<'a>> {
    let mut found = Vec::new();
    for site in select_sites(query) {
        let size = site_nodes(&site);
        if size < min_nodes {
            continue;
        }
        let (fingerprint, sql, scope_key) =
            fingerprint_with_caches(&site, cte_plain_cache, text_cache);
        found.push(Fingerprinted {
            site,
            size,
            fingerprint,
            sql,
            scope_key,
        });
    }
    found
}

pub(crate) fn precompute_sites<'a>(
    parsed: &'a BTreeMap<String, Query>,
    min_nodes: usize,
) -> PrecomputedSites<'a> {
    let entries: Vec<(&'a String, &'a Query)> = parsed.iter().collect();
    let results = kumosql_core::parallel::par_map_balanced(&entries, 16, |(_, query)| {
        let mut cte_plain_cache: HashMap<usize, String> = HashMap::new();
        let mut local_text_cache: HashMap<String, (String, Option<String>)> = HashMap::new();
        let found = collect_query_sites(
            query,
            min_nodes,
            &mut cte_plain_cache,
            &mut local_text_cache,
        );
        (found, local_text_cache)
    });
    let mut text_cache: HashMap<String, (String, Option<String>)> = HashMap::new();
    let mut by_model = Vec::with_capacity(entries.len());
    for ((key, _), (found, local_text_cache)) in entries.into_iter().zip(results) {
        for (k, v) in local_text_cache {
            text_cache.entry(k).or_insert(v);
        }
        by_model.push((key, found));
    }
    PrecomputedSites {
        by_model,
        text_cache,
    }
}

pub(crate) fn filtered_unwrapped<'a>(
    sites: &'a [Fingerprinted<'a>],
    min_nodes: usize,
) -> Vec<&'a Fingerprinted<'a>> {
    let mut active: Vec<&'a Fingerprinted<'a>> =
        sites.iter().filter(|f| f.size >= min_nodes).collect();
    if active.len() < 2 {
        return active;
    }
    let fp_of: HashMap<usize, &str> = active
        .iter()
        .map(|f| (sqlutil::addr(f.site.select), f.fingerprint.as_str()))
        .collect();
    let mut wrappers: BTreeSet<usize> = BTreeSet::new();
    for inner in &active {
        for &anc in &inner.site.ancestors {
            if fp_of.get(&anc).copied() == Some(inner.fingerprint.as_str()) {
                wrappers.insert(anc);
            }
        }
    }
    if !wrappers.is_empty() {
        active.retain(|f| !wrappers.contains(&sqlutil::addr(f.site.select)));
    }
    active
}

// --------------------------------------------------------------- exact

/// Exact duplicate selects of parsed queries (model key -> query). `masked` gives each model's
/// masked Dataform expressions (placeholders `__sqlx_token_N__`).
pub fn find_duplicates(
    parsed: &BTreeMap<String, Query>,
    min_nodes: usize,
    masked: &BTreeMap<String, Vec<String>>,
) -> Vec<DuplicateGroup> {
    let pre = precompute_sites(parsed, min_nodes);
    find_duplicates_with_sites(&pre, min_nodes, masked)
}

pub(crate) fn find_duplicates_with_sites(
    pre: &PrecomputedSites<'_>,
    min_nodes: usize,
    masked: &BTreeMap<String, Vec<String>>,
) -> Vec<DuplicateGroup> {
    let mut groups: BTreeMap<String, Vec<(String, String, usize, &Vec<usize>)>> = BTreeMap::new();
    let mut sql_of: HashMap<String, String> = HashMap::new();
    let mut size_of: HashMap<String, usize> = HashMap::new();
    let mut fingerprint_of: HashMap<usize, String> = HashMap::new();
    for (key, raw_sites) in &pre.by_model {
        let model_masked = masked.get(*key).map(Vec::as_slice).unwrap_or(&[]);
        for f in filtered_unwrapped(raw_sites, min_nodes) {
            let fp = if model_masked.is_empty() {
                f.fingerprint.clone()
            } else {
                let suffix = masked_suffix(&f.sql, model_masked);
                if suffix.is_empty() {
                    f.fingerprint.clone()
                } else {
                    digest16(&format!("{}|{suffix}", f.fingerprint))
                }
            };
            let address = sqlutil::addr(f.site.select);
            groups.entry(fp.clone()).or_default().push((
                (*key).clone(),
                f.site.location.clone(),
                address,
                &f.site.ancestors,
            ));
            sql_of.insert(fp.clone(), f.sql.clone());
            size_of.insert(fp.clone(), f.size);
            fingerprint_of.insert(address, fp);
        }
    }
    let duplicated: BTreeSet<&String> = groups
        .iter()
        .filter(|(_, m)| m.len() > 1)
        .map(|(fp, _)| fp)
        .collect();
    let mut result = Vec::new();
    for fp in &duplicated {
        let members = &groups[*fp];
        let enclosing: Vec<BTreeSet<&String>> = members
            .iter()
            .map(|(_, _, _, ancestors)| {
                ancestors
                    .iter()
                    .filter_map(|a| fingerprint_of.get(a))
                    .filter(|f| duplicated.contains(f))
                    .collect()
            })
            .collect();
        let mut common = enclosing[0].clone();
        for e in &enclosing[1..] {
            common = common.intersection(e).cloned().collect();
        }
        if !common.is_empty() {
            continue;
        }
        result.push(DuplicateGroup {
            fingerprint: (*fp).clone(),
            node_count: size_of[*fp],
            sql: sql_of[*fp].clone(),
            occurrences: members
                .iter()
                .map(|(m, l, _, _)| DuplicateOccurrence {
                    model: m.clone(),
                    location: l.clone(),
                })
                .collect(),
        });
    }
    result.sort_by(|a, b| {
        b.node_count
            .cmp(&a.node_count)
            .then(a.fingerprint.cmp(&b.fingerprint))
    });
    result
}

/// Exact duplicate selects of a pipeline's parsed models.
pub fn duplicate_selects(pipeline: &Pipeline, min_nodes: usize) -> Vec<DuplicateGroup> {
    let masked: BTreeMap<String, Vec<String>> = pipeline
        .models
        .iter()
        .map(|(k, m)| (k.clone(), m.masked_expressions.clone()))
        .collect();
    find_duplicates(pipeline.parsed_queries(), min_nodes, &masked)
}

/// Near-duplicate selects of a pipeline's parsed models.
pub fn near_duplicate_selects(
    pipeline: &Pipeline,
    min_nodes: usize,
    threshold: f64,
) -> Vec<NearDuplicateCluster> {
    find_near_duplicates(
        pipeline.parsed_queries(),
        &NearOptions {
            min_nodes,
            threshold,
            ..NearOptions::default()
        },
    )
}

/// Exact duplicate selects across `(name, sql)` pairs without constructing a [`Pipeline`].
pub fn duplicate_selects_sql(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    min_nodes: usize,
) -> Vec<DuplicateGroup> {
    let pipeline = Pipeline::from_queries(models, None);
    duplicate_selects(&pipeline, min_nodes)
}

/// Near-duplicate selects across `(name, sql)` pairs without constructing a [`Pipeline`].
pub fn near_duplicate_selects_sql(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    min_nodes: usize,
    threshold: f64,
) -> Vec<NearDuplicateCluster> {
    let pipeline = Pipeline::from_queries(models, None);
    near_duplicate_selects(&pipeline, min_nodes, threshold)
}

// --------------------------------------------------------------- near

/// Options of [`find_near_duplicates`].
#[derive(Debug, Clone)]
pub struct NearOptions {
    pub min_nodes: usize,
    pub threshold: f64,
    pub num_perm: usize,
    pub bands: usize,
    /// With at most this many distinct selects every pair is compared exactly.
    pub exhaustive_limit: usize,
    pub seed: u64,
}

impl Default for NearOptions {
    fn default() -> Self {
        NearOptions {
            min_nodes: 12,
            threshold: 0.7,
            num_perm: 64,
            bands: 16,
            exhaustive_limit: 200,
            seed: 1,
        }
    }
}

struct Variant {
    fingerprint: String,
    sql: String,
    node_count: usize,
    unit: Unit,
    canonical_layer: Unit,
    selects: Vec<(String, usize, BTreeSet<usize>)>,
    occurrences: Vec<(String, String)>,
    shingles: Vec<u32>,
    sources: (BTreeSet<String>, String),
}

pub(crate) struct ShingleInterner {
    base_id: HashMap<String, u32>,
    pair_id: HashMap<(u32, usize), u32>,
    entries: Vec<(u32, usize)>,
    labels: Vec<String>,
}

impl ShingleInterner {
    pub(crate) fn new() -> Self {
        ShingleInterner {
            base_id: HashMap::new(),
            pair_id: HashMap::new(),
            entries: Vec::new(),
            labels: Vec::new(),
        }
    }

    pub(crate) fn base(&mut self, label: &str) -> u32 {
        if let Some(&id) = self.base_id.get(label) {
            return id;
        }
        let id = self.labels.len() as u32;
        let owned = label.to_string();
        self.labels.push(owned.clone());
        self.base_id.insert(owned, id);
        id
    }

    pub(crate) fn intern_pair(&mut self, base: u32, occ: usize) -> u32 {
        let key = (base, occ);
        if let Some(&id) = self.pair_id.get(&key) {
            return id;
        }
        let id = self.entries.len() as u32;
        self.entries.push(key);
        self.pair_id.insert(key, id);
        id
    }

    /// Deterministically intern a shingle multiset and return its sorted ID vector.
    pub(crate) fn intern_sorted(&mut self, raw_shingles: HashMap<String, usize>) -> Vec<u32> {
        let mut items: Vec<(String, usize)> = raw_shingles.into_iter().collect();
        items.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let mut shingle_ids = Vec::new();
        for (k, n) in items {
            let base = self.base(&k);
            for i in 0..n {
                shingle_ids.push(self.intern_pair(base, i));
            }
        }
        shingle_ids.sort_unstable();
        shingle_ids
    }
}

/// Pre-interned near-duplicate representation of one SELECT site, safe to compute in parallel
/// before sequentially interning shingles into a shared [`ShingleInterner`].
pub(crate) struct RawNearVariant {
    pub(crate) raw_shingles: HashMap<String, usize>,
    pub(crate) sources: (BTreeSet<String>, String),
    pub(crate) layer_key: String,
}

/// Build a [`RawNearVariant`] from a fingerprinted site, reusing `text_cache` for nested
/// subquery fingerprints. Returns `None` if the flattened query layer has fewer than `min_nodes`.
pub(crate) fn build_raw_near_variant(
    f: &Fingerprinted<'_>,
    text_cache: &HashMap<String, (String, Option<String>)>,
    local_fp_cache: &mut HashMap<String, String>,
    min_nodes: usize,
) -> Option<RawNearVariant> {
    let unit = Unit::of(&f.site);
    let layer = layer_of(&unit, text_cache, local_fp_cache);
    if unit_nodes(&layer) < min_nodes {
        return None;
    }
    let canonical_layer = canonical_unit_owned(layer);
    let raw_shingles = raw_shingles_buf(&canonical_layer);
    let tables = layer_tables(&canonical_layer);
    let text = render_unit(&canonical_layer);
    let layer_key = if text.contains("__query_") {
        query_token_re().replace_all(&text, "<query>").into_owned()
    } else {
        text
    };
    Some(RawNearVariant {
        raw_shingles,
        sources: (tables, f.scope_key.clone()),
        layer_key,
    })
}

/// Cluster SELECT subtrees whose normalized shingle multisets are similar.
pub fn find_near_duplicates(
    parsed: &BTreeMap<String, Query>,
    options: &NearOptions,
) -> Vec<NearDuplicateCluster> {
    let pre = precompute_sites(parsed, options.min_nodes);
    find_near_duplicates_with_sites(&pre, options)
}

pub(crate) fn find_near_duplicates_with_sites(
    pre: &PrecomputedSites<'_>,
    options: &NearOptions,
) -> Vec<NearDuplicateCluster> {
    let bands = options.bands.max(1);
    let num_perm = if options.num_perm.is_multiple_of(bands) {
        options.num_perm
    } else {
        bands * (options.num_perm / bands).max(1)
    };
    let mut interner = ShingleInterner::new();
    let variants = collect_variants_with_sites(pre, options.min_nodes, &mut interner);
    if variants.len() < 2 {
        return Vec::new();
    }
    let candidates: Vec<(usize, usize)> = if variants.len() <= options.exhaustive_limit {
        let n = variants.len();
        let mut pairs = Vec::with_capacity(n * n.saturating_sub(1) / 2);
        for i in 0..n {
            for j in i + 1..n {
                pairs.push((i, j));
            }
        }
        pairs
    } else {
        lsh_candidates(&variants, &interner, num_perm, bands, options.seed)
    };
    let candidate_vec: Vec<(usize, usize)> = candidates.into_iter().collect();
    let scored = kumosql_core::parallel::par_map_ordered(&candidate_vec, 64, |&(i, j)| {
        let (a, b) = (&variants[i], &variants[j]);
        let (small, large) = if a.shingles.len() <= b.shingles.len() {
            (a.shingles.len(), b.shingles.len())
        } else {
            (b.shingles.len(), a.shingles.len())
        };
        if (small as f64) < options.threshold * large as f64 {
            return None;
        }
        if a.sources != b.sources {
            return None;
        }
        let score = jaccard(&a.shingles, &b.shingles);
        (score >= options.threshold && has_unnested_pair(a, b)).then_some(((i, j), score))
    });
    let similarity: BTreeMap<(usize, usize), f64> = scored.into_iter().flatten().collect();
    let clusters = star_clusters(&variants, &similarity);
    let mut result = Vec::new();
    for members in clusters {
        let layers: BTreeSet<String> = members
            .iter()
            .map(|m| {
                let text = render_unit(&variants[*m].canonical_layer);
                if text.contains("__query_") {
                    query_token_re().replace_all(&text, "<query>").into_owned()
                } else {
                    text
                }
            })
            .collect();
        if layers.len() == 1 {
            continue;
        }
        result.push(describe_cluster(&variants, &members, &similarity));
    }
    result.sort_by(|a, b| {
        let ma = a.variants.iter().map(|v| v.node_count).max().unwrap_or(0);
        let mb = b.variants.iter().map(|v| v.node_count).max().unwrap_or(0);
        mb.cmp(&ma).then(
            a.representative
                .fingerprint
                .cmp(&b.representative.fingerprint),
        )
    });
    result
}

fn query_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"__query_[0-9a-f]+__").expect("valid regex"))
}

fn collect_variants_with_sites(
    pre: &PrecomputedSites<'_>,
    min_nodes: usize,
    interner: &mut ShingleInterner,
) -> Vec<Variant> {
    struct EntryMeta<'a> {
        fp: &'a str,
        first: &'a Fingerprinted<'a>,
        selects: Vec<(String, usize, BTreeSet<usize>)>,
        occurrences: Vec<(String, String)>,
    }
    let mut fp_index: HashMap<&str, usize> = HashMap::new();
    let mut metas: Vec<EntryMeta<'_>> = Vec::new();
    for (key, raw_sites) in &pre.by_model {
        for f in filtered_unwrapped(raw_sites, min_nodes) {
            let sel = (
                (*key).clone(),
                sqlutil::addr(f.site.select),
                f.site.ancestors.iter().copied().collect(),
            );
            let occ = ((*key).clone(), f.site.location.clone());
            if let Some(&idx) = fp_index.get(f.fingerprint.as_str()) {
                metas[idx].selects.push(sel);
                metas[idx].occurrences.push(occ);
            } else {
                let idx = metas.len();
                fp_index.insert(f.fingerprint.as_str(), idx);
                metas.push(EntryMeta {
                    fp: f.fingerprint.as_str(),
                    first: f,
                    selects: vec![sel],
                    occurrences: vec![occ],
                });
            }
        }
    }
    // Canonicalize and shingle each UNIQUE fingerprint exactly once in parallel, reusing
    // `pre.text_cache` for nested subquery tokens and `f.scope_key` from fingerprinting.
    let built = kumosql_core::parallel::par_map_balanced(&metas, 16, |meta| {
        let f = meta.first;
        let unit = Unit::of(&f.site);
        let mut local_fp_cache: HashMap<String, String> = HashMap::new();
        let layer = layer_of(&unit, &pre.text_cache, &mut local_fp_cache);
        if unit_nodes(&layer) < min_nodes {
            return None;
        }
        let canonical_layer = canonical_unit_owned(layer);
        let raw_shingles = raw_shingles_buf(&canonical_layer);
        let tables: BTreeSet<String> = layer_tables(&canonical_layer);
        let sources = (tables, f.scope_key.clone());
        Some((unit, canonical_layer, raw_shingles, sources))
    });
    // Intern shingles and insert into BTreeMap sequentially in exact order for
    // deterministic interner IDs matching the single-threaded path.
    let mut by_fp: BTreeMap<String, Variant> = BTreeMap::new();
    for (meta, built_opt) in metas.into_iter().zip(built) {
        let Some((unit, canonical_layer, raw_shingles, sources)) = built_opt else {
            continue;
        };
        let mut shingle_ids: Vec<u32> = Vec::new();
        for (k, n) in raw_shingles {
            let base = interner.base(&k);
            for i in 0..n {
                shingle_ids.push(interner.intern_pair(base, i));
            }
        }
        shingle_ids.sort_unstable();
        by_fp.insert(
            meta.fp.to_string(),
            Variant {
                fingerprint: meta.fp.to_string(),
                sql: meta.first.sql.clone(),
                node_count: meta.first.size,
                unit,
                canonical_layer,
                selects: meta.selects,
                occurrences: meta.occurrences,
                shingles: shingle_ids,
                sources,
            },
        );
    }
    by_fp.into_values().collect()
}

fn unit_nodes(unit: &Unit) -> usize {
    let mut n = sqlutil::select_node_count(&unit.select);
    n += unit
        .order_by
        .iter()
        .map(|o| 2 + sqlutil::query_expr_nodes(&o.expr))
        .sum::<usize>();
    if let Some(l) = &unit.limit {
        n += 1 + sqlutil::query_expr_nodes(&l.count);
    }
    n
}

fn token_cached(
    q: &Query,
    text_cache: &HashMap<String, (String, Option<String>)>,
    local_fp_cache: &mut HashMap<String, String>,
) -> String {
    format!(
        "__query_{}__",
        &query_fingerprint_cached(q, text_cache, local_fp_cache)[..8]
    )
}

/// A copy of one query level, with each nested query replaced by a token naming its fingerprint.
fn layer_of(
    unit: &Unit,
    text_cache: &HashMap<String, (String, Option<String>)>,
    local_fp_cache: &mut HashMap<String, String>,
) -> Unit {
    let mut copy = unit.clone();
    copy.with = None;
    for t in &mut copy.select.from {
        layer_factor(&mut t.relation, text_cache, local_fp_cache);
        for j in &mut t.joins {
            layer_factor(&mut j.relation, text_cache, local_fp_cache);
        }
    }
    for e in copy.exprs_mut() {
        layer_expr(e, text_cache, local_fp_cache);
    }
    copy
}

fn layer_factor(
    f: &mut TableFactor,
    text_cache: &HashMap<String, (String, Option<String>)>,
    local_fp_cache: &mut HashMap<String, String>,
) {
    match f {
        TableFactor::Derived {
            subquery, alias, ..
        } => {
            let name = token_cached(subquery, text_cache, local_fp_cache);
            *f = TableFactor::Table {
                name: ObjectName::new([name.as_str()]),
                alias: alias.clone(),
                system_time: None,
                sample: None,
            };
        }
        TableFactor::NestedJoin { table, .. } => {
            layer_factor(&mut table.relation, text_cache, local_fp_cache);
            for j in &mut table.joins {
                layer_factor(&mut j.relation, text_cache, local_fp_cache);
                if let JoinConstraint::On(e) = &mut j.constraint {
                    layer_expr(e, text_cache, local_fp_cache);
                }
            }
        }
        TableFactor::Pivot { table, .. }
        | TableFactor::Unpivot { table, .. }
        | TableFactor::MatchRecognize { table, .. }
        | TableFactor::Align { table, .. } => layer_factor(table, text_cache, local_fp_cache),
        TableFactor::Unnest { array, .. } => layer_expr(array, text_cache, local_fp_cache),
        _ => {}
    }
}

fn layer_expr(
    e: &mut Expr,
    text_cache: &HashMap<String, (String, Option<String>)>,
    local_fp_cache: &mut HashMap<String, String>,
) {
    sqlutil::transform_top_down(e, &mut |x| match x {
        Expr::Subquery(q) => {
            *x = Expr::ident(&token_cached(q, text_cache, local_fp_cache));
            true
        }
        Expr::Exists(q) => {
            *x = Expr::function(
                "EXISTS",
                vec![Expr::ident(&token_cached(q, text_cache, local_fp_cache))],
            );
            true
        }
        Expr::ArraySubquery(q) => {
            *x = Expr::function(
                "ARRAY",
                vec![Expr::ident(&token_cached(q, text_cache, local_fp_cache))],
            );
            true
        }
        Expr::InSubquery {
            expr,
            subquery,
            negated,
        } => {
            let mut inner = (**expr).clone();
            layer_expr(&mut inner, text_cache, local_fp_cache);
            *x = Expr::InList {
                expr: Box::new(inner),
                list: vec![Expr::ident(&token_cached(
                    subquery,
                    text_cache,
                    local_fp_cache,
                ))],
                negated: *negated,
            };
            true
        }
        Expr::LikeQuantified {
            patterns: LikePatterns::Subquery(q),
            ..
        } => {
            let t = token_cached(q, text_cache, local_fp_cache);
            if let Expr::LikeQuantified { patterns, .. } = x {
                *patterns = LikePatterns::List(vec![Expr::ident(&t)]);
            }
            false
        }
        _ => false,
    });
}

/// The aliases of a unit's sources, in FROM order (alias, or the table's last name part).
pub(crate) fn source_names(unit: &Unit) -> Vec<String> {
    let mut out = Vec::new();
    for t in &unit.select.from {
        out.push(factor_name(&t.relation));
        for j in &t.joins {
            out.push(factor_name(&j.relation));
        }
    }
    out
}

fn factor_name(f: &TableFactor) -> String {
    match f {
        TableFactor::Table { name, alias, .. } => alias
            .as_ref()
            .map(|a| a.value.clone())
            .unwrap_or_else(|| name.parts().last().cloned().unwrap_or_default())
            .to_lowercase(),
        other => other
            .alias()
            .map(|a| a.value.to_lowercase())
            .unwrap_or_default(),
    }
}

/// Rename a unit's source aliases positionally to `names` (and the column qualifiers that use
/// them) in place, so copies written with different aliases read alike.
fn rename_sources_in_place(unit: &mut Unit, names: &[String]) {
    let current = source_names(unit);
    let mut map: HashMap<String, String> = HashMap::new();
    for (old, new) in current.iter().zip(names.iter()) {
        if !old.is_empty() && !new.is_empty() {
            map.insert(old.clone(), new.clone());
        }
    }
    if map.is_empty() {
        return;
    }
    let mut index = 0usize;
    let rename_factor = |f: &mut TableFactor, index: &mut usize| {
        let new = names.get(*index).cloned();
        *index += 1;
        let Some(new) = new else { return };
        if new.is_empty() {
            return;
        }
        match f {
            TableFactor::Table { name, alias, .. } => {
                let last = name
                    .parts()
                    .last()
                    .cloned()
                    .unwrap_or_default()
                    .to_lowercase();
                if alias.is_some() || last != new {
                    *alias = Some(Ident::new(new));
                }
            }
            other => {
                if other.alias().is_some() {
                    other.set_alias(Some(Ident::new(new)));
                }
            }
        }
    };
    for t in &mut unit.select.from {
        rename_factor(&mut t.relation, &mut index);
        for j in &mut t.joins {
            rename_factor(&mut j.relation, &mut index);
        }
    }
    for e in unit.exprs_mut() {
        sqlutil::transform_bottom_up(e, &mut |x| {
            if let Expr::CompoundIdentifier(parts) = x {
                if parts.len() >= 2 {
                    if let Some(new) = map.get(&parts[0].value.to_lowercase()) {
                        parts[0] = Ident::new(new.clone());
                    }
                }
            }
        });
    }
}

/// Rename a unit's source aliases positionally to `names` (and the column qualifiers that use
/// them), so copies written with different aliases read alike.
pub(crate) fn rename_sources(unit: &Unit, names: &[String]) -> Unit {
    let mut copy = unit.clone();
    rename_sources_in_place(&mut copy, names);
    copy
}

/// Normalize a unit's expressions: lower-case column names, upper-case functions, canonical
/// operand order.
fn normalize_unit(unit: &mut Unit) {
    let vars = Vars::new();
    for e in unit.exprs_mut() {
        canonicalize_expr_in_place(e, &vars);
    }
}

fn canonicalize_expr_in_place(e: &mut Expr, vars: &Vars) {
    sqlutil::transform_bottom_up(e, &mut |x| match x {
        Expr::Identifier(i) if !i.quoted => i.value = i.value.to_lowercase(),
        Expr::CompoundIdentifier(parts) => {
            for p in parts.iter_mut().filter(|p| !p.quoted) {
                p.value = p.value.to_lowercase();
            }
        }
        Expr::Function(f) => {
            for part in &mut f.name.0 {
                if !part.quoted {
                    part.value = part.value.to_ascii_uppercase();
                }
            }
        }
        _ => {}
    });
    let mut prev = expr_to_sql(e);
    for _ in 0..4 {
        sqlutil::transform_bottom_up(e, &mut |x| sqlutil::canon_pass(x, vars));
        let next = expr_to_sql(e);
        if next == prev {
            break;
        }
        prev = next;
    }
}

/// The canonical form of a unit: sources renamed by position, expressions normalized.
fn canonical_unit_owned(mut unit: Unit) -> Unit {
    let names: Vec<String> = (0..source_names(&unit).len())
        .map(|i| format!("t{i}"))
        .collect();
    rename_sources_in_place(&mut unit, &names);
    normalize_unit(&mut unit);
    unit
}

fn layer_tables(unit: &Unit) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    fn walk(f: &TableFactor, out: &mut BTreeSet<String>) {
        match f {
            TableFactor::Table { name, .. } => {
                let text = name.parts().join(".").to_lowercase();
                if !text.starts_with("__query_") {
                    out.insert(text);
                }
            }
            TableFactor::NestedJoin { table, .. } => {
                walk(&table.relation, out);
                for j in &table.joins {
                    walk(&j.relation, out);
                }
            }
            TableFactor::Pivot { table, .. }
            | TableFactor::Unpivot { table, .. }
            | TableFactor::MatchRecognize { table, .. }
            | TableFactor::Align { table, .. } => walk(table, out),
            _ => {}
        }
    }
    for t in &unit.select.from {
        walk(&t.relation, &mut out);
        for j in &t.joins {
            walk(&j.relation, &mut out);
        }
    }
    out
}

fn render_unit(unit: &Unit) -> String {
    plain(&unit.query())
}

// ------------------------------------------------------------- shingles

struct LNode {
    label: String,
    value: Option<String>,
    children: Vec<LNode>,
}

fn leaf(label: impl Into<String>) -> LNode {
    LNode {
        label: label.into(),
        value: None,
        children: Vec::new(),
    }
}

fn node(label: impl Into<String>, children: Vec<LNode>) -> LNode {
    LNode {
        label: label.into(),
        value: None,
        children,
    }
}

fn ident_node(name: &str) -> LNode {
    leaf(format!("id:{}", name.to_lowercase()))
}

fn expr_variant_label(e: &Expr) -> &'static str {
    match e {
        Expr::Identifier(_) => "Identifier",
        Expr::CompoundIdentifier(_) => "CompoundIdentifier",
        Expr::Literal(_) => "Literal",
        Expr::Parameter(_) => "Parameter",
        Expr::UnaryOp { .. } => "UnaryOp",
        Expr::BinaryOp { .. } => "BinaryOp",
        Expr::IsNull { .. } => "IsNull",
        Expr::IsBool { .. } => "IsBool",
        Expr::IsDistinctFrom { .. } => "IsDistinctFrom",
        Expr::InList { .. } => "InList",
        Expr::InSubquery { .. } => "InSubquery",
        Expr::InUnnest { .. } => "InUnnest",
        Expr::Between { .. } => "Between",
        Expr::Like { .. } => "Like",
        Expr::LikeQuantified { .. } => "LikeQuantified",
        Expr::Case { .. } => "Case",
        Expr::Cast { .. } => "Cast",
        Expr::Extract { .. } => "Extract",
        Expr::Struct { .. } => "Struct",
        Expr::Tuple(_) => "Tuple",
        Expr::Array { .. } => "Array",
        Expr::ArraySubquery(_) => "ArraySubquery",
        Expr::Subscript { .. } => "Subscript",
        Expr::FieldAccess { .. } => "FieldAccess",
        Expr::Function(_) => "Function",
        Expr::Subquery(_) => "Subquery",
        Expr::Exists(_) => "Exists",
        Expr::ScalarWith { .. } => "ScalarWith",
        Expr::Lambda { .. } => "Lambda",
        Expr::NamedArg { .. } => "NamedArg",
        Expr::Nested(_) => "Nested",
        Expr::Default => "Default",
    }
}

fn expr_tree(e: &Expr) -> LNode {
    match e {
        Expr::Identifier(i) => node("Column", vec![ident_node(&i.value)]),
        Expr::CompoundIdentifier(parts) => node(
            "Column",
            parts.iter().map(|p| ident_node(&p.value)).collect(),
        ),
        Expr::Literal(l) => {
            let (label, value) = match l {
                Literal::Null => ("Null".to_string(), None),
                Literal::Bool(b) => (format!("bool:{b}"), None),
                Literal::Int(t) | Literal::Float(t) => ("lit:num".to_string(), Some(t.clone())),
                Literal::Numeric(t) | Literal::BigNumeric(t) => {
                    ("lit:num".to_string(), Some(t.clone()))
                }
                Literal::String(s) => ("lit:str".to_string(), Some(s.value.clone())),
                Literal::Date(t)
                | Literal::Datetime(t)
                | Literal::Time(t)
                | Literal::Timestamp(t)
                | Literal::Json(t) => ("lit:str".to_string(), Some(t.clone())),
                Literal::Bytes(_) => ("lit:bytes".to_string(), None),
                Literal::Interval(i) => {
                    return node(
                        format!("Interval:{}", i.leading.to_uppercase()),
                        vec![expr_tree(&i.value)],
                    );
                }
                Literal::Range { value, .. } => ("lit:range".to_string(), Some(value.clone())),
            };
            LNode {
                label,
                value,
                children: Vec::new(),
            }
        }
        Expr::Function(f) => {
            let mut children: Vec<LNode> =
                sqlutil::children(e).into_iter().map(expr_tree).collect();
            if f.distinct {
                children.insert(0, leaf("Distinct"));
            }
            if f.args.iter().any(|a| matches!(a, FunctionArg::Wildcard)) {
                children.push(leaf("Star"));
            }
            let label = format!("fn:{}", f.upper_name());
            if f.over.is_some() {
                node("Window", vec![node(label, children)])
            } else {
                node(label, children)
            }
        }
        Expr::BinaryOp { op, .. } => node(
            format!("{op:?}"),
            sqlutil::children(e).into_iter().map(expr_tree).collect(),
        ),
        Expr::UnaryOp { op, .. } => node(
            format!("{op:?}"),
            sqlutil::children(e).into_iter().map(expr_tree).collect(),
        ),
        Expr::Cast {
            data_type, safe, ..
        } => {
            let mut children: Vec<LNode> =
                sqlutil::children(e).into_iter().map(expr_tree).collect();
            children.push(leaf(format!(
                "type:{}",
                kumosql_sql::printer::data_type_to_sql(data_type)
            )));
            node(if *safe { "SafeCast" } else { "Cast" }, children)
        }
        other => node(
            expr_variant_label(other),
            sqlutil::children(other)
                .into_iter()
                .map(expr_tree)
                .collect(),
        ),
    }
}

fn factor_tree(f: &TableFactor) -> LNode {
    match f {
        TableFactor::Table { name, alias, .. } => {
            let mut children: Vec<LNode> = name.parts().iter().map(|p| ident_node(p)).collect();
            if let Some(a) = alias {
                children.push(node("TableAlias", vec![ident_node(&a.value)]));
            }
            node("Table", children)
        }
        TableFactor::Unnest { array, alias, .. } => {
            let mut children = vec![expr_tree(array)];
            if let Some(a) = alias {
                children.push(node("TableAlias", vec![ident_node(&a.value)]));
            }
            node("Unnest", children)
        }
        TableFactor::NestedJoin { table, .. } => node("Paren", twj_tree(table)),
        other => leaf(
            format!("{:?}", std::mem::discriminant(other))
                .chars()
                .filter(|c| c.is_alphanumeric())
                .collect::<String>(),
        ),
    }
}

fn twj_tree(t: &TableWithJoins) -> Vec<LNode> {
    let mut out = vec![node("From", vec![factor_tree(&t.relation)])];
    for j in &t.joins {
        let mut children = vec![leaf(format!("side:{:?}", j.kind)), factor_tree(&j.relation)];
        match &j.constraint {
            JoinConstraint::On(e) => children.push(expr_tree(e)),
            JoinConstraint::Using(cols) => {
                children.extend(cols.iter().map(|c| ident_node(&c.value)))
            }
            JoinConstraint::None => {}
        }
        out.push(node("Join", children));
    }
    out
}

fn unit_tree(unit: &Unit) -> LNode {
    let s = &unit.select;
    let mut children = Vec::new();
    if s.distinct {
        children.push(leaf("Distinct"));
    }
    for item in &s.projection {
        children.push(match item {
            SelectItem::Expr {
                expr,
                alias: Some(a),
            } => node("Alias", vec![expr_tree(expr), ident_node(&a.value)]),
            SelectItem::Expr { expr, alias: None } => expr_tree(expr),
            SelectItem::Wildcard(o) => node(
                "Star",
                o.except.iter().map(|c| ident_node(&c.value)).collect(),
            ),
            SelectItem::QualifiedWildcard { qualifier, .. } => {
                node("Column", vec![expr_tree(qualifier), leaf("Star")])
            }
        });
    }
    for t in &s.from {
        children.extend(twj_tree(t));
    }
    if let Some(w) = &s.where_clause {
        children.push(node("Where", vec![expr_tree(w)]));
    }
    match &s.group_by {
        Some(GroupBy::Items(items)) => children.push(node(
            "Group",
            items
                .iter()
                .map(|i| match i {
                    GroupByItem::Expr(e) => expr_tree(e),
                    _ => leaf("GroupingSet"),
                })
                .collect(),
        )),
        Some(GroupBy::All) => children.push(node("Group", vec![leaf("All")])),
        None => {}
    }
    if let Some(h) = &s.having {
        children.push(node("Having", vec![expr_tree(h)]));
    }
    if let Some(q) = &s.qualify {
        children.push(node("Qualify", vec![expr_tree(q)]));
    }
    if !unit.order_by.is_empty() {
        children.push(node(
            "Order",
            unit.order_by
                .iter()
                .map(|o| {
                    node(
                        if o.asc == Some(false) {
                            "Ordered:desc"
                        } else {
                            "Ordered"
                        },
                        vec![expr_tree(&o.expr)],
                    )
                })
                .collect(),
        ));
    }
    if let Some(l) = &unit.limit {
        children.push(node("Limit", vec![expr_tree(&l.count)]));
    }
    node("Select", children)
}

/// Node labels and 2- and 3-node downward label paths as a multiset, reusing a scratch buffer
/// to avoid per-node heap allocations during parallel shingling.
fn raw_shingles_buf(unit: &Unit) -> HashMap<String, usize> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut buf = String::new();
    fn emit(key: &str, counts: &mut HashMap<String, usize>) {
        if let Some(entry) = counts.get_mut(key) {
            *entry += 1;
        } else {
            counts.insert(key.to_string(), 1);
        }
    }
    fn visit<'a>(
        n: &'a LNode,
        path: &mut Vec<&'a str>,
        buf: &mut String,
        counts: &mut HashMap<String, usize>,
    ) {
        let label = n.label.as_str();
        emit(label, counts);
        if let Some(v) = &n.value {
            buf.clear();
            buf.push_str("val:");
            buf.push_str(v);
            emit(buf.as_str(), counts);
        }
        if let Some(&parent) = path.last() {
            buf.clear();
            buf.push_str(parent);
            buf.push('>');
            buf.push_str(label);
            emit(buf.as_str(), counts);
        }
        if path.len() >= 2 {
            let gp = path[path.len() - 2];
            let p = path[path.len() - 1];
            buf.clear();
            buf.push_str(gp);
            buf.push('>');
            buf.push_str(p);
            buf.push('>');
            buf.push_str(label);
            emit(buf.as_str(), counts);
        }
        path.push(label);
        for c in &n.children {
            visit(c, path, buf, counts);
        }
        path.pop();
    }
    let tree = unit_tree(unit);
    let mut str_path: Vec<&str> = Vec::new();
    visit(&tree, &mut str_path, &mut buf, &mut counts);
    counts
}

#[derive(Hash, PartialEq, Eq)]
enum BandKey {
    Four([u64; 4]),
    Other(Vec<u64>),
}

pub(crate) fn jaccard(a: &[u32], b: &[u32]) -> f64 {
    let (mut i, mut j, mut inter) = (0usize, 0usize, 0usize);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                inter += 1;
                i += 1;
                j += 1;
            }
        }
    }
    let union = a.len() + b.len() - inter;
    if union == 0 {
        1.0
    } else {
        inter as f64 / union as f64
    }
}

const MERSENNE: u128 = (1u128 << 61) - 1;

#[inline]
fn mod_mersenne(x: u128) -> u64 {
    let mut r = (x & MERSENNE) + (x >> 61);
    r = (r & MERSENNE) + (r >> 61);
    if r >= MERSENNE {
        r -= MERSENNE;
    }
    r as u64
}

fn lsh_candidates(
    variants: &[Variant],
    interner: &ShingleInterner,
    num_perm: usize,
    bands: usize,
    seed: u64,
) -> Vec<(usize, usize)> {
    let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
    let perms: Vec<(u128, u128)> = (0..num_perm)
        .map(|_| {
            (
                rng.gen_range(1..MERSENNE as u64) as u128,
                rng.gen_range(0..MERSENNE as u64) as u128,
            )
        })
        .collect();
    let rows = num_perm / bands;
    let mut buckets: HashMap<(usize, BandKey), Vec<usize>> = HashMap::new();
    let mut permuted: Vec<Option<Vec<u64>>> = vec![None; interner.entries.len()];
    let mut num_buf = [0u8; 20];
    for (index, v) in variants.iter().enumerate() {
        let mut signature = vec![u64::MAX; num_perm];
        for &sid in &v.shingles {
            let slot = &mut permuted[sid as usize];
            let values = slot.get_or_insert_with(|| {
                let (base, occ) = interner.entries[sid as usize];
                let label = &interner.labels[base as usize];
                let mut hasher = Sha256::new();
                hasher.update(label.as_bytes());
                hasher.update(b"#");
                let mut n = occ;
                let mut pos = num_buf.len();
                if n == 0 {
                    pos -= 1;
                    num_buf[pos] = b'0';
                } else {
                    while n > 0 {
                        pos -= 1;
                        num_buf[pos] = b'0' + (n % 10) as u8;
                        n /= 10;
                    }
                }
                hasher.update(&num_buf[pos..]);
                let d = hasher.finalize();
                let mut bytes = [0u8; 8];
                bytes.copy_from_slice(&d[..8]);
                let h = u64::from_be_bytes(bytes) as u128;
                perms
                    .iter()
                    .map(|&(a, b)| mod_mersenne(a * h + b))
                    .collect()
            });
            for (s, &value) in signature.iter_mut().zip(values.iter()) {
                if value < *s {
                    *s = value;
                }
            }
        }
        if v.shingles.is_empty() {
            signature = vec![0; num_perm];
        }
        for band in 0..bands {
            let slice = &signature[band * rows..(band + 1) * rows];
            let key = if slice.len() == 4 {
                BandKey::Four([slice[0], slice[1], slice[2], slice[3]])
            } else {
                BandKey::Other(slice.to_vec())
            };
            buckets.entry((band, key)).or_default().push(index);
        }
    }
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for members in buckets.values() {
        for x in 0..members.len() {
            for y in x + 1..members.len() {
                pairs.push((members[x].min(members[y]), members[x].max(members[y])));
            }
        }
    }
    pairs.sort_unstable();
    pairs.dedup();
    pairs
}

/// A SELECT and a thin wrapper around it are not duplicates of each other.
fn has_unnested_pair(a: &Variant, b: &Variant) -> bool {
    a.selects.iter().any(|(ma, xa, anc_a)| {
        b.selects.iter().any(|(mb, xb, anc_b)| {
            let a_in_b = ma == mb && anc_b.contains(xa);
            let b_in_a = ma == mb && anc_a.contains(xb);
            !a_in_b && !b_in_a
        })
    })
}

/// Group variants around centres, each member similar to its centre (not single linkage).
fn star_clusters(variants: &[Variant], edges: &BTreeMap<(usize, usize), f64>) -> Vec<Vec<usize>> {
    let mut neighbours: BTreeMap<usize, BTreeMap<usize, f64>> = BTreeMap::new();
    for (&(i, j), &score) in edges {
        neighbours.entry(i).or_default().insert(j, score);
        neighbours.entry(j).or_default().insert(i, score);
    }
    let mut assigned: BTreeSet<usize> = BTreeSet::new();
    let mut clusters = Vec::new();
    loop {
        let mut best: Option<((usize, f64, usize, i64, i64), usize, BTreeMap<usize, f64>)> = None;
        for (&index, near) in &neighbours {
            if assigned.contains(&index) {
                continue;
            }
            let free: BTreeMap<usize, f64> = near
                .iter()
                .filter(|(o, _)| !assigned.contains(*o))
                .map(|(o, s)| (*o, *s))
                .collect();
            if free.is_empty() {
                continue;
            }
            let key = (
                free.len(),
                free.values().sum::<f64>(),
                variants[index].occurrences.len(),
                -(variants[index].node_count as i64),
                -(index as i64),
            );
            let better = match &best {
                None => true,
                Some((b, _, _)) => {
                    key.0
                        .cmp(&b.0)
                        .then(key.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
                        .then(key.2.cmp(&b.2))
                        .then(key.3.cmp(&b.3))
                        .then(key.4.cmp(&b.4))
                        == std::cmp::Ordering::Greater
                }
            };
            if better {
                best = Some((key, index, free));
            }
        }
        let Some((_, centre, free)) = best else {
            return clusters;
        };
        let mut members: Vec<usize> = free.keys().copied().collect();
        members.sort_by(|a, b| {
            free[b]
                .partial_cmp(&free[a])
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(variants[*a].fingerprint.cmp(&variants[*b].fingerprint))
        });
        let mut cluster = vec![centre];
        cluster.extend(members);
        assigned.extend(cluster.iter().copied());
        clusters.push(cluster);
    }
}

// ------------------------------------------------------------ differences

fn render_expr(e: &Expr) -> String {
    let mut copy = e.clone();
    canonicalize_expr_in_place(&mut copy, &Vars::new());
    expr_to_sql(&copy)
}

fn render_item(item: &SelectItem) -> String {
    match item {
        SelectItem::Expr { expr, alias } => {
            let text = render_expr(expr);
            match alias {
                Some(a)
                    if expr
                        .implicit_name()
                        .is_none_or(|n| !n.eq_ignore_ascii_case(&a.value)) =>
                {
                    format!("{text} AS {}", a.value.to_lowercase())
                }
                _ => text,
            }
        }
        SelectItem::Wildcard(_) => "*".into(),
        SelectItem::QualifiedWildcard { qualifier, .. } => format!("{}.*", render_expr(qualifier)),
    }
}

struct Clauses {
    /// output name -> (sql, item), in order.
    columns: Vec<(String, String, SelectItem)>,
    /// clause -> [(sql, node)].
    conjuncts: BTreeMap<&'static str, Vec<(String, Expr)>>,
    other: BTreeMap<String, String>,
}

impl Clauses {
    fn column(&self, name: &str) -> Option<&(String, String, SelectItem)> {
        self.columns.iter().find(|(n, _, _)| n == name)
    }
}

const CONJUNCT_CLAUSES: [&str; 3] = ["where", "having", "qualify"];

fn clauses(unit: &Unit) -> Clauses {
    let s = &unit.select;
    let mut columns: Vec<(String, String, SelectItem)> = Vec::new();
    for (index, item) in s.projection.iter().enumerate() {
        let name = item
            .output_name()
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| {
                if item.is_star() {
                    "*".into()
                } else {
                    format!("_col{index}")
                }
            })
            .to_lowercase();
        if !columns.iter().any(|(n, _, _)| *n == name) {
            columns.push((name, render_item(item), item.clone()));
        }
    }
    let mut conjuncts = BTreeMap::new();
    for (clause, e) in [
        ("where", &s.where_clause),
        ("having", &s.having),
        ("qualify", &s.qualify),
    ] {
        let mut list: Vec<(String, Expr)> = Vec::new();
        for c in sqlutil::split_and_opt(e.as_ref()) {
            let text = render_expr(c);
            if !list.iter().any(|(t, _)| *t == text) {
                list.push((text, c.clone()));
            }
        }
        conjuncts.insert(clause, list);
    }
    let mut other = BTreeMap::new();
    if s.distinct {
        other.insert("distinct".to_string(), "DISTINCT".to_string());
    }
    if let Some(first) = s.from.first() {
        other.insert(
            "from".to_string(),
            kumosql_sql::printer::table_factor_to_sql(&normalized_factor(&first.relation)),
        );
    }
    let mut joins: Vec<String> = Vec::new();
    for (i, t) in s.from.iter().enumerate() {
        if i > 0 {
            joins.push(format!(
                ", {}",
                kumosql_sql::printer::table_factor_to_sql(&normalized_factor(&t.relation))
            ));
        }
        for j in &t.joins {
            let mut text = format!(
                "{:?} JOIN {}",
                j.kind,
                kumosql_sql::printer::table_factor_to_sql(&normalized_factor(&j.relation))
            )
            .to_uppercase();
            match &j.constraint {
                JoinConstraint::On(e) => text.push_str(&format!(" ON {}", render_expr(e))),
                JoinConstraint::Using(cols) => text.push_str(&format!(
                    " USING ({})",
                    cols.iter()
                        .map(|c| c.value.to_lowercase())
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
                JoinConstraint::None => {}
            }
            joins.push(text);
        }
    }
    if !joins.is_empty() {
        other.insert("joins".to_string(), joins.join(", "));
    }
    match &s.group_by {
        Some(GroupBy::Items(items)) => {
            other.insert(
                "group".to_string(),
                items
                    .iter()
                    .map(|i| match i {
                        GroupByItem::Expr(e) => render_expr(e),
                        other => format!("{other:?}"),
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
            );
        }
        Some(GroupBy::All) => {
            other.insert("group".to_string(), "ALL".to_string());
        }
        None => {}
    }
    if !unit.order_by.is_empty() {
        other.insert(
            "order".to_string(),
            unit.order_by
                .iter()
                .map(|o| {
                    format!(
                        "{}{}",
                        render_expr(&o.expr),
                        if o.asc == Some(false) { " DESC" } else { "" }
                    )
                })
                .collect::<Vec<_>>()
                .join(", "),
        );
    }
    if let Some(l) = &unit.limit {
        other.insert("limit".to_string(), render_expr(&l.count));
    }
    Clauses {
        columns,
        conjuncts,
        other,
    }
}

fn normalized_factor(f: &TableFactor) -> TableFactor {
    let mut copy = f.clone();
    if let Some(a) = copy.alias().cloned() {
        copy.set_alias(Some(Ident::new(a.value.to_lowercase())));
    }
    copy
}

fn differences(rep: &Clauses, var: &Clauses) -> Vec<ClauseDifference> {
    let mut diffs = Vec::new();
    let mut names: Vec<&String> = rep.columns.iter().map(|(n, _, _)| n).collect();
    for (n, _, _) in &var.columns {
        if !names.contains(&n) {
            names.push(n);
        }
    }
    for name in names {
        let left = rep.column(name).map(|c| c.1.clone());
        let right = var.column(name).map(|c| c.1.clone());
        if left == right {
            continue;
        }
        let change = if left.is_none() {
            "added"
        } else if right.is_none() {
            "removed"
        } else {
            "changed"
        };
        diffs.push(ClauseDifference {
            clause: "columns".into(),
            change: change.into(),
            representative: left,
            variant: right,
        });
    }
    for clause in CONJUNCT_CLAUSES {
        let left = &rep.conjuncts[clause];
        let right = &var.conjuncts[clause];
        for (sql, _) in left {
            if !right.iter().any(|(s, _)| s == sql) {
                diffs.push(ClauseDifference {
                    clause: clause.into(),
                    change: "removed".into(),
                    representative: Some(sql.clone()),
                    variant: None,
                });
            }
        }
        for (sql, _) in right {
            if !left.iter().any(|(s, _)| s == sql) {
                diffs.push(ClauseDifference {
                    clause: clause.into(),
                    change: "added".into(),
                    representative: None,
                    variant: Some(sql.clone()),
                });
            }
        }
    }
    let keys: BTreeSet<&String> = rep.other.keys().chain(var.other.keys()).collect();
    for clause in keys {
        let left = rep.other.get(clause).cloned();
        let right = var.other.get(clause).cloned();
        if left != right {
            let change = if left.is_none() {
                "added"
            } else if right.is_none() {
                "removed"
            } else {
                "changed"
            };
            diffs.push(ClauseDifference {
                clause: clause.clone(),
                change: change.into(),
                representative: left,
                variant: right,
            });
        }
    }
    diffs
}

// ------------------------------------------------------------ suggestions

/// Literal slots of a unit, in a fixed order, with a parameter name hint for each.
fn literal_slots(unit: &mut Unit) -> Vec<(&mut Expr, String)> {
    let mut out: Vec<(&mut Expr, String)> = Vec::new();
    let limit_index = unit.select_expr_count();
    for (index, e) in unit.exprs_mut().into_iter().enumerate() {
        let hint = if index >= limit_index {
            "limit".to_string()
        } else {
            "p".to_string()
        };
        collect_literals(e, &hint, &mut out);
    }
    out
}

impl Unit {
    /// How many of [`Unit::exprs_mut`]'s expressions come before the `LIMIT` ones.
    fn select_expr_count(&mut self) -> usize {
        let limit = self
            .limit
            .as_ref()
            .map_or(0, |l| 1 + usize::from(l.offset.is_some()));
        self.exprs_mut().len() - limit
    }
}

fn collect_literals<'e>(e: &'e mut Expr, hint: &str, out: &mut Vec<(&'e mut Expr, String)>) {
    let here = match &*e {
        Expr::BinaryOp { left, right, .. } => column_hint(left).or_else(|| column_hint(right)),
        Expr::InList { expr, .. } | Expr::Between { expr, .. } | Expr::Like { expr, .. } => {
            column_hint(expr)
        }
        _ => None,
    };
    if matches!(e, Expr::Literal(l) if !matches!(l, Literal::Null | Literal::Interval(_))) {
        out.push((e, hint.to_string()));
        return;
    }
    let child_hint = match &*e {
        Expr::Nested(_) | Expr::UnaryOp { .. } | Expr::Cast { .. } | Expr::Tuple(_) => {
            hint.to_string()
        }
        _ => here.unwrap_or_else(|| {
            if hint == "limit" {
                "limit".into()
            } else {
                "p".into()
            }
        }),
    };
    for child in sqlutil::children_mut(e) {
        collect_literals(child, &child_hint, out);
    }
}

fn column_hint(e: &Expr) -> Option<String> {
    let mut found = None;
    sqlutil::visit_columns(e, &mut |c| {
        if found.is_none() {
            found = sqlutil::column_parts(c)
                .and_then(|p| p.last().cloned())
                .map(|n| n.to_lowercase());
        }
    });
    found
}

fn literal_type(e: &Expr) -> &'static str {
    match e {
        Expr::Literal(Literal::String(_)) => "STRING",
        Expr::Literal(Literal::Int(t)) if !t.contains(['.', 'e', 'E']) => "INT64",
        Expr::Literal(Literal::Int(_)) | Expr::Literal(Literal::Float(_)) => "FLOAT64",
        Expr::Literal(Literal::Numeric(_)) => "NUMERIC",
        Expr::Literal(Literal::BigNumeric(_)) => "BIGNUMERIC",
        Expr::Literal(Literal::Bool(_)) => "BOOL",
        Expr::Literal(Literal::Date(_)) => "DATE",
        Expr::Literal(Literal::Datetime(_)) => "DATETIME",
        Expr::Literal(Literal::Timestamp(_)) => "TIMESTAMP",
        Expr::Literal(Literal::Time(_)) => "TIME",
        _ => "STRING",
    }
}

fn literal_shape(unit: &Unit) -> (String, Vec<(String, &'static str)>) {
    let mut shape = unit.clone();
    let mut literals = Vec::new();
    for (slot, _) in literal_slots(&mut shape) {
        literals.push((expr_to_sql(slot), literal_type(slot)));
        *slot = Expr::Parameter(Parameter::Positional);
    }
    (render_unit(&shape), literals)
}

fn literal_parameters(variants: &[&Variant]) -> Option<(String, Vec<QueryParameter>)> {
    let sizes: BTreeSet<usize> = variants.iter().map(|v| v.node_count).collect();
    if sizes.len() != 1 {
        return None;
    }
    let shapes: Vec<(String, Vec<(String, &'static str)>)> =
        variants.iter().map(|v| literal_shape(&v.unit)).collect();
    let texts: BTreeSet<&String> = shapes.iter().map(|(s, _)| s).collect();
    if texts.len() != 1 {
        return None;
    }
    let count = shapes[0].1.len();
    if shapes.iter().any(|(_, l)| l.len() != count) {
        return None;
    }
    let mut rep = variants[0].unit.clone();
    let mut used: BTreeSet<String> = BTreeSet::new();
    let mut parameters = Vec::new();
    {
        let slots = literal_slots(&mut rep);
        for (position, (slot, hint)) in slots.into_iter().enumerate() {
            let values: BTreeMap<String, String> = variants
                .iter()
                .zip(shapes.iter())
                .map(|(v, (_, lits))| (v.fingerprint.clone(), lits[position].0.clone()))
                .collect();
            let distinct: BTreeSet<&String> = values.values().collect();
            if distinct.len() == 1 {
                continue;
            }
            let types: BTreeSet<&str> = shapes.iter().map(|(_, l)| l[position].1).collect();
            let kind = if types.len() == 1 {
                types.into_iter().next().unwrap_or("STRING")
            } else if types.iter().all(|t| *t == "INT64" || *t == "FLOAT64") {
                "FLOAT64"
            } else {
                "STRING"
            };
            let mut name = hint.clone();
            let mut n = 2;
            while used.contains(&name) {
                name = format!("{hint}_{n}");
                n += 1;
            }
            used.insert(name.clone());
            parameters.push(QueryParameter {
                name: name.clone(),
                r#type: kind.to_string(),
                values,
            });
            *slot = Expr::Parameter(Parameter::Named(name));
        }
    }
    if parameters.is_empty() {
        return None;
    }
    let sql = render_unit(&rep);
    parameters.sort_by_key(|p| {
        Regex::new(&format!(r"@{}\b", regex::escape(&p.name)))
            .ok()
            .and_then(|re| re.find(&sql).map(|m| m.start()))
            .unwrap_or(usize::MAX)
    });
    Some((sql, parameters))
}

/// Whether a WHERE conjunct commutes with the rest of this SELECT.
fn filters_safe_downstream(unit: &Unit) -> bool {
    let s = &unit.select;
    if s.group_by.is_some()
        || s.having.is_some()
        || s.qualify.is_some()
        || s.distinct
        || unit.limit.is_some()
    {
        return false;
    }
    !s.projection.iter().any(|item| match item {
        SelectItem::Expr { expr, .. } => sqlutil::has_aggregate(expr) || sqlutil::has_window(expr),
        _ => false,
    })
}

fn describe_cluster(
    variants: &[Variant],
    members: &[usize],
    similarity: &BTreeMap<(usize, usize), f64>,
) -> NearDuplicateCluster {
    let ordered: Vec<&Variant> = members.iter().map(|m| &variants[*m]).collect();
    let names = source_names(&ordered[0].unit);
    let layers: Vec<Clauses> = ordered
        .iter()
        .map(|v| clauses(&rename_sources(&v.canonical_layer, &names)))
        .collect();
    let diffs: Vec<Vec<ClauseDifference>> =
        layers.iter().map(|c| differences(&layers[0], c)).collect();
    let changed: BTreeSet<String> = diffs.iter().flatten().map(|d| d.clause.clone()).collect();

    let mut kind = "mixed";
    let mut reason = String::new();
    let mut shared_sql = None;
    let mut parameters = Vec::new();
    let mut residuals: Vec<Vec<String>> = vec![Vec::new(); ordered.len()];

    let blocking: Vec<&str> = changed
        .iter()
        .map(String::as_str)
        .filter(|c| !matches!(*c, "columns" | "where"))
        .collect();
    if let Some((sql, params)) = literal_parameters(&ordered) {
        kind = "literal_parameters";
        shared_sql = Some(sql);
        parameters = params;
    } else if blocking == ["distinct"] {
        kind = "distinct_rows";
        reason = "the variants differ in DISTINCT".into();
    } else if !blocking.is_empty() && blocking.iter().all(|c| matches!(*c, "having" | "distinct")) {
        kind = "grouped_filters";
        reason = format!("the variants differ in {}", clause_names(&blocking));
    } else if !blocking.is_empty() {
        reason = format!(
            "the variants differ in {}, which one shared model cannot absorb",
            clause_names(&blocking)
        );
    } else if changed.is_empty() {
        reason = "the variants differ only inside nested queries or in parts the clause \
                  comparison does not read"
            .into();
    } else {
        let full: Vec<Clauses> = ordered
            .iter()
            .map(|v| {
                let mut u = canonical_unit_owned(v.unit.clone());
                rename_sources_in_place(&mut u, &names);
                clauses(&u)
            })
            .collect();
        match merge_columns_and_filters(&ordered, &full, &changed) {
            Ok((sql, r)) => {
                shared_sql = Some(sql);
                residuals = r;
                kind = if changed.len() == 2 {
                    "extra_columns_and_filters"
                } else if changed.contains("columns") {
                    "extra_columns"
                } else {
                    "extra_filters"
                };
            }
            Err(blocker) => {
                kind = blocker.kind();
                reason = blocker.reason().into();
            }
        }
    }
    let described: Vec<NearDuplicateVariant> = ordered
        .iter()
        .zip(members.iter())
        .zip(diffs)
        .zip(residuals)
        .map(|(((v, index), diff), residual)| {
            let key = (members[0].min(*index), members[0].max(*index));
            NearDuplicateVariant {
                fingerprint: v.fingerprint.clone(),
                sql: v.sql.clone(),
                node_count: v.node_count,
                occurrences: v.occurrences.clone(),
                similarity: *similarity.get(&key).unwrap_or(&1.0),
                differences: diff,
                residual_filters: residual,
            }
        })
        .collect();
    NearDuplicateCluster {
        kind: kind.to_string(),
        reason,
        representative: described[0].clone(),
        variants: described,
        shared_sql,
        parameters,
    }
}

/// The clauses of `blocking`, as a reader says them.
fn clause_names(blocking: &[&str]) -> String {
    let names: Vec<&str> = blocking
        .iter()
        .map(|c| match *c {
            "from" => "the FROM source",
            "joins" => "joins",
            "group" => "GROUP BY keys",
            "distinct" => "DISTINCT",
            "having" => "HAVING",
            "qualify" => "QUALIFY",
            "order" => "ORDER BY",
            "limit" => "LIMIT",
            other => other,
        })
        .collect();
    match names.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => names.concat(),
    }
}

/// Why [`merge_columns_and_filters`] has no shared SELECT for variants that differ only in their
/// columns and filters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MergeBlocker {
    ConflictingColumns,
    DistinctColumns,
    DistinctFilters,
    GroupedFilters,
    LaterClauses,
    UnnamedFilterColumn,
}

impl MergeBlocker {
    fn kind(self) -> &'static str {
        match self {
            MergeBlocker::ConflictingColumns => "conflicting_columns",
            MergeBlocker::DistinctColumns | MergeBlocker::DistinctFilters => "distinct_rows",
            MergeBlocker::GroupedFilters => "grouped_filters",
            MergeBlocker::LaterClauses | MergeBlocker::UnnamedFilterColumn => {
                "unabsorbable_filters"
            }
        }
    }

    fn reason(self) -> &'static str {
        match self {
            MergeBlocker::ConflictingColumns => {
                "two variants return a column of one name with different definitions"
            }
            MergeBlocker::DistinctColumns => "the variants are DISTINCT over different columns",
            MergeBlocker::DistinctFilters => {
                "the variants are DISTINCT and differ in their filters"
            }
            MergeBlocker::GroupedFilters => "the variants aggregate and differ in their filters",
            MergeBlocker::LaterClauses => {
                "the variants differ in their filters and have HAVING, QUALIFY, LIMIT or a window \
                 function"
            }
            MergeBlocker::UnnamedFilterColumn => {
                "a variant's own filter reads a column the suggested SQL cannot name"
            }
        }
    }
}

/// A shared SELECT with the union of columns and the common filters.
fn merge_columns_and_filters(
    variants: &[&Variant],
    clauses: &[Clauses],
    changed: &BTreeSet<String>,
) -> Result<(String, Vec<Vec<String>>), MergeBlocker> {
    let rep = &variants[0].unit;
    let mut columns: Vec<(String, String, SelectItem)> = Vec::new();
    for clause in clauses {
        for (name, sql, item) in &clause.columns {
            if let Some((_, existing, _)) = columns.iter().find(|(n, _, _)| n == name) {
                if existing != sql {
                    return Err(MergeBlocker::ConflictingColumns);
                }
                continue;
            }
            columns.push((name.clone(), sql.clone(), item.clone()));
        }
    }
    if changed.contains("columns") && rep.select.distinct {
        return Err(MergeBlocker::DistinctColumns);
    }
    let mut residuals: Vec<Vec<String>> = vec![Vec::new(); variants.len()];
    let mut common: Vec<Expr> = clauses[0].conjuncts["where"]
        .iter()
        .map(|(_, n)| n.clone())
        .collect();
    if changed.contains("where") {
        if !filters_safe_downstream(rep) {
            let s = &rep.select;
            let aggregates = s.projection.iter().any(|item| {
                matches!(item, SelectItem::Expr { expr, .. } if sqlutil::has_aggregate(expr))
            });
            return Err(if s.distinct {
                MergeBlocker::DistinctFilters
            } else if s.group_by.is_some() || aggregates {
                MergeBlocker::GroupedFilters
            } else {
                MergeBlocker::LaterClauses
            });
        }
        let mut shared: BTreeSet<String> = clauses[0].conjuncts["where"]
            .iter()
            .map(|(s, _)| s.clone())
            .collect();
        for c in &clauses[1..] {
            let mine: BTreeSet<String> = c.conjuncts["where"]
                .iter()
                .map(|(s, _)| s.clone())
                .collect();
            shared = shared.intersection(&mine).cloned().collect();
        }
        common = clauses[0].conjuncts["where"]
            .iter()
            .filter(|(s, _)| shared.contains(s))
            .map(|(_, n)| n.clone())
            .collect();
        for (position, clause) in clauses.iter().enumerate() {
            let extra: Vec<&Expr> = clause.conjuncts["where"]
                .iter()
                .filter(|(s, _)| !shared.contains(s))
                .map(|(_, n)| n)
                .collect();
            for node in &extra {
                for column in sqlutil::columns_of(node) {
                    let parts =
                        sqlutil::column_parts(column).ok_or(MergeBlocker::UnnamedFilterColumn)?;
                    let name = parts
                        .last()
                        .ok_or(MergeBlocker::UnnamedFilterColumn)?
                        .to_lowercase();
                    let qualifier = if parts.len() >= 2 {
                        Some(parts[parts.len() - 2].to_lowercase())
                    } else {
                        None
                    };
                    match columns.iter().find(|(n, _, _)| *n == name) {
                        None => {
                            let expr = match &qualifier {
                                Some(q) => Expr::CompoundIdentifier(vec![
                                    Ident::new(q.clone()),
                                    Ident::new(name.clone()),
                                ]),
                                None => Expr::ident(&name),
                            };
                            columns.push((
                                name.clone(),
                                render_expr(&expr),
                                SelectItem::Expr { expr, alias: None },
                            ));
                        }
                        Some((_, _, item)) => {
                            let SelectItem::Expr { expr: output, .. } = item else {
                                return Err(MergeBlocker::UnnamedFilterColumn);
                            };
                            let out_parts = sqlutil::column_parts(output.unnested())
                                .ok_or(MergeBlocker::UnnamedFilterColumn)?;
                            let out_name = out_parts
                                .last()
                                .ok_or(MergeBlocker::UnnamedFilterColumn)?
                                .to_lowercase();
                            let out_q = if out_parts.len() >= 2 {
                                Some(out_parts[out_parts.len() - 2].to_lowercase())
                            } else {
                                None
                            };
                            if out_name != name {
                                return Err(MergeBlocker::UnnamedFilterColumn);
                            }
                            if let (Some(a), Some(b)) = (&out_q, &qualifier) {
                                if a != b {
                                    return Err(MergeBlocker::UnnamedFilterColumn);
                                }
                            }
                        }
                    }
                }
            }
            residuals[position] = extra.iter().map(|n| render_expr(&unqualify(n))).collect();
        }
    }
    let mut shared_unit = rep.clone();
    shared_unit.with = None;
    shared_unit.select.projection = columns.into_iter().map(|(_, _, item)| item).collect();
    shared_unit.select.where_clause = sqlutil::and_all(common);
    Ok((render_unit(&shared_unit), residuals))
}

fn unqualify(e: &Expr) -> Expr {
    let mut copy = e.clone();
    sqlutil::transform_bottom_up(&mut copy, &mut |x| {
        if let Expr::CompoundIdentifier(parts) = x {
            if parts.len() == 2 {
                *x = Expr::Identifier(parts[1].clone());
            }
        }
    });
    copy
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_sources_rewrites_aliases_and_qualifiers() {
        let q =
            kumosql_sql::parse_query("SELECT x.a FROM t AS x JOIN u AS k ON x.id = k.id").unwrap();
        let site = &select_sites(&q)[0];
        let unit = Unit::of(site);
        let renamed = rename_sources(&unit, &["o".to_string(), "c".to_string()]);
        let text = render_unit(&renamed);
        assert!(text.contains("o.a") && text.contains("AS c"), "{text}");
    }
}
