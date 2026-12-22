//! What a schema change does to every model downstream, and what changed between two snapshots.
//!
//! Mirrors `kumosql.schema_change`. [`assess_schema_change`] runs "what if this table gains,
//! loses, renames or retypes a column?" through the pipeline: each model downstream of the table is
//! re-resolved against the changed schema, in dependency order, and compared with today:
//!
//! * `breaks`: a column reference it makes no longer resolves (gone, or now ambiguous);
//! * `output_changes`: it still works but its output columns differ in name or order, or a
//!   passthrough column's type changes. `SELECT *` passes an added, removed or renamed column on;
//! * `unknown`: it cannot be re-resolved (no query, a time-out, a `*` over unknown columns), and
//!   neither can anything that reads it. An unknown is never reported as safe.
//!
//! A model that breaks is assumed to be fixed with today's output, so the models after it are
//! judged on their own. [`diff_pipelines`] compares two loaded snapshots.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::analysis::{known_schema, SchemaCatalog};
use crate::error::{PipelineError, Result};
use crate::impact::UnknownReader;
use crate::lineage::{trace_query, LineageLimits};
use crate::pipeline::Pipeline;
use crate::policy_tags::{diff_policy_tags, PolicyTagChange};
use crate::types::{ColumnRef, ModelKind, Transform};

/// The change to assess.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SchemaChange {
    AddColumn { column: String },
    DropColumn { column: String },
    RenameColumn { column: String, to: String },
    RetypeColumn { column: String, to: String },
}

impl SchemaChange {
    pub fn column(&self) -> &str {
        match self {
            SchemaChange::AddColumn { column }
            | SchemaChange::DropColumn { column }
            | SchemaChange::RenameColumn { column, .. }
            | SchemaChange::RetypeColumn { column, .. } => column,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            SchemaChange::AddColumn { .. } => "add_column",
            SchemaChange::DropColumn { .. } => "drop_column",
            SchemaChange::RenameColumn { .. } => "rename_column",
            SchemaChange::RetypeColumn { .. } => "retype_column",
        }
    }
}

/// How one model is affected.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelEffect {
    pub model: String,
    pub distance: usize,
    /// References that no longer resolve.
    pub broken: Vec<String>,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub retyped: Vec<String>,
}

/// The result of [`assess_schema_change`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaChangeReport {
    pub change: SchemaChange,
    pub table: String,
    pub breaks: Vec<ModelEffect>,
    pub output_changes: Vec<ModelEffect>,
    pub unknown: Vec<UnknownReader>,
    /// False when any reader could not be re-resolved.
    pub complete: bool,
}

fn differs(old: &[String], new: &[String]) -> (Vec<String>, Vec<String>) {
    let lower = |v: &[String]| v.iter().map(|c| c.to_lowercase()).collect::<BTreeSet<_>>();
    let (o, n) = (lower(old), lower(new));
    (
        new.iter()
            .filter(|c| !o.contains(&c.to_lowercase()))
            .cloned()
            .collect(),
        old.iter()
            .filter(|c| !n.contains(&c.to_lowercase()))
            .cloned()
            .collect(),
    )
}

/// Run a schema change of `table` through every model downstream of it.
pub fn assess_schema_change(
    pipeline: &Pipeline,
    table: &str,
    change: &SchemaChange,
) -> Result<SchemaChangeReport> {
    let a = pipeline.analysis();
    let key = pipeline.resolve(table).unwrap_or_else(|| table.to_string());
    let mut schema: HashMap<String, Vec<String>> = known_schema(pipeline);
    let Some(baseline) = schema.get(&key.to_lowercase()).cloned() else {
        return Err(PipelineError::Invalid(format!(
            "the columns of {key} are not known (declare them with a source schema), so a schema change cannot be assessed"
        )));
    };
    let column = change.column();
    let has = baseline.iter().any(|c| c.eq_ignore_ascii_case(column));
    let mut changed = baseline.clone();
    let mut retyped: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    match change {
        SchemaChange::AddColumn { column } => {
            if has {
                return Err(PipelineError::Invalid(format!(
                    "{key} already has a column {column}"
                )));
            }
            changed.push(column.clone());
        }
        SchemaChange::DropColumn { column } => {
            if !has {
                return Err(PipelineError::Invalid(format!(
                    "{key} has no column {column}"
                )));
            }
            changed.retain(|c| !c.eq_ignore_ascii_case(column));
        }
        SchemaChange::RenameColumn { column, to } => {
            if !has {
                return Err(PipelineError::Invalid(format!(
                    "{key} has no column {column}"
                )));
            }
            for c in &mut changed {
                if c.eq_ignore_ascii_case(column) {
                    *c = to.clone();
                }
            }
        }
        SchemaChange::RetypeColumn { column, .. } => {
            if !has {
                return Err(PipelineError::Invalid(format!(
                    "{key} has no column {column}"
                )));
            }
            retyped
                .entry(key.clone())
                .or_default()
                .insert(column.to_lowercase());
        }
    }
    schema.insert(key.to_lowercase(), changed);

    let downstream = pipeline.downstream();
    // a table that the project does not declare has readers too
    let readers = crate::impact::readers_index(pipeline);
    let mut distance: BTreeMap<String, usize> = BTreeMap::new();
    let mut queue: VecDeque<(String, usize)> = VecDeque::from([(key.clone(), 0)]);
    // a query may spell the table otherwise than the schema does (`acme.raw.t` for `raw.t`)
    let listed_as = |name: &str| pipeline.schema_table(name).map(|t| t.key.to_lowercase());
    let spelled = readers.keys().filter(|name| {
        !pipeline.models.contains_key(*name) && listed_as(name) == Some(key.to_lowercase())
    });
    queue.extend(spelled.map(|name| (name.clone(), 0)));
    while let Some((node, d)) = queue.pop_front() {
        let known = downstream.get(&node).into_iter().flatten();
        for reader in known.chain(readers.get(&node).into_iter().flatten()) {
            if !distance.contains_key(reader) && reader != &key {
                distance.insert(reader.clone(), d + 1);
                queue.push_back((reader.clone(), d + 1));
            }
        }
    }
    let mut report = SchemaChangeReport {
        change: change.clone(),
        table: key.clone(),
        breaks: Vec::new(),
        output_changes: Vec::new(),
        unknown: Vec::new(),
        complete: true,
    };
    let mut unknown: BTreeMap<String, String> = BTreeMap::new();
    let deadline_for =
        || LineageLimits::duration(pipeline.limits.per_model_secs).map(|d| Instant::now() + d);
    for model in a.order.iter().filter(|m| distance.contains_key(*m)) {
        if let Some(parent) = a
            .upstream
            .get(model)
            .into_iter()
            .flatten()
            .find(|p| unknown.contains_key(*p))
        {
            let _ = parent;
            unknown.insert(model.clone(), "downstream_of_unknown_reader".into());
            continue;
        }
        let Some(query) = a.queries.get(model) else {
            let records: Vec<&crate::types::ColumnLineage> = a
                .records
                .iter()
                .filter(|(col, _)| &col.table == model)
                .map(|(_, rec)| rec)
                .collect();
            let has_manual = pipeline.manual_lineage.iter().any(|(k, recs)| {
                !recs.is_empty()
                    && pipeline.resolve(k).as_deref().unwrap_or(k.as_str()) == model.as_str()
            });
            if !has_manual || records.is_empty() {
                unknown.insert(model.clone(), "unparsed_model".into());
                continue;
            }
            let mut broken: Vec<String> = Vec::new();
            let mut model_retyped: Vec<String> = Vec::new();
            let mut manual_unknown: Option<String> = None;
            let check_ref_missing = |src: &crate::types::ColumnRef, broken: &mut Vec<String>| {
                let src_key = pipeline
                    .resolve(&src.table)
                    .unwrap_or_else(|| src.table.clone());
                if src.column != "*" {
                    if let Some(cols) = schema.get(&src_key.to_lowercase()) {
                        if !cols.iter().any(|c| c.eq_ignore_ascii_case(&src.column)) {
                            let label = format!("{src_key}.{}", src.column);
                            if !broken.contains(&label) {
                                broken.push(label);
                            }
                        }
                    }
                }
            };
            for rec in &records {
                if rec.status == crate::types::LineageStatus::Unknown
                    || rec.column.column == "*"
                    || rec.sources.iter().any(|s| s.column == "*")
                {
                    let reason = if a.partly_stated(model) {
                        crate::analysis::NOT_STATED.to_string()
                    } else if rec.column.column == "*"
                        || rec.sources.iter().any(|s| s.column == "*")
                    {
                        "unexpanded_star".to_string()
                    } else {
                        rec.reason
                            .clone()
                            .unwrap_or_else(|| "unknown_lineage".to_string())
                    };
                    manual_unknown.get_or_insert(reason);
                }
                for src in &rec.sources {
                    check_ref_missing(src, &mut broken);
                    let src_key = pipeline
                        .resolve(&src.table)
                        .unwrap_or_else(|| src.table.clone());
                    if matches!(
                        rec.transform,
                        Transform::Passthrough | Transform::Rename | Transform::Union
                    ) && retyped
                        .get(&src_key)
                        .is_some_and(|cols| cols.contains(&src.column.to_lowercase()))
                        && !model_retyped.contains(&rec.column.column)
                    {
                        model_retyped.push(rec.column.column.clone());
                    }
                }
                if let Some(filters) = &rec.filters {
                    for f in filters {
                        for fc in &f.columns {
                            check_ref_missing(fc, &mut broken);
                        }
                    }
                }
            }
            // a stated column that breaks says enough about the table
            let broken_as_stated = !broken.is_empty() && a.partly_stated(model);
            if let Some(reason) = manual_unknown.filter(|_| !broken_as_stated) {
                unknown.insert(model.clone(), reason);
            }
            let distance_of = distance.get(model).copied().unwrap_or(1);
            if !broken.is_empty() {
                report.breaks.push(ModelEffect {
                    model: model.clone(),
                    distance: distance_of,
                    broken,
                    ..ModelEffect::default()
                });
                continue;
            }
            if !model_retyped.is_empty() {
                retyped
                    .entry(model.clone())
                    .or_default()
                    .extend(model_retyped.iter().map(|c| c.to_lowercase()));
                report.output_changes.push(ModelEffect {
                    model: model.clone(),
                    distance: distance_of,
                    broken: Vec::new(),
                    added: Vec::new(),
                    removed: Vec::new(),
                    retyped: model_retyped,
                });
            }
            continue;
        };
        let catalog = SchemaCatalog {
            pipeline,
            schema: &schema,
        };
        let Ok(traced) = trace_query(query, &catalog, deadline_for()) else {
            unknown.insert(model.clone(), "lineage_skipped".into());
            continue;
        };
        let before_unresolved = a.unresolved.get(model).cloned().unwrap_or_default();
        let mut broken: Vec<String> = traced
            .unresolved
            .difference(&before_unresolved)
            .cloned()
            .collect();
        let names = traced.names();
        let mut seen_names = BTreeSet::new();
        for n in &names {
            if !seen_names.insert(n.to_lowercase()) {
                broken.push(format!("{n} (the output has two columns of this name)"));
            }
        }
        for c in &traced.columns {
            if c.unknown.as_deref() == Some("set_operation_width") {
                broken.push(format!(
                    "{} (a set operation's branches changed width)",
                    c.name
                ));
            }
        }
        let distance_of = distance.get(model).copied().unwrap_or(1);
        if !broken.is_empty() {
            report.breaks.push(ModelEffect {
                model: model.clone(),
                distance: distance_of,
                broken,
                ..ModelEffect::default()
            });
            continue;
        }
        if traced.opaque.is_some() {
            unknown.insert(model.clone(), "unexpanded_star".into());
            continue;
        }
        let old = a.outputs.get(model).cloned().unwrap_or_default();
        let (added, removed) = differs(&old, &names);
        let order_changed = added.is_empty()
            && removed.is_empty()
            && old.len() == names.len()
            && old
                .iter()
                .zip(&names)
                .any(|(x, y)| !x.eq_ignore_ascii_case(y));
        let mut model_retyped = Vec::new();
        for c in &traced.columns {
            if !matches!(
                c.transform,
                Transform::Passthrough | Transform::Rename | Transform::Union
            ) {
                continue;
            }
            if c.sources.iter().any(|s| {
                retyped
                    .get(&s.table)
                    .is_some_and(|cols| cols.contains(&s.column.to_lowercase()))
            }) {
                model_retyped.push(c.name.clone());
            }
        }
        if !added.is_empty() || !removed.is_empty() || order_changed || !model_retyped.is_empty() {
            if !model_retyped.is_empty() {
                retyped
                    .entry(model.clone())
                    .or_default()
                    .extend(model_retyped.iter().map(|c| c.to_lowercase()));
            }
            report.output_changes.push(ModelEffect {
                model: model.clone(),
                distance: distance_of,
                broken: Vec::new(),
                added,
                removed,
                retyped: model_retyped,
            });
            if !names.iter().any(|n| n == "*") {
                schema.insert(model.to_lowercase(), names);
            }
        }
    }
    report.unknown = unknown
        .into_iter()
        .map(|(model, reason)| UnknownReader {
            model,
            reason,
            owned: true,
        })
        .collect();
    report.complete = report.unknown.is_empty();
    Ok(report)
}

// ------------------------------------------------------------------------ snapshots

/// How one table differs between two snapshots.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableDiff {
    pub table: String,
    pub added_columns: Vec<String>,
    pub removed_columns: Vec<String>,
    /// Columns in both whose sources or transform differ.
    pub changed_lineage: Vec<String>,
    pub kind_changed: Option<(ModelKind, ModelKind)>,
    pub sql_changed: bool,
    /// Columns and nested fields whose declared `bigqueryPolicyTags` were added, removed or
    /// changed ([`Model::policy_tags`](crate::types::Model::policy_tags)). A declaration change
    /// only: it says nothing about enforcement or about columns derived from these.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub policy_tags_changed: Vec<PolicyTagChange>,
}

/// What changed between two loaded pipelines.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineDiff {
    pub added_tables: Vec<String>,
    pub removed_tables: Vec<String>,
    pub changed: Vec<TableDiff>,
    pub added_edges: Vec<(String, String)>,
    pub removed_edges: Vec<(String, String)>,
}

impl PipelineDiff {
    pub fn is_empty(&self) -> bool {
        self.added_tables.is_empty()
            && self.removed_tables.is_empty()
            && self.changed.is_empty()
            && self.added_edges.is_empty()
            && self.removed_edges.is_empty()
    }
}

/// Compare two snapshots of a project (models, outputs, lineage, declared policy tags and edges).
pub fn diff_pipelines(before: &Pipeline, after: &Pipeline) -> PipelineDiff {
    let old: BTreeSet<&String> = before.models.keys().collect();
    let new: BTreeSet<&String> = after.models.keys().collect();
    let mut diff = PipelineDiff {
        added_tables: new.difference(&old).map(|s| s.to_string()).collect(),
        removed_tables: old.difference(&new).map(|s| s.to_string()).collect(),
        ..PipelineDiff::default()
    };
    for key in old.intersection(&new) {
        let (b, n) = (&before.models[*key], &after.models[*key]);
        let (bo, no) = (before.output_columns(key), after.output_columns(key));
        let (added, removed) = differs(&bo, &no);
        let mut changed_lineage = Vec::new();
        for column in no
            .iter()
            .filter(|c| bo.iter().any(|x| x.eq_ignore_ascii_case(c)))
        {
            let r = ColumnRef::new((*key).clone(), column.clone());
            let x = before
                .explain_lineage()
                .get(&r)
                .map(|l| (l.sources.clone(), l.transform));
            let y = after
                .explain_lineage()
                .get(&r)
                .map(|l| (l.sources.clone(), l.transform));
            if x != y {
                changed_lineage.push(column.clone());
            }
        }
        let entry = TableDiff {
            table: (*key).clone(),
            added_columns: added,
            removed_columns: removed,
            changed_lineage,
            kind_changed: (b.kind != n.kind).then_some((b.kind, n.kind)),
            sql_changed: b.sql.trim() != n.sql.trim(),
            policy_tags_changed: diff_policy_tags(&b.policy_tags, &n.policy_tags),
        };
        if !entry.added_columns.is_empty()
            || !entry.removed_columns.is_empty()
            || !entry.changed_lineage.is_empty()
            || entry.kind_changed.is_some()
            || entry.sql_changed
            || !entry.policy_tags_changed.is_empty()
        {
            diff.changed.push(entry);
        }
    }
    let edges = |p: &Pipeline| -> BTreeSet<(String, String)> {
        p.upstream()
            .iter()
            .flat_map(|(k, ps)| ps.iter().map(move |u| (u.clone(), k.clone())))
            .collect()
    };
    let (eb, ea) = (edges(before), edges(after));
    diff.added_edges = ea.difference(&eb).cloned().collect();
    diff.removed_edges = eb.difference(&ea).cloned().collect();
    diff
}
