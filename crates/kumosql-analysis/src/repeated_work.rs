//! Detect work that repeats inside one query and across assets.
//!
//! Detection only: it reuses the exact and near-duplicate SELECT analyses and adds a
//! repeated-scan view (the same table read more than once) and a repeated-join view (the same
//! set of tables joined on the same keys). It never states how many times something executes or
//! what it costs.
//!
//! Every finding carries `certainty` so similarity is never mistaken for identity:
//!
//! * `identical_text`: the normalized SELECT is the same and it reads the same tables;
//! * `similar`: a near-duplicate cluster; the copies differ;
//! * `same_source`: the same table, or the same tables joined on the same keys, are referenced
//!   in several places.
//!
//! A repeated join (`repeated_join`) is a SELECT whose FROM is two or more base tables, each read
//! once, joined with inner or cross joins. Selects cluster on a deterministic key: the sorted
//! table set plus the sorted join predicates, each normalized to `table.column = table.column`
//! with aliases resolved and the two sides ordered. Filters, projections and the order of the
//! joins do not matter. Outer, natural and `USING` joins, derived tables, CTE references, a table
//! read twice, and equalities whose columns cannot be tied to a table are not clustered. A
//! cluster needs `min_readers` models, or a repeat inside one model, and is left out when every
//! place is already part of an identical or similar logic finding.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::Pipeline;
use kumosql_sql::ast::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::duplicates::{self, fingerprinted_sites};
use crate::sqlutil::{self, digest, select_sites, SelectSite};

/// One place a repeat occurs: the asset and where inside it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Repeat {
    pub node: String,
    pub r#where: String,
}

impl Repeat {
    pub fn to_json(&self) -> Value {
        json!({"node": self.node, "where": self.r#where})
    }
}

/// A repeated piece of work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepeatedWork {
    pub id: String,
    /// `identical_logic`, `similar_logic`, `repeated_scan` or `repeated_join`.
    pub kind: String,
    /// `identical_text`, `similar` or `same_source`.
    pub certainty: String,
    /// `within_query`, `across_assets` or `both`.
    pub scope: String,
    pub title: String,
    pub repeats: Vec<Repeat>,
    pub tables: Vec<String>,
    pub sql: Option<String>,
    /// For `repeated_join`: the normalized `table.column = table.column` join predicates, sorted.
    /// Empty for every other kind.
    pub join_keys: Vec<String>,
}

impl RepeatedWork {
    pub fn models(&self) -> Vec<String> {
        self.repeats
            .iter()
            .map(|r| r.node.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "id": self.id,
            "kind": self.kind,
            "certainty": self.certainty,
            "scope": self.scope,
            "title": self.title,
            "occurrences": self.repeats.len(),
            "models": self.models(),
            "tables": self.tables,
            "repeats": self.repeats.iter().map(Repeat::to_json).collect::<Vec<_>>(),
        });
        if !self.join_keys.is_empty() {
            v["join_keys"] = json!(self.join_keys);
        }
        if let Some(sql) = &self.sql {
            v["sql"] = json!(sql);
        }
        v
    }
}

/// Options of [`find_repeated_work`].
#[derive(Debug, Clone)]
pub struct RepeatOptions {
    pub min_nodes: usize,
    pub similarity: f64,
    /// A table read by at least this many models is a repeated scan across assets.
    pub min_readers: usize,
}

impl Default for RepeatOptions {
    fn default() -> Self {
        RepeatOptions {
            min_nodes: 12,
            similarity: 0.7,
            min_readers: 3,
        }
    }
}

/// Repeated logic and repeated scans, grouped by kind and ordered by size.
pub fn find_repeated_work(pipeline: &Pipeline, options: &RepeatOptions) -> Vec<RepeatedWork> {
    let parsed = pipeline.parsed_queries();
    let signatures = read_signatures(pipeline, parsed, options.min_nodes);
    let mut found = identical(pipeline, signatures, options.min_nodes);
    found.extend(similar(pipeline, options.min_nodes, options.similarity));
    let covered: BTreeSet<(String, String)> = found
        .iter()
        .flat_map(|w| {
            w.repeats
                .iter()
                .map(|r| (r.node.clone(), r.r#where.clone()))
        })
        .collect();
    found.extend(repeated_scans(pipeline, parsed, options.min_readers));
    found.extend(repeated_joins(
        pipeline,
        parsed,
        options.min_readers,
        &covered,
    ));
    found
}

/// Repeated logic and repeated scans across `(name, sql)` pairs and optional source schema.
pub fn find_repeated_work_sql(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    source_schema: Option<kumosql_pipeline::SourceSchema>,
    min_nodes: usize,
) -> Vec<RepeatedWork> {
    let pipeline = Pipeline::from_queries(models, source_schema);
    let options = RepeatOptions {
        min_nodes,
        ..RepeatOptions::default()
    };
    find_repeated_work(&pipeline, &options)
}

/// JSON form: `{"opportunities": [...]}`.
pub fn repeated_work_report(pipeline: &Pipeline, options: &RepeatOptions) -> Value {
    json!({"opportunities": find_repeated_work(pipeline, options).iter().map(RepeatedWork::to_json).collect::<Vec<_>>()})
}

fn scope_of<'a>(models: impl IntoIterator<Item = &'a String>) -> String {
    let mut counts: BTreeMap<&String, usize> = BTreeMap::new();
    for m in models {
        *counts.entry(m).or_default() += 1;
    }
    let within = counts.values().any(|n| *n > 1);
    let across = counts.len() > 1;
    match (within, across) {
        (true, true) => "both",
        (_, true) => "across_assets",
        _ => "within_query",
    }
    .to_string()
}

fn short(text: &str) -> String {
    digest(text, 12)
}

/// Tables a select's own FROM names, with the CTE body a bare name refers to.
fn direct_tables<'a>(site: &SelectSite<'a>) -> Vec<(String, Option<&'a Query>)> {
    let mut out = Vec::new();
    fn walk<'a>(
        f: &'a TableFactor,
        site: &SelectSite<'a>,
        out: &mut Vec<(String, Option<&'a Query>)>,
    ) {
        match f {
            TableFactor::Table { name, .. } => {
                let parts = name.parts();
                let cte = if parts.len() == 1 {
                    site.cte_bodies.get(&parts[0].to_lowercase()).copied()
                } else {
                    None
                };
                out.push((parts.join("."), cte));
            }
            TableFactor::NestedJoin { table, .. } => {
                walk(&table.relation, site, out);
                for j in &table.joins {
                    walk(&j.relation, site, out);
                }
            }
            TableFactor::Pivot { table, .. }
            | TableFactor::Unpivot { table, .. }
            | TableFactor::MatchRecognize { table, .. }
            | TableFactor::Align { table, .. } => walk(table, site, out),
            _ => {}
        }
    }
    for t in &site.select.from {
        walk(&t.relation, site, &mut out);
        for j in &t.joins {
            walk(&j.relation, site, &mut out);
        }
    }
    out
}

fn resolved_name(pipeline: &Pipeline, written: &str) -> String {
    pipeline
        .resolve(written)
        .unwrap_or_else(|| written.to_lowercase())
}

/// Canonical tables a select reads (its nested selects included); CTE references are keyed by
/// their body.
fn reads_of(pipeline: &Pipeline, sites: &[SelectSite<'_>], index: usize) -> Vec<String> {
    let me = sqlutil::addr(sites[index].select);
    let mut items: BTreeSet<String> = BTreeSet::new();
    for (i, site) in sites.iter().enumerate() {
        if i != index && !site.ancestors.contains(&me) {
            continue;
        }
        for (name, cte) in direct_tables(site) {
            match cte {
                Some(body) => {
                    items.insert(format!("cte#{}", duplicates::query_fingerprint(body)));
                }
                None => {
                    items.insert(resolved_name(pipeline, &name));
                }
            }
        }
    }
    items.into_iter().collect()
}

type Signatures = BTreeMap<(String, String, String), Vec<Vec<String>>>;

fn read_signatures(
    pipeline: &Pipeline,
    parsed: &BTreeMap<String, Query>,
    min_nodes: usize,
) -> Signatures {
    let mut result: Signatures = BTreeMap::new();
    for (model, query) in parsed {
        let sites = select_sites(query);
        for f in fingerprinted_sites(query, min_nodes) {
            let index = sites
                .iter()
                .position(|s| std::ptr::eq(s.select, f.site.select))
                .unwrap_or(0);
            let reads = reads_of(pipeline, &sites, index);
            result
                .entry((
                    model.clone(),
                    f.site.location.clone(),
                    f.fingerprint.clone(),
                ))
                .or_default()
                .push(reads);
        }
    }
    result
}

fn identical(
    pipeline: &Pipeline,
    mut remaining: Signatures,
    min_nodes: usize,
) -> Vec<RepeatedWork> {
    let mut found = Vec::new();
    for group in duplicates::duplicate_selects(pipeline, min_nodes) {
        let mut by_reads: BTreeMap<Vec<String>, Vec<duplicates::DuplicateOccurrence>> =
            BTreeMap::new();
        for occurrence in &group.occurrences {
            let queue = remaining.get_mut(&(
                occurrence.model.clone(),
                occurrence.location.clone(),
                group.fingerprint.clone(),
            ));
            let reads = match queue {
                Some(q) if !q.is_empty() => q.remove(0),
                _ => Vec::new(),
            };
            by_reads.entry(reads).or_default().push(occurrence.clone());
        }
        for (reads, members) in by_reads {
            if members.len() < 2 {
                continue;
            }
            found.push(RepeatedWork {
                id: format!(
                    "rw-identical-{}",
                    short(&format!("{}|{}", group.fingerprint, reads.join("|")))
                ),
                kind: "identical_logic".into(),
                certainty: "identical_text".into(),
                scope: scope_of(members.iter().map(|o| &o.model)),
                title: format!("Identical logic appears {} times", members.len()),
                repeats: members
                    .iter()
                    .map(|o| Repeat {
                        node: o.model.clone(),
                        r#where: o.location.clone(),
                    })
                    .collect(),
                tables: reads
                    .iter()
                    .filter(|r| !r.starts_with("cte#"))
                    .cloned()
                    .collect(),
                sql: Some(group.sql.clone()),
                join_keys: Vec::new(),
            });
        }
    }
    found.sort_by(|a, b| b.repeats.len().cmp(&a.repeats.len()).then(a.id.cmp(&b.id)));
    found
}

fn similar(pipeline: &Pipeline, min_nodes: usize, similarity: f64) -> Vec<RepeatedWork> {
    let mut found = Vec::new();
    for cluster in duplicates::near_duplicate_selects(pipeline, min_nodes, similarity) {
        let repeats: Vec<Repeat> = cluster
            .variants
            .iter()
            .flat_map(|v| {
                v.occurrences.iter().map(|(m, l)| Repeat {
                    node: m.clone(),
                    r#where: l.clone(),
                })
            })
            .collect();
        let id = format!(
            "rw-similar-{}",
            short(
                &cluster
                    .variants
                    .iter()
                    .map(|v| v.fingerprint.clone())
                    .collect::<Vec<_>>()
                    .join("|")
            )
        );
        found.push(RepeatedWork {
            id,
            kind: "similar_logic".into(),
            certainty: "similar".into(),
            scope: scope_of(repeats.iter().map(|r| &r.node)),
            title: format!("Similar logic appears in {} places", repeats.len()),
            repeats,
            tables: Vec::new(),
            sql: Some(cluster.representative.sql.clone()),
            join_keys: Vec::new(),
        });
    }
    found.sort_by(|a, b| b.repeats.len().cmp(&a.repeats.len()).then(a.id.cmp(&b.id)));
    found
}

fn repeated_scans(
    pipeline: &Pipeline,
    parsed: &BTreeMap<String, Query>,
    min_readers: usize,
) -> Vec<RepeatedWork> {
    let mut refs: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();
    for (model, query) in parsed {
        for site in select_sites(query) {
            for (name, cte) in direct_tables(&site) {
                if cte.is_some() {
                    continue;
                }
                let target = resolved_name(pipeline, &name);
                if target.is_empty() || target == *model {
                    continue;
                }
                refs.entry(target)
                    .or_default()
                    .entry(model.clone())
                    .or_default()
                    .push(site.location.clone());
            }
        }
    }
    let mut found = Vec::new();
    for (target, by_model) in refs {
        let across = by_model.len() >= min_readers;
        let multi: BTreeSet<&String> = by_model
            .iter()
            .filter(|(_, places)| places.len() > 1)
            .map(|(m, _)| m)
            .collect();
        if !across && multi.is_empty() {
            continue;
        }
        let repeats: Vec<Repeat> = by_model
            .iter()
            .filter(|(m, _)| across || multi.contains(m))
            .flat_map(|(m, places)| {
                places.iter().map(|p| Repeat {
                    node: m.clone(),
                    r#where: format!("scan of {target} ({p})"),
                })
            })
            .collect();
        found.push(RepeatedWork {
            id: format!("rw-scan-{}", short(&target)),
            kind: "repeated_scan".into(),
            certainty: "same_source".into(),
            scope: scope_of(repeats.iter().map(|r| &r.node)),
            title: format!("{target} is read {} times", repeats.len()),
            repeats,
            tables: vec![target.clone()],
            sql: None,
            join_keys: Vec::new(),
        });
    }
    found.sort_by(|a, b| b.repeats.len().cmp(&a.repeats.len()).then(a.id.cmp(&b.id)));
    found
}

// ------------------------------------------------------------------------- repeated joins

/// The tables an inner join reads and the column equalities that join them, as written once
/// aliases are resolved to canonical tables.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct JoinSignature {
    /// Sorted canonical tables (two or more, each once).
    tables: Vec<String>,
    /// Sorted, normalized `table.column = table.column` predicates (at least one).
    predicates: Vec<String>,
}

impl JoinSignature {
    /// The cluster key: the sorted table set and the sorted, normalized join predicates.
    fn key(&self) -> String {
        format!("{}|{}", self.tables.join(","), self.predicates.join(";"))
    }
}

enum ColumnRef {
    Qualified(String, String),
    Unqualified,
    Other,
}

fn column_ref(e: &Expr) -> ColumnRef {
    match e.unnested() {
        Expr::Identifier(_) => ColumnRef::Unqualified,
        Expr::CompoundIdentifier(parts) if parts.len() == 2 => {
            ColumnRef::Qualified(parts[0].value.to_lowercase(), parts[1].value.to_lowercase())
        }
        Expr::CompoundIdentifier(_) => ColumnRef::Unqualified,
        _ => ColumnRef::Other,
    }
}

/// The join signature of a select whose FROM is plain base tables joined by inner or cross
/// joins, or `None` when it is anything else (a derived table, a CTE reference, an outer, natural
/// or USING join, a table read twice, or a join equality that cannot be tied to its tables).
fn join_signature(pipeline: &Pipeline, site: &SelectSite<'_>) -> Option<JoinSignature> {
    let mut aliases: BTreeMap<String, String> = BTreeMap::new();
    let mut conjuncts: Vec<&Expr> = Vec::new();
    for t in &site.select.from {
        let factors = std::iter::once((&t.relation, None))
            .chain(t.joins.iter().map(|j| (&j.relation, Some(j))));
        for (factor, join) in factors {
            if let Some(j) = join {
                if !matches!(j.kind, JoinKind::Inner | JoinKind::Cross) || j.natural {
                    return None;
                }
                match &j.constraint {
                    JoinConstraint::Using(_) => return None,
                    JoinConstraint::On(e) => conjuncts.extend(sqlutil::split_and(e)),
                    JoinConstraint::None => {}
                }
            }
            let TableFactor::Table { name, alias, .. } = factor else {
                return None;
            };
            let parts = name.parts();
            if parts.len() == 1 && site.cte_bodies.contains_key(&parts[0].to_lowercase()) {
                return None;
            }
            let table = resolved_name(pipeline, &parts.join("."));
            let alias = alias
                .as_ref()
                .map(|a| a.value.to_lowercase())
                .unwrap_or_else(|| parts.last().map(|p| p.to_lowercase()).unwrap_or_default());
            if table.is_empty() || aliases.insert(alias, table).is_some() {
                return None;
            }
        }
    }
    if let Some(w) = &site.select.where_clause {
        conjuncts.extend(sqlutil::split_and(w));
    }
    let mut tables: Vec<String> = aliases.values().cloned().collect();
    tables.sort();
    if tables.len() < 2 || tables.windows(2).any(|w| w[0] == w[1]) {
        return None;
    }
    let mut predicates = BTreeSet::new();
    for c in conjuncts {
        let Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } = c.unnested()
        else {
            continue;
        };
        match (column_ref(left), column_ref(right)) {
            (ColumnRef::Qualified(la, lc), ColumnRef::Qualified(ra, rc)) => {
                let (lt, rt) = (aliases.get(&la)?, aliases.get(&ra)?);
                if lt == rt {
                    continue;
                }
                let mut sides = [format!("{lt}.{lc}"), format!("{rt}.{rc}")];
                sides.sort();
                predicates.insert(format!("{} = {}", sides[0], sides[1]));
            }
            // A column compared with an expression or a literal is a filter, not a join key.
            (ColumnRef::Other, _) | (_, ColumnRef::Other) => {}
            // Which table an unqualified column belongs to is not known here.
            _ => return None,
        }
    }
    if predicates.is_empty() {
        return None;
    }
    Some(JoinSignature {
        tables,
        predicates: predicates.into_iter().collect(),
    })
}

/// Selects that join the same tables on the same keys. A cluster needs a repeat inside one model
/// or `min_readers` models; clusters whose every place is already part of an identical or
/// similar logic finding are left out.
fn repeated_joins(
    pipeline: &Pipeline,
    parsed: &BTreeMap<String, Query>,
    min_readers: usize,
    covered: &BTreeSet<(String, String)>,
) -> Vec<RepeatedWork> {
    let mut clusters: BTreeMap<JoinSignature, BTreeMap<String, Vec<String>>> = BTreeMap::new();
    for (model, query) in parsed {
        for site in select_sites(query) {
            if let Some(signature) = join_signature(pipeline, &site) {
                clusters
                    .entry(signature)
                    .or_default()
                    .entry(model.clone())
                    .or_default()
                    .push(site.location.clone());
            }
        }
    }
    let mut found = Vec::new();
    for (signature, by_model) in clusters {
        let across = by_model.len() >= min_readers;
        let multi: BTreeSet<&String> = by_model
            .iter()
            .filter(|(_, places)| places.len() > 1)
            .map(|(m, _)| m)
            .collect();
        if !across && multi.is_empty() {
            continue;
        }
        let places: Vec<(&String, &String)> = by_model
            .iter()
            .filter(|(m, _)| across || multi.contains(m))
            .flat_map(|(m, places)| places.iter().map(move |p| (m, p)))
            .collect();
        if places
            .iter()
            .all(|(m, p)| covered.contains(&((*m).clone(), (*p).clone())))
        {
            continue;
        }
        let repeats: Vec<Repeat> = places
            .into_iter()
            .map(|(m, p)| Repeat {
                node: m.clone(),
                r#where: format!("join of {} ({p})", signature.tables.join(", ")),
            })
            .collect();
        found.push(RepeatedWork {
            id: format!("rw-join-{}", short(&signature.key())),
            kind: "repeated_join".into(),
            certainty: "same_source".into(),
            scope: scope_of(repeats.iter().map(|r| &r.node)),
            title: format!(
                "{} are joined the same way {} times",
                signature.tables.join(", "),
                repeats.len()
            ),
            repeats,
            tables: signature.tables.clone(),
            sql: None,
            join_keys: signature.predicates.clone(),
        });
    }
    found.sort_by(|a, b| b.repeats.len().cmp(&a.repeats.len()).then(a.id.cmp(&b.id)));
    found
}
