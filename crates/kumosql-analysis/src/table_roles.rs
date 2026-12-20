//! Infer whether each table is a dimension, a fact, a bridge or unknown.
//!
//! The role comes from evidence, never from names alone. Each table gets a list of signals, each
//! with a source (`kind`), a direction (`points_to`) and a strength:
//!
//! * `parsed_usage`: how parsed models read the table. Joined as the lookup side on a key to add
//!   descriptive columns points to dimension; aggregated on its own columns points to fact; joined
//!   from two directions on keys with nothing else taken from it points to bridge. Readers that
//!   could not be parsed are counted as unexamined; they never vote.
//! * `schema_shape`: for sources, the declared column types; for models, the grain hints in the
//!   query (GROUP BY or DISTINCT keys) and aggregate columns.
//! * `size`: relative row counts against the tables joined with it. It only ever corroborates or
//!   weakens other evidence and never decides a role alone.
//! * `declared`: a role set by hand. It always wins.
//!
//! A declared role wins (high confidence). Two independent signals that agree with none against
//! give `high`; a single signal gives at most `medium`; strong signals in different directions,
//! or weak ones that do, give `unknown` with the conflict listed. A weak signal against the chosen
//! role lowers confidence one step. A column name ending in `_id` is only one weak key hint.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::{ColumnRef, Pipeline, Transform};
use kumosql_sql::ast::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::sqlutil::{self, column_parts};

pub const ROLES: [&str; 4] = ["dimension", "fact", "bridge", "unknown"];
const DIRECTIONAL: [&str; 3] = ["dimension", "fact", "bridge"];
const NUMERIC: [&str; 14] = [
    "INT64",
    "INTEGER",
    "INT",
    "SMALLINT",
    "BIGINT",
    "TINYINT",
    "BYTEINT",
    "FLOAT64",
    "FLOAT",
    "DOUBLE",
    "NUMERIC",
    "BIGNUMERIC",
    "DECIMAL",
    "BIGDECIMAL",
];
const DESCRIPTIVE: [&str; 8] = [
    "STRING",
    "BOOL",
    "BOOLEAN",
    "DATE",
    "DATETIME",
    "TIMESTAMP",
    "TIME",
    "BYTES",
];
const WIDE_TOTAL: usize = 12;

/// One piece of evidence for a role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleSignal {
    /// `parsed_usage`, `schema_shape`, `size` or `declared`.
    pub kind: String,
    /// `dimension`, `fact`, `bridge` or `none`.
    pub points_to: String,
    /// `strong` or `weak`.
    pub strength: String,
    pub detail: String,
    pub available: bool,
}

impl RoleSignal {
    fn new(kind: &str, points_to: &str, strength: &str, detail: impl Into<String>) -> Self {
        RoleSignal {
            kind: kind.into(),
            points_to: points_to.into(),
            strength: strength.into(),
            detail: detail.into(),
            available: true,
        }
    }

    fn unavailable(kind: &str, detail: impl Into<String>) -> Self {
        RoleSignal {
            available: false,
            ..RoleSignal::new(kind, "none", "weak", detail)
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "kind": self.kind,
            "points_to": self.points_to,
            "strength": self.strength,
            "detail": self.detail,
            "available": self.available,
        })
    }
}

/// The role of one table, with the evidence it rests on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableRole {
    pub table: String,
    /// `dimension`, `fact`, `bridge` or `unknown`.
    pub role: String,
    /// `high`, `medium` or `low`.
    pub confidence: String,
    pub signals: Vec<RoleSignal>,
    pub readers_examined: usize,
    pub readers_unexamined: usize,
    pub reason: String,
}

impl TableRole {
    fn unknown(table: &str, reason: impl Into<String>) -> Self {
        TableRole {
            table: table.into(),
            role: "unknown".into(),
            confidence: "low".into(),
            signals: Vec::new(),
            readers_examined: 0,
            readers_unexamined: 0,
            reason: reason.into(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "table": self.table,
            "role": self.role,
            "confidence": self.confidence,
            "reason": self.reason,
            "readers_examined": self.readers_examined,
            "readers_unexamined": self.readers_unexamined,
            "signals": self.signals.iter().map(RoleSignal::to_json).collect::<Vec<_>>(),
        })
    }
}

/// Inputs of [`infer_roles`] beyond the pipeline.
#[derive(Debug, Clone, Default)]
pub struct RoleOptions {
    /// Row counts by table name (resolved against the pipeline).
    pub row_counts: BTreeMap<String, i64>,
    /// Roles set by hand by table name.
    pub declared: BTreeMap<String, String>,
}

/// The role of one model or declared source, inspecting only its direct readers.
pub fn infer_role_of(pipeline: &Pipeline, key: &str, options: &RoleOptions) -> Option<TableRole> {
    if !pipeline.models.contains_key(key) && !pipeline.sources.contains_key(key) {
        return None;
    }
    let facts = collect_for(pipeline, key);
    let counts = clean_counts(pipeline, &options.row_counts);
    let declared = clean_declared(pipeline, &options.declared);
    Some(infer_one(pipeline, &facts, key, &counts, &declared))
}

/// A role for every model and declared source.
pub fn infer_roles(pipeline: &Pipeline, options: &RoleOptions) -> BTreeMap<String, TableRole> {
    let tables: BTreeSet<String> = pipeline
        .models
        .keys()
        .chain(pipeline.sources.keys())
        .cloned()
        .collect();
    let facts = collect(pipeline);
    let counts = clean_counts(pipeline, &options.row_counts);
    let declared = clean_declared(pipeline, &options.declared);
    tables
        .into_iter()
        .map(|t| {
            let role = infer_one(pipeline, &facts, &t, &counts, &declared);
            (t, role)
        })
        .collect()
}

/// Infer table roles from `(name, sql)` pairs and optional source schema.
pub fn infer_roles_sql(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    source_schema: Option<kumosql_pipeline::SourceSchema>,
) -> BTreeMap<String, TableRole> {
    let pipeline = Pipeline::from_queries(models, source_schema);
    infer_roles(&pipeline, &RoleOptions::default())
}

/// JSON form: `{"tables": {name: role}}`.
pub fn table_roles_report(pipeline: &Pipeline, options: &RoleOptions) -> Value {
    let roles = infer_roles(pipeline, options);
    json!({"tables": roles.iter().map(|(k, v)| (k.clone(), v.to_json())).collect::<serde_json::Map<_, _>>()})
}

fn key_of(pipeline: &Pipeline, name: &str) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(
        pipeline
            .resolve(trimmed)
            .unwrap_or_else(|| trimmed.to_lowercase()),
    )
}

fn clean_counts(pipeline: &Pipeline, counts: &BTreeMap<String, i64>) -> BTreeMap<String, i64> {
    counts
        .iter()
        .filter(|(_, c)| **c >= 0)
        .filter_map(|(n, c)| key_of(pipeline, n).map(|k| (k, *c)))
        .collect()
}

fn clean_declared(
    pipeline: &Pipeline,
    declared: &BTreeMap<String, String>,
) -> BTreeMap<String, Option<String>> {
    declared
        .iter()
        .filter_map(|(n, role)| {
            let key = key_of(pipeline, n)?;
            let value = role.trim().to_lowercase();
            Some((key, DIRECTIONAL.contains(&value.as_str()).then_some(value)))
        })
        .collect()
}

// ---------------------------------------------------------------- parsed usage

#[derive(Debug, Default, Clone)]
struct Usage {
    lookup_dim: BTreeSet<String>,
    range_join: BTreeSet<String>,
    aggregated: BTreeSet<String>,
    driving: BTreeSet<String>,
    bridge: BTreeSet<String>,
    join_keys: BTreeSet<String>,
    peers: BTreeSet<String>,
}

#[derive(Debug, Default)]
struct Facts {
    usage: BTreeMap<String, Usage>,
    readers: BTreeMap<String, BTreeSet<String>>,
    parsed: BTreeSet<String>,
}

fn collect_for(pipeline: &Pipeline, key: &str) -> Facts {
    let mut facts = Facts::default();
    let downstream = pipeline.downstream();
    let Some(raw_readers) = downstream.get(key) else {
        return facts;
    };
    let readers: BTreeSet<String> = raw_readers
        .iter()
        .filter(|r| r.as_str() != key)
        .cloned()
        .collect();
    for reader in raw_readers {
        if let Some(query) = pipeline.model_query(reader) {
            facts.parsed.insert(reader.clone());
            for site in sqlutil::select_sites(query) {
                scan_select(
                    pipeline,
                    &mut facts,
                    reader,
                    site.select,
                    &site.visible_ctes,
                );
            }
        }
    }
    if !readers.is_empty() {
        facts.readers.insert(key.to_string(), readers);
    }
    facts
}

fn collect(pipeline: &Pipeline) -> Facts {
    let mut facts = Facts {
        parsed: pipeline.parsed_queries().keys().cloned().collect(),
        ..Facts::default()
    };
    for (reader, reads) in pipeline.upstream() {
        for table in reads {
            if table != reader {
                facts
                    .readers
                    .entry(table.clone())
                    .or_default()
                    .insert(reader.clone());
            }
        }
    }
    for (model, query) in pipeline.parsed_queries() {
        for site in sqlutil::select_sites(query) {
            scan_select(pipeline, &mut facts, model, site.select, &site.visible_ctes);
        }
    }
    facts
}

struct JoinView<'a> {
    relation: &'a TableFactor,
    on: Option<&'a Expr>,
    using: Vec<String>,
}

fn factor_alias(f: &TableFactor) -> Option<String> {
    match f {
        TableFactor::Table { name, alias, .. } => Some(
            alias
                .as_ref()
                .map(|a| a.value.clone())
                .unwrap_or_else(|| name.parts().last().cloned().unwrap_or_default())
                .to_lowercase(),
        ),
        other => other.alias().map(|a| a.value.to_lowercase()),
    }
}

fn scan_select(
    pipeline: &Pipeline,
    facts: &mut Facts,
    model: &str,
    select: &Select,
    ctes: &BTreeSet<String>,
) {
    let mut aliases: BTreeMap<String, String> = BTreeMap::new();
    let mut factors: Vec<&TableFactor> = Vec::new();
    let mut joins: Vec<JoinView> = Vec::new();
    for (index, item) in select.from.iter().enumerate() {
        factors.push(&item.relation);
        if index > 0 {
            joins.push(JoinView {
                relation: &item.relation,
                on: None,
                using: Vec::new(),
            });
        }
        for j in &item.joins {
            factors.push(&j.relation);
            joins.push(JoinView {
                relation: &j.relation,
                on: match &j.constraint {
                    JoinConstraint::On(e) => Some(e),
                    _ => None,
                },
                using: match &j.constraint {
                    JoinConstraint::Using(cols) => {
                        cols.iter().map(|c| c.value.to_lowercase()).collect()
                    }
                    _ => Vec::new(),
                },
            });
        }
    }
    for factor in &factors {
        if let TableFactor::Table { name, .. } = factor {
            let parts = name.parts();
            if parts.len() == 1 && ctes.contains(&parts[0].to_lowercase()) {
                continue;
            }
            let Some(key) = pipeline.resolve(&parts.join(".")) else {
                continue;
            };
            if let Some(alias) = factor_alias(factor) {
                aliases.insert(alias, key);
            }
        }
    }
    if aliases.is_empty() {
        return;
    }
    let lone = if aliases.len() == 1 {
        aliases.keys().next().cloned()
    } else {
        None
    };
    let alias_of = |column: &Expr| -> Option<String> {
        let parts = column_parts(column)?;
        if parts.len() >= 2 {
            let q = parts[parts.len() - 2].to_lowercase();
            return aliases.contains_key(&q).then_some(q);
        }
        lone.clone()
    };
    let column_name = |column: &Expr| -> String {
        column_parts(column)
            .and_then(|p| p.last().cloned())
            .unwrap_or_default()
            .to_lowercase()
    };
    let mut join_aliases: Vec<BTreeSet<String>> = Vec::new();
    let mut keys_used: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for j in &joins {
        let columns = j.on.map(sqlutil::columns_of).unwrap_or_default();
        join_aliases.push(columns.iter().filter_map(|c| alias_of(c)).collect());
        for c in &columns {
            if let Some(a) = alias_of(c) {
                keys_used.entry(a).or_default().insert(column_name(c));
            }
        }
        if let TableFactor::Table { .. } = j.relation {
            if let Some(alias) = factor_alias(j.relation) {
                if aliases.contains_key(&alias) {
                    for u in &j.using {
                        keys_used
                            .entry(alias.clone())
                            .or_default()
                            .insert(u.clone());
                    }
                }
            }
        }
    }
    let lookup_side: BTreeSet<String> = joins
        .iter()
        .filter(|j| matches!(j.relation, TableFactor::Table { .. }))
        .filter_map(|j| factor_alias(j.relation))
        .filter(|a| aliases.contains_key(a))
        .collect();

    let mut taken: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut aggregated: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut record = |column: &Expr, agg: Option<&Expr>| {
        let Some(alias) = alias_of(column) else {
            return;
        };
        let name = column_name(column);
        let sole = agg.is_some_and(|a| {
            sqlutil::columns_of(a)
                .iter()
                .all(|c| alias_of(c).as_deref() == Some(alias.as_str()))
        });
        if sole {
            aggregated.entry(alias).or_default().insert(name);
        } else {
            taken.entry(alias).or_default().insert(name);
        }
    };
    let mut owned: Vec<&Expr> = Vec::new();
    for item in &select.projection {
        if let SelectItem::Expr { expr, .. } = item {
            owned.push(expr);
        }
    }
    owned.extend(select.where_clause.iter());
    owned.extend(select.having.iter());
    owned.extend(select.qualify.iter());
    if let Some(GroupBy::Items(items)) = &select.group_by {
        for item in items {
            if let GroupByItem::Expr(e) = item {
                owned.push(e);
            }
        }
    }
    for e in owned {
        visit_with_aggregate(e, None, &mut record);
    }

    let all_tables: BTreeSet<String> = aliases.values().cloned().collect();
    let has_range = |alias: &str| has_range_join(&joins, alias);
    for (alias, key) in &aliases {
        let own_keys = keys_used.get(alias).cloned().unwrap_or_default();
        let measures: BTreeSet<String> = aggregated
            .get(alias)
            .map(|s| s.difference(&own_keys).cloned().collect())
            .unwrap_or_default();
        let attributes: BTreeSet<String> = taken
            .get(alias)
            .map(|s| s.difference(&own_keys).cloned().collect())
            .unwrap_or_default();
        let mut counterparts: BTreeSet<String> = BTreeSet::new();
        for present in &join_aliases {
            if present.contains(alias) {
                counterparts.extend(present.iter().filter(|a| *a != alias).cloned());
            }
        }
        let usage = facts.usage.entry(key.clone()).or_default();
        usage.join_keys.extend(own_keys.iter().cloned());
        if !joins.is_empty() {
            usage
                .peers
                .extend(all_tables.iter().filter(|t| *t != key).cloned());
        }
        if !measures.is_empty() {
            usage.aggregated.insert(model.to_string());
        }
        if own_keys.len() >= 2
            && counterparts.len() >= 2
            && attributes.is_empty()
            && measures.is_empty()
        {
            usage.bridge.insert(model.to_string());
        } else if lookup_side.contains(alias)
            && !own_keys.is_empty()
            && !attributes.is_empty()
            && measures.is_empty()
        {
            usage.lookup_dim.insert(model.to_string());
            if has_range(alias) {
                usage.range_join.insert(model.to_string());
            }
        } else if !joins.is_empty() && !lookup_side.contains(alias) && measures.is_empty() {
            usage.driving.insert(model.to_string());
        }
    }
}

/// Visit each column with the outermost aggregate (windowed or not) it sits in.
fn visit_with_aggregate<'e>(
    e: &'e Expr,
    agg: Option<&'e Expr>,
    f: &mut dyn FnMut(&'e Expr, Option<&'e Expr>),
) {
    let mut cols: Vec<&Expr> = Vec::new();
    match e {
        Expr::Function(func)
            if agg.is_none()
                && sqlutil::AGGREGATES.contains(&sqlutil::base_function_name(func).as_str()) =>
        {
            sqlutil::visit_columns(e, &mut |c| cols.push(c));
            for c in cols {
                f(c, Some(e));
            }
        }
        _ => {
            sqlutil::visit_columns(e, &mut |c| cols.push(c));
            // Columns under an aggregate are reported with it; find aggregates first.
            let mut aggregates: Vec<&Expr> = Vec::new();
            find_aggregates(e, &mut aggregates);
            let mut inside: BTreeSet<usize> = BTreeSet::new();
            for a in &aggregates {
                sqlutil::visit_columns(a, &mut |c| {
                    inside.insert(sqlutil::addr(c));
                });
            }
            for c in cols {
                if !inside.contains(&sqlutil::addr(c)) {
                    f(c, None);
                }
            }
            for a in aggregates {
                visit_with_aggregate(a, None, f);
            }
        }
    }
}

fn find_aggregates<'e>(e: &'e Expr, out: &mut Vec<&'e Expr>) {
    if let Expr::Function(func) = e {
        if sqlutil::AGGREGATES.contains(&sqlutil::base_function_name(func).as_str()) {
            out.push(e);
            return;
        }
    }
    for child in sqlutil::children(e) {
        find_aggregates(child, out);
    }
}

fn has_range_join(joins: &[JoinView], alias: &str) -> bool {
    for j in joins {
        let Some(on) = j.on else { continue };
        let mut found = false;
        sqlutil::walk(on, &mut |node| {
            let range = matches!(
                node,
                Expr::BinaryOp {
                    op: BinaryOperator::Gt
                        | BinaryOperator::GtEq
                        | BinaryOperator::Lt
                        | BinaryOperator::LtEq,
                    ..
                } | Expr::Between { .. }
            );
            if range
                && sqlutil::columns_of(node).iter().any(|c| {
                    column_parts(c)
                        .is_some_and(|p| p.len() >= 2 && p[p.len() - 2].eq_ignore_ascii_case(alias))
                })
            {
                found = true;
            }
        });
        if found {
            return true;
        }
    }
    false
}

fn usage_signals(facts: &Facts, table: &str, examined: usize) -> Vec<RoleSignal> {
    if examined == 0 {
        return vec![RoleSignal::unavailable(
            "parsed_usage",
            "no reader could be examined",
        )];
    }
    let none = || {
        vec![RoleSignal::new(
            "parsed_usage",
            "none",
            "weak",
            format!("{examined} reader(s) examined; none uses it in a telling way"),
        )]
    };
    let Some(usage) = facts.usage.get(table) else {
        return none();
    };
    let strength = |readers: &BTreeSet<String>| if readers.len() >= 2 { "strong" } else { "weak" };
    let mut signals = Vec::new();
    if !usage.lookup_dim.is_empty() {
        let note = if usage.range_join.is_empty() {
            ""
        } else {
            "; matched on a validity range, so the key alone may not be unique"
        };
        signals.push(RoleSignal::new(
            "parsed_usage",
            "dimension",
            strength(&usage.lookup_dim),
            format!(
                "joined as the lookup side on a key to add columns in {} reader(s){note}",
                usage.lookup_dim.len()
            ),
        ));
    }
    if !usage.aggregated.is_empty() {
        signals.push(RoleSignal::new(
            "parsed_usage",
            "fact",
            strength(&usage.aggregated),
            format!(
                "its own columns are summed, counted or otherwise aggregated in {} reader(s)",
                usage.aggregated.len()
            ),
        ));
    }
    if !usage.bridge.is_empty() {
        signals.push(RoleSignal::new(
            "parsed_usage",
            "bridge",
            strength(&usage.bridge),
            format!(
                "only keys are used, matched against two or more other tables in {} reader(s)",
                usage.bridge.len()
            ),
        ));
    }
    if !usage.driving.is_empty() {
        signals.push(RoleSignal::new(
            "parsed_usage",
            "fact",
            "weak",
            format!(
                "driving side of joins to other tables in {} reader(s)",
                usage.driving.len()
            ),
        ));
    }
    if signals.is_empty() {
        none()
    } else {
        signals
    }
}

// ----------------------------------------------------------------------- shape

fn is_key_hint(name: &str) -> bool {
    let lowered = name.to_lowercase();
    lowered == "id" || lowered.ends_with("_id")
}

fn base_type(value: &str) -> String {
    let text = value.trim().to_uppercase();
    text.split(|c: char| c == '<' || c == '(' || c.is_whitespace())
        .next()
        .unwrap_or("")
        .to_string()
}

fn shape_signal(pipeline: &Pipeline, facts: &Facts, table: &str) -> RoleSignal {
    let joined = facts
        .usage
        .get(table)
        .map(|u| u.join_keys.clone())
        .unwrap_or_default();
    if pipeline.models.contains_key(table) {
        return model_shape(pipeline, table, &joined);
    }
    let columns = pipeline
        .source_schema
        .get(table)
        .or_else(|| pipeline.source_schema.get(&table.to_lowercase()))
        .filter(|c| !c.is_empty());
    let Some(columns) = columns else {
        return RoleSignal::unavailable("schema_shape", "no column types known for this source");
    };
    let (mut keys, mut measures, mut descriptive) = (Vec::new(), Vec::new(), Vec::new());
    for (name, kind) in columns {
        let base = base_type(kind);
        if joined.contains(&name.to_lowercase()) || is_key_hint(name) {
            keys.push(name.clone());
        } else if NUMERIC.contains(&base.as_str()) {
            measures.push(name.clone());
        } else if DESCRIPTIVE.contains(&base.as_str()) {
            descriptive.push(name.clone());
        }
    }
    let total = columns.len();
    let summary = format!(
        "{} key-like, {} numeric measure, {} descriptive column(s)",
        keys.len(),
        measures.len(),
        descriptive.len()
    );
    if total >= WIDE_TOTAL && measures.len() >= 3 && descriptive.len() >= 3 {
        return RoleSignal::new(
            "schema_shape",
            "none",
            "weak",
            format!("wide table mixing measures and descriptive columns ({summary})"),
        );
    }
    let confirmed = keys
        .iter()
        .filter(|k| joined.contains(&k.to_lowercase()))
        .count();
    if keys.len() >= 2 && measures.len() + descriptive.len() <= 1 {
        let strength = if confirmed >= 2 { "strong" } else { "weak" };
        return RoleSignal::new(
            "schema_shape",
            "bridge",
            strength,
            format!("two or more keys and almost nothing else ({summary})"),
        );
    }
    if measures.len() >= 2 && keys.len() >= 2 {
        return RoleSignal::new(
            "schema_shape",
            "fact",
            "strong",
            format!("several numeric measures plus several keys ({summary})"),
        );
    }
    if measures.len() >= 2 && keys.len() == 1 {
        return RoleSignal::new(
            "schema_shape",
            "fact",
            "weak",
            format!("several numeric measures and one key ({summary})"),
        );
    }
    if !keys.is_empty() && descriptive.len() >= 2 && measures.len() <= 1 {
        let strong = keys.len() == 1 && measures.is_empty();
        let dates = descriptive
            .iter()
            .filter(|n| {
                let t = base_type(columns.get(*n).map(String::as_str).unwrap_or(""));
                matches!(t.as_str(), "DATE" | "DATETIME" | "TIMESTAMP")
            })
            .count();
        let note = if dates >= 2 {
            "; several date columns, so the key alone may not be unique"
        } else {
            ""
        };
        return RoleSignal::new(
            "schema_shape",
            "dimension",
            if strong { "strong" } else { "weak" },
            format!("mostly descriptive columns with a key ({summary}){note}"),
        );
    }
    RoleSignal::new(
        "schema_shape",
        "none",
        "weak",
        format!("no clear shape ({summary})"),
    )
}

fn group_names(select: &Select, projections: &[SelectItem]) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let Some(GroupBy::Items(items)) = &select.group_by else {
        return names;
    };
    for item in items {
        let GroupByItem::Expr(e) = item else { continue };
        if let Expr::Literal(Literal::Int(text)) = e.unnested() {
            if let Ok(index) = text.parse::<usize>() {
                if index >= 1 && index <= projections.len() {
                    if let Some(name) = projections[index - 1].output_name() {
                        names.insert(name.to_lowercase());
                    }
                }
            }
            continue;
        }
        for c in sqlutil::columns_of(e) {
            if let Some(last) = column_parts(c).and_then(|p| p.last().cloned()) {
                names.insert(last.to_lowercase());
            }
        }
    }
    names
}

fn model_shape(pipeline: &Pipeline, model: &str, joined: &BTreeSet<String>) -> RoleSignal {
    let Some(query) = pipeline.model_query(model) else {
        return RoleSignal::unavailable("schema_shape", "model could not be parsed");
    };
    let SetExpr::Select(select) = &query.body else {
        return RoleSignal::new(
            "schema_shape",
            "none",
            "weak",
            "no grain hints (set operation or script)",
        );
    };
    if !query.pipes.is_empty() {
        return RoleSignal::new(
            "schema_shape",
            "none",
            "weak",
            "no grain hints (set operation or script)",
        );
    }
    let projections = &select.projection;
    let outputs: Vec<String> = projections
        .iter()
        .filter_map(SelectItem::output_name)
        .map(|n| n.to_lowercase())
        .filter(|n| !n.is_empty())
        .collect();
    let output_set: BTreeSet<String> = outputs.iter().cloned().collect();
    let keys: BTreeSet<String> = group_names(select, projections)
        .intersection(&output_set)
        .cloned()
        .collect();
    let distinct = select.distinct;
    let records = pipeline.explain_lineage();
    let written = pipeline.output_columns(model);
    let measures: Vec<&String> = outputs
        .iter()
        .filter(|name| {
            let spelled = written
                .iter()
                .find(|w| w.eq_ignore_ascii_case(name))
                .cloned()
                .unwrap_or_else(|| (*name).clone());
            records
                .get(&ColumnRef::new(model, spelled))
                .is_some_and(|r| r.transform == Transform::Aggregated)
        })
        .collect();
    if !keys.is_empty() && !measures.is_empty() {
        let strength = if keys.len() >= 2 { "strong" } else { "weak" };
        return RoleSignal::new(
            "schema_shape",
            "fact",
            strength,
            format!(
                "grouped by {} key column(s) with {} aggregate column(s)",
                keys.len(),
                measures.len()
            ),
        );
    }
    if (!keys.is_empty() || distinct) && measures.is_empty() && !outputs.is_empty() {
        let grain: BTreeSet<String> = if keys.is_empty() {
            output_set.clone()
        } else {
            keys.clone()
        };
        if grain.len() >= 2
            && grain.iter().all(|n| is_key_hint(n) || joined.contains(n))
            && grain.len() == outputs.len()
        {
            return RoleSignal::new(
                "schema_shape",
                "bridge",
                "weak",
                format!(
                    "distinct combinations of {} key-like columns only",
                    grain.len()
                ),
            );
        }
        return RoleSignal::new(
            "schema_shape",
            "dimension",
            "weak",
            format!(
                "one row per distinct key ({} grain column(s)) with no aggregate columns",
                grain.len()
            ),
        );
    }
    RoleSignal::new(
        "schema_shape",
        "none",
        "weak",
        "no grain hints (no GROUP BY or DISTINCT keys)",
    )
}

// ------------------------------------------------------------------------ size

fn size_signal(facts: &Facts, table: &str, counts: &BTreeMap<String, i64>) -> RoleSignal {
    let Some(&mine) = counts.get(table) else {
        return RoleSignal::unavailable("size", "no row count for this table");
    };
    let peers: Vec<i64> = facts
        .usage
        .get(table)
        .map(|u| {
            u.peers
                .iter()
                .filter_map(|p| counts.get(p).copied())
                .collect()
        })
        .unwrap_or_default();
    let Some(&biggest) = peers.iter().max() else {
        return RoleSignal::unavailable("size", "no row counts for the tables it is joined with");
    };
    if biggest > 0 && mine * 10 <= biggest {
        return RoleSignal::new(
            "size",
            "dimension",
            "weak",
            "at most a tenth of the size of the tables it is joined with",
        );
    }
    if mine >= biggest * 10 && mine > 0 {
        return RoleSignal::new(
            "size",
            "fact",
            "weak",
            "at least ten times the size of the tables it is joined with",
        );
    }
    RoleSignal::new(
        "size",
        "none",
        "weak",
        "similar in size to the tables it is joined with",
    )
}

// ------------------------------------------------------------------- decision

fn reader_counts(facts: &Facts, table: &str) -> (usize, usize) {
    let readers = facts.readers.get(table);
    let total = readers.map_or(0, BTreeSet::len);
    let examined = readers.map_or(0, |r| {
        r.iter().filter(|x| facts.parsed.contains(*x)).count()
    });
    (examined, total - examined)
}

fn infer_one(
    pipeline: &Pipeline,
    facts: &Facts,
    table: &str,
    counts: &BTreeMap<String, i64>,
    declared: &BTreeMap<String, Option<String>>,
) -> TableRole {
    let (examined, unexamined) = reader_counts(facts, table);
    if let Some(role) = declared.get(table) {
        return match role {
            None => TableRole {
                signals: vec![RoleSignal::new(
                    "declared",
                    "none",
                    "strong",
                    "declared role is not one of dimension, fact, bridge",
                )],
                ..TableRole::unknown(table, "declared role is invalid")
            },
            Some(role) => TableRole {
                table: table.into(),
                role: role.clone(),
                confidence: "high".into(),
                signals: vec![RoleSignal::new(
                    "declared",
                    role,
                    "strong",
                    "role set by hand",
                )],
                readers_examined: examined,
                readers_unexamined: unexamined,
                reason: "declared".into(),
            },
        };
    }
    let mut signals = vec![RoleSignal::unavailable("declared", "no declared role")];
    signals[0].strength = "strong".into();
    signals.extend(usage_signals(facts, table, examined));
    signals.push(shape_signal(pipeline, facts, table));
    signals.push(size_signal(facts, table, counts));
    decide(table, signals, examined, unexamined)
}

fn decide(table: &str, signals: Vec<RoleSignal>, examined: usize, unexamined: usize) -> TableRole {
    let votes: Vec<&RoleSignal> = signals
        .iter()
        .filter(|s| s.available && DIRECTIONAL.contains(&s.points_to.as_str()))
        .collect();
    let deciders_all: Vec<&RoleSignal> =
        votes.iter().copied().filter(|s| s.kind != "size").collect();
    let strong: Vec<&RoleSignal> = deciders_all
        .iter()
        .copied()
        .filter(|s| s.strength == "strong")
        .collect();
    let deciders = if strong.is_empty() {
        deciders_all
    } else {
        strong.clone()
    };
    let directions: BTreeSet<&str> = deciders.iter().map(|s| s.points_to.as_str()).collect();
    let unread = if unexamined > 0 {
        format!("; {unexamined} reader(s) could not be examined")
    } else {
        String::new()
    };
    let base = |role: &str, confidence: &str, reason: String| TableRole {
        table: table.into(),
        role: role.into(),
        confidence: confidence.into(),
        signals: signals.clone(),
        readers_examined: examined,
        readers_unexamined: unexamined,
        reason,
    };
    if deciders.is_empty() {
        let why = if votes.is_empty() {
            "no usable evidence"
        } else {
            "size alone does not decide a role"
        };
        return base("unknown", "low", format!("{why}{unread}"));
    }
    if directions.len() > 1 {
        return base(
            "unknown",
            "low",
            format!(
                "conflicting evidence: {}{unread}",
                directions.into_iter().collect::<Vec<_>>().join(" vs ")
            ),
        );
    }
    let role = directions
        .into_iter()
        .next()
        .unwrap_or("unknown")
        .to_string();
    let kinds: BTreeSet<&str> = votes
        .iter()
        .filter(|s| s.points_to == role)
        .map(|s| s.kind.as_str())
        .collect();
    let opposing = votes.iter().filter(|s| s.points_to != role).count();
    let mut level: usize = if !strong.is_empty() && kinds.len() >= 2 {
        2
    } else if !strong.is_empty() || kinds.len() >= 2 {
        1
    } else {
        0
    };
    if opposing > 0 {
        level = level.saturating_sub(1);
    }
    let confidence = ["low", "medium", "high"][level];
    let mut reason = format!("{} signal kind(s) agree", kinds.len());
    if opposing > 0 {
        reason.push_str(&format!(", {opposing} weak signal(s) differ"));
    }
    base(&role, confidence, reason + &unread)
}
