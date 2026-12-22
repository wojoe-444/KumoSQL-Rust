//! Blast radius of a proposed change: who is affected, and who cannot be checked.
//!
//! Mirrors `kumosql.impact`. [`assess_change`] answers "what breaks if I change this?" for one
//! column or table, walking what the pipeline analysis already knows: the models that read the
//! target (from column consumption, so a column used only in a filter, join or grouping is found
//! too) and the columns computed from it (lineage). Readers the analysis cannot read are never
//! dropped: they are listed as [`UnknownReader`]s. Callers can supply evidence about additional
//! readers. [`ChangeImpact::safe_to_delete`] is always `"unknown"`.
//!
//! Job history adds readers no model declares ([`ObservedReader`]): history names tables, not
//! columns, so their effect is `may_break` or `may_change`, never `breaks`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::boundary::reports::{ReportDependencies, ReportEffect, ReportImpact};
use crate::error::{PipelineError, Result};
use crate::graph::{build_query_graph, GraphOptions, ObservedRead};
use crate::pipeline::{reverse_hops, reverse_index, Pipeline};
use crate::types::{path_overlap, ColumnRef};

/// What is changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    DropColumn,
    RenameColumn,
    ChangeExpression,
    DropTable,
}

impl ChangeKind {
    /// From `drop_column`, `rename_column`, `change_expression` or `drop_table`.
    pub fn parse(text: &str) -> Result<ChangeKind> {
        Ok(match text.trim() {
            "drop_column" => ChangeKind::DropColumn,
            "rename_column" => ChangeKind::RenameColumn,
            "change_expression" => ChangeKind::ChangeExpression,
            "drop_table" => ChangeKind::DropTable,
            other => {
                return Err(PipelineError::Invalid(format!(
                    "unknown change kind {other:?}; expected one of drop_column, rename_column, change_expression, drop_table"
                )))
            }
        })
    }

    pub fn needs_column(self) -> bool {
        self != ChangeKind::DropTable
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ChangeKind::DropColumn => "drop_column",
            ChangeKind::RenameColumn => "rename_column",
            ChangeKind::ChangeExpression => "change_expression",
            ChangeKind::DropTable => "drop_table",
        }
    }
}

/// How hard a change hits a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// The model stops working.
    Breaks,
    /// An output column is computed from the changed expression.
    ChangesValues,
    /// The column is only used in a filter, join, grouping or ordering: rows may change.
    MayChangeBehavior,
    /// It reads a model that breaks.
    BreaksIndirectly,
}

/// How the change reaches a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Via {
    OutputColumn,
    ConditionOnly,
    ModelDependency,
}

impl Via {
    fn rank(self) -> u8 {
        match self {
            Via::OutputColumn => 0,
            Via::ConditionOnly => 1,
            Via::ModelDependency => 2,
        }
    }
}

/// One model a change reaches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AffectedModel {
    pub model: String,
    pub severity: Severity,
    pub via: Via,
    /// 1 for direct readers.
    pub distance: usize,
    /// The target's columns it reads.
    pub columns: Vec<String>,
    /// Why, in words.
    pub reasons: Vec<String>,
    /// From the changed table to this model.
    pub path: Vec<String>,
    pub owned: bool,
}

/// A model whose use of the target cannot be determined.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnknownReader {
    pub model: String,
    pub reason: String,
    pub owned: bool,
}

/// A table seen reading the target (or an affected model) only in job history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedReader {
    pub model: String,
    /// `may_break` or `may_change`.
    pub effect: String,
    /// The table it was seen reading.
    pub via: String,
    pub distance: usize,
    pub last_seen: Option<String>,
    pub confidence: crate::graph::Confidence,
    pub observed_count: usize,
    pub owned: bool,
}

/// The note that goes with `safe_to_delete`.
pub const SAFE_TO_DELETE_NOTE: &str = "An empty result does not establish safety. Other readers may exist beyond the pipeline and the supplied external evidence.";

/// The blast radius of one change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeImpact {
    pub kind: ChangeKind,
    /// `table.column`, or the table.
    pub target: String,
    pub target_known: bool,
    pub affected: Vec<AffectedModel>,
    pub unknown: Vec<UnknownReader>,
    pub observed: Vec<ObservedReader>,
    pub observed_checked: bool,
    /// Report readers identified from caller-supplied declarations, with their evidence.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reports: Vec<ReportImpact>,
    /// The target is a model nothing in the pipeline reads (it may be read outside).
    pub terminal: bool,
    pub complete: bool,
    pub incomplete_reasons: Vec<String>,
    /// Readers outside the scope, counted.
    pub out_of_scope: usize,
    /// Readers outside the owned set, counted.
    pub not_owned: usize,
    /// Always `"unknown"`: external readers cannot be ruled out.
    pub safe_to_delete: String,
    pub safe_to_delete_note: String,
}

/// Options of [`assess_change_with`].
#[derive(Debug, Clone, Default)]
pub struct ImpactOptions {
    /// Only these models are listed; the rest are counted in `out_of_scope`.
    pub scope: Option<BTreeSet<String>>,
    /// Models the chosen catalogs own (`None`: every model); others are flagged `owned: false`, as
    /// is a view defined outside the project ([`crate::view_definitions`]).
    pub owned: Option<BTreeSet<String>>,
}

const READER_REASONS: &[&str] = &[
    "parse_error",
    "qualify_error",
    "no_query",
    "insert_target_columns",
    "insert_column_count_mismatch",
    "unexpanded_star",
    "source_table_missing",
    "unparsed_operation",
    "untraced_operation",
    "unresolved_template",
    "cycle",
];

/// [`assess_change_with`] with no scope or ownership.
pub fn assess_change(
    pipeline: &Pipeline,
    kind: ChangeKind,
    table: &str,
    column: Option<&str>,
    observed: &[ObservedRead],
) -> Result<ChangeImpact> {
    assess_change_with(
        pipeline,
        kind,
        table,
        column,
        observed,
        &ImpactOptions::default(),
    )
}

struct Walk<'a> {
    affected: BTreeMap<String, AffectedModel>,
    unknown: BTreeMap<String, String>,
    rows_changed: BTreeMap<String, usize>,
    paths: BTreeMap<String, Vec<String>>,
    pipeline: &'a Pipeline,
}

impl Walk<'_> {
    #[allow(clippy::too_many_arguments)]
    fn note(
        &mut self,
        model: &str,
        severity: Severity,
        via: Via,
        distance: usize,
        columns: Vec<String>,
        reason: String,
        from: &str,
    ) {
        let path = {
            let mut p = self
                .paths
                .get(from)
                .cloned()
                .unwrap_or_else(|| vec![from.to_string()]);
            p.push(model.to_string());
            p
        };
        match self.affected.get_mut(model) {
            None => {
                self.paths.insert(model.to_string(), path.clone());
                self.affected.insert(
                    model.to_string(),
                    AffectedModel {
                        model: model.to_string(),
                        severity,
                        via,
                        distance,
                        columns,
                        reasons: vec![reason],
                        path,
                        owned: true,
                    },
                );
            }
            Some(old) => {
                if via.rank() < old.via.rank() {
                    old.via = via;
                    old.severity = severity;
                }
                if distance < old.distance {
                    old.distance = distance;
                    old.path = path.clone();
                    self.paths.insert(model.to_string(), path);
                }
                for c in columns {
                    if !old.columns.contains(&c) {
                        old.columns.push(c);
                    }
                }
                old.columns.sort();
                if !old.reasons.contains(&reason) {
                    old.reasons.push(reason);
                }
            }
        }
        let _ = self.pipeline;
    }
}

/// The blast radius of `kind` applied to `table` (and `column`).
///
/// A drop or rename reaches every model that reads the column anywhere, then everything that
/// depends on those. A changed expression reaches the columns computed from it, transitively, and
/// models that filter or join on them. Column names match case-insensitively; `a.b.c` names a
/// field of a STRUCT column.
pub fn assess_change_with(
    pipeline: &Pipeline,
    kind: ChangeKind,
    table: &str,
    column: Option<&str>,
    observed: &[ObservedRead],
    options: &ImpactOptions,
) -> Result<ChangeImpact> {
    assess_change_with_reports(
        pipeline,
        kind,
        table,
        column,
        observed,
        options,
        &ReportDependencies::default(),
    )
}

/// The models that read each table, by the names their queries resolve to. Unlike
/// [`Pipeline::downstream`] it has the tables that the project neither builds nor declares.
pub(crate) fn readers_index(pipeline: &Pipeline) -> BTreeMap<String, BTreeSet<String>> {
    let a = pipeline.analysis();
    let mut readers_index: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (model, refs) in &a.consumed {
        for r in refs {
            readers_index
                .entry(r.table.clone())
                .or_default()
                .insert(model.clone());
        }
    }
    for (model, tables) in &a.parsed_tables {
        if !a.parsed.contains(model) {
            continue;
        }
        for name in tables {
            let resolved = pipeline.resolve(name).unwrap_or_else(|| name.clone());
            if &resolved != model {
                readers_index
                    .entry(resolved)
                    .or_default()
                    .insert(model.clone());
            }
        }
    }
    readers_index
}

/// Assess a change using both pipeline lineage and caller-supplied report reads.
pub fn assess_change_with_reports(
    pipeline: &Pipeline,
    kind: ChangeKind,
    table: &str,
    column: Option<&str>,
    observed: &[ObservedRead],
    options: &ImpactOptions,
    reports: &ReportDependencies,
) -> Result<ChangeImpact> {
    if kind.needs_column() && column.is_none_or(|c| c.trim().is_empty()) {
        return Err(PipelineError::Invalid(format!(
            "{} needs a column",
            kind.as_str()
        )));
    }
    let column = if kind == ChangeKind::DropTable {
        None
    } else {
        column
    };
    let report_column = column.map(str::trim);
    let report_table = reports.resolve_table(pipeline, table)?;
    let a = pipeline.analysis();
    let table = if !reports.declarations().is_empty() && report_table.split('.').count() == 3 {
        pipeline.resolve_observed(&report_table)
    } else {
        pipeline.resolve(&report_table)
    }
    .unwrap_or_else(|| report_table.clone());
    let label = match column {
        Some(c) => format!("{table}.{c}"),
        None => table.clone(),
    };
    let (column, path): (Option<String>, Vec<String>) = match column {
        Some(c) if c.contains('.') => {
            let mut known: BTreeSet<String> = a
                .outputs
                .get(&table)
                .into_iter()
                .flatten()
                .map(|c| c.to_lowercase())
                .collect();
            known.extend(
                pipeline
                    .source_schema
                    .get(&table)
                    .into_iter()
                    .flat_map(|c| c.keys().map(|k| k.to_lowercase())),
            );
            let mut parts = c.split('.');
            let first = parts.next().unwrap_or_default().to_string();
            if known.contains(&first.to_lowercase()) || !known.contains(&c.to_lowercase()) {
                (Some(first), parts.map(str::to_string).collect())
            } else {
                (Some(c.to_string()), Vec::new())
            }
        }
        Some(c) => (Some(c.to_string()), Vec::new()),
        None => (None, Vec::new()),
    };

    let mut codes: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for d in &a.diagnostics {
        codes
            .entry(d.model.as_str())
            .or_default()
            .insert(d.code.as_str());
    }
    let downstream = pipeline.downstream();
    let readers_index = readers_index(pipeline);
    let readers_of = |name: &str| -> BTreeSet<String> {
        let mut out: BTreeSet<String> = downstream.get(name).cloned().unwrap_or_default();
        out.extend(readers_index.get(name).cloned().unwrap_or_default());
        out
    };
    let reader_problem = |model: &str| -> Option<String> {
        let c = codes.get(model).cloned().unwrap_or_default();
        if c.contains("unresolved_template") {
            return Some("unresolved_template".into());
        }
        if c.contains("cycle") && a.consumed.get(model).is_none_or(|s| s.is_empty()) {
            return Some("cycle".into());
        }
        if a.skipped.contains(model) {
            return Some("lineage_skipped".into());
        }
        let starred = |o: &Vec<String>| o.iter().any(|x| x == "*");
        if a.consumed.contains_key(model)
            && (!a.outputs.get(model).is_some_and(starred) || a.partly_stated(model))
        {
            return None;
        }
        Some(
            READER_REASONS
                .iter()
                .find(|r| c.contains(**r))
                .map(|r| r.to_string())
                .unwrap_or_else(|| "unparsed_model".into()),
        )
    };
    let index = reverse_index(&a.reverse);
    let target_known = match (&column, a.outputs.get(&table)) {
        (Some(c), Some(outputs)) if !outputs.iter().any(|o| o == "*") => {
            outputs.iter().any(|o| o.eq_ignore_ascii_case(c))
        }
        _ => {
            pipeline.models.contains_key(&table)
                || readers_index.contains_key(&table)
                || pipeline.source_schema.contains_key(&table)
                || pipeline.sources.contains_key(&table)
                || reports.reads_table(&report_table)
        }
    };
    let mut walk = Walk {
        affected: BTreeMap::new(),
        unknown: BTreeMap::new(),
        rows_changed: BTreeMap::new(),
        paths: BTreeMap::new(),
        pipeline,
    };
    let deciding = |reader: &str, refs: &[&ColumnRef]| -> bool {
        match a.conditions.get(reader) {
            None => true,
            Some(conditions) => refs.iter().any(|r| {
                conditions
                    .iter()
                    .any(|c| c.table == r.table && c.column.eq_ignore_ascii_case(&r.column))
            }),
        }
    };
    // a wildcard query reads every table its pattern matches
    let mut names = vec![table.clone()];
    for name in readers_index.keys().filter(|n| n.contains('*')) {
        if pipeline.wildcard_members(name).contains(&table) {
            names.push(name.clone());
        }
    }

    let visit = |walk: &mut Walk,
                 name: &str,
                 cols: Option<&[String]>,
                 distance: usize,
                 fields: &[String]|
     -> Vec<(String, String, Vec<String>)> {
        let mut reached = Vec::new();
        for reader in readers_of(name) {
            if let Some(problem) = reader_problem(&reader) {
                walk.unknown.entry(reader).or_insert(problem);
                continue;
            }
            let Some(wanted) = cols else {
                walk.note(
                    &reader,
                    Severity::Breaks,
                    Via::ModelDependency,
                    distance,
                    Vec::new(),
                    format!("reads {name}, which is dropped"),
                    name,
                );
                continue;
            };
            let wanted: BTreeSet<String> = wanted.iter().map(|c| c.to_lowercase()).collect();
            if a.star_branch_tables
                .get(&reader)
                .is_some_and(|t| t.contains(name))
            {
                walk.unknown
                    .entry(reader)
                    .or_insert_with(|| "unexpanded_star".into());
                continue;
            }
            let refs: Vec<&ColumnRef> = a.consumed[&reader]
                .iter()
                .filter(|r| {
                    r.table == name
                        && wanted.contains(&r.column.to_lowercase())
                        && path_overlap(&r.path, fields)
                })
                .collect();
            if refs.is_empty() {
                if a.template_reads
                    .get(&reader)
                    .is_some_and(|t| t.contains(name))
                {
                    walk.unknown
                        .entry(reader)
                        .or_insert_with(|| "template_columns".into());
                } else if a.partly_stated(&reader) {
                    // a column that was not stated may read it
                    walk.unknown
                        .entry(reader)
                        .or_insert_with(|| crate::analysis::NOT_STATED.into());
                } else if let Some(words) = a.script_reads.get(&reader).and_then(|m| m.get(name)) {
                    if words
                        .as_ref()
                        .is_none_or(|w| w.iter().any(|x| wanted.contains(x)))
                    {
                        walk.unknown
                            .entry(reader)
                            .or_insert_with(|| "script_columns".into());
                    }
                }
                continue;
            }
            let feeds: BTreeSet<ColumnRef> = refs
                .iter()
                .flat_map(|r| {
                    reverse_hops(
                        &ColumnRef::with_path(name, r.column.clone(), fields.to_vec()),
                        &a.reverse,
                        &index,
                        &a.records,
                    )
                })
                .filter(|c| c.table == reader)
                .collect();
            let columns: Vec<String> = refs
                .iter()
                .map(|r| r.column.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let shown = columns.join(", ");
            let (severity, reason) = if kind == ChangeKind::ChangeExpression {
                if feeds.is_empty() || deciding(&reader, &refs) || a.partly_stated(&reader) {
                    let d = walk
                        .rows_changed
                        .get(&reader)
                        .copied()
                        .unwrap_or(distance)
                        .min(distance);
                    walk.rows_changed.insert(reader.clone(), d);
                }
                if feeds.is_empty() {
                    (
                        Severity::MayChangeBehavior,
                        format!("filters, joins, groups or orders on {name}.{shown}"),
                    )
                } else {
                    let outs: Vec<String> = feeds.iter().map(|c| c.dotted()).collect();
                    (
                        Severity::ChangesValues,
                        format!("computes {} from {name}.{shown}", outs.join(", ")),
                    )
                }
            } else if feeds.is_empty() {
                (
                    Severity::Breaks,
                    format!("uses {name}.{shown} in a filter, join, grouping or ordering"),
                )
            } else {
                (
                    Severity::Breaks,
                    format!("reads {name}.{shown} into its output"),
                )
            };
            let via = if feeds.is_empty() {
                Via::ConditionOnly
            } else {
                Via::OutputColumn
            };
            walk.note(&reader, severity, via, distance, columns, reason, name);
            reached.extend(feeds.into_iter().map(|c| (c.table, c.column, c.path)));
        }
        reached
    };

    match (kind, &column) {
        (ChangeKind::DropTable, _) | (_, None) => {
            for name in &names {
                visit(&mut walk, name, None, 1, &[]);
            }
        }
        (ChangeKind::ChangeExpression, Some(col)) => {
            let mut seen: BTreeSet<(String, String, Vec<String>)> = BTreeSet::new();
            let mut queue: VecDeque<(String, String, Vec<String>, usize)> = names
                .iter()
                .map(|n| (n.clone(), col.clone(), path.clone(), 1))
                .collect();
            while let Some((name, c, fields, distance)) = queue.pop_front() {
                if !seen.insert((name.clone(), c.to_lowercase(), fields.clone())) {
                    continue;
                }
                for (t, nc, nf) in visit(
                    &mut walk,
                    &name,
                    Some(std::slice::from_ref(&c)),
                    distance,
                    &fields,
                ) {
                    queue.push_back((t, nc, nf, distance + 1));
                }
            }
            // a model whose rows may change can change everything downstream of it
            let mut pending: VecDeque<(String, usize)> = {
                let mut items: Vec<(String, usize)> = walk
                    .rows_changed
                    .iter()
                    .map(|(k, v)| (k.clone(), *v))
                    .collect();
                items.sort_by(|x, y| x.1.cmp(&y.1).then(x.0.cmp(&y.0)));
                items.into()
            };
            while let Some((model, distance)) = pending.pop_front() {
                for reader in downstream.get(&model).cloned().unwrap_or_default() {
                    if walk.rows_changed.contains_key(&reader) || reader == model {
                        continue;
                    }
                    walk.rows_changed.insert(reader.clone(), distance + 1);
                    if let Some(problem) = reader_problem(&reader) {
                        walk.unknown.entry(reader).or_insert(problem);
                        continue;
                    }
                    walk.note(
                        &reader,
                        Severity::MayChangeBehavior,
                        Via::ModelDependency,
                        distance + 1,
                        Vec::new(),
                        format!("reads {model}, whose rows may change"),
                        &model,
                    );
                    pending.push_back((reader, distance + 1));
                }
            }
        }
        (_, Some(col)) => {
            for name in &names {
                visit(&mut walk, name, Some(std::slice::from_ref(col)), 1, &path);
            }
        }
    }
    if kind != ChangeKind::ChangeExpression {
        let mut pending: VecDeque<(String, usize)> = walk
            .affected
            .values()
            .map(|m| (m.model.clone(), m.distance))
            .collect();
        let mut seen: BTreeSet<String> = walk.affected.keys().cloned().collect();
        while let Some((model, distance)) = pending.pop_front() {
            for reader in downstream.get(&model).cloned().unwrap_or_default() {
                if seen.insert(reader.clone()) {
                    walk.note(
                        &reader,
                        Severity::BreaksIndirectly,
                        Via::ModelDependency,
                        distance + 1,
                        Vec::new(),
                        format!("reads {model}, which breaks"),
                        &model,
                    );
                    pending.push_back((reader, distance + 1));
                }
            }
        }
    }
    // anything downstream of an unreadable reader is unknown too
    let mut pending: VecDeque<String> = walk.unknown.keys().cloned().collect();
    while let Some(model) = pending.pop_front() {
        for reader in downstream.get(&model).cloned().unwrap_or_default() {
            if !walk.unknown.contains_key(&reader) && !walk.affected.contains_key(&reader) {
                walk.unknown
                    .insert(reader.clone(), "downstream_of_unknown_reader".into());
                pending.push_back(reader);
            }
        }
    }
    let mut downstream_reports = BTreeMap::new();
    if !reports.declarations().is_empty() {
        downstream_reports.extend(
            walk.unknown
                .keys()
                .map(|model| (model.to_ascii_lowercase(), ReportEffect::PossiblyAffected)),
        );
        downstream_reports.extend(walk.affected.values().map(|affected| {
            let effect = if matches!(
                affected.severity,
                Severity::Breaks | Severity::BreaksIndirectly
            ) {
                ReportEffect::Affected
            } else {
                ReportEffect::PossiblyAffected
            };
            (affected.model.to_ascii_lowercase(), effect)
        }));
    }
    let report_impact = reports.impacts(&report_table, report_column, &downstream_reports);

    // Record project-wide analysis gaps without treating them as paths to imported reports.
    for (model, c) in &codes {
        if model.is_empty() || walk.affected.contains_key(*model) {
            continue;
        }
        if c.contains("unknown_reads") {
            walk.unknown
                .entry(model.to_string())
                .or_insert_with(|| "unknown_reads".into());
        } else if c.contains("unresolved_template") {
            walk.unknown
                .entry(model.to_string())
                .or_insert_with(|| "unresolved_template".into());
        } else if c.contains("table_function_unread") {
            walk.unknown
                .entry(model.to_string())
                .or_insert_with(|| "table_function_unread".into());
        }
    }
    walk.unknown.remove(&table);

    // job history
    let mut observed_found: BTreeMap<String, ObservedReader> = BTreeMap::new();
    let observed_checked = !observed.is_empty();
    if observed_checked {
        let graph = build_query_graph(pipeline, observed, &GraphOptions::default());
        let mut only_observed: BTreeMap<String, Vec<&crate::graph::GraphEdge>> = BTreeMap::new();
        for edge in &graph.edges {
            if edge.observed && !(edge.declared || edge.parsed) {
                only_observed
                    .entry(edge.upstream.clone())
                    .or_default()
                    .push(edge);
            }
        }
        let key_of = |id: &str| {
            graph
                .node(id)
                .map(|n| n.key.clone())
                .unwrap_or_else(|| id.to_string())
        };
        let effect = if kind == ChangeKind::ChangeExpression {
            "may_change"
        } else {
            "may_break"
        };
        let mut queue: VecDeque<(String, usize)> = VecDeque::from([(table.clone(), 0)]);
        queue.extend(
            walk.affected
                .values()
                .map(|m| (m.model.clone(), m.distance)),
        );
        let mut visited = BTreeSet::new();
        while let Some((name, distance)) = queue.pop_front() {
            if !visited.insert(name.to_lowercase()) {
                continue;
            }
            let mut edges = only_observed
                .get(&name.to_lowercase())
                .cloned()
                .unwrap_or_default();
            edges.sort_by(|x, y| x.downstream.cmp(&y.downstream));
            for edge in edges {
                let reader = key_of(&edge.downstream);
                if reader.eq_ignore_ascii_case(&table)
                    || walk.affected.contains_key(&reader)
                    || walk.unknown.contains_key(&reader)
                {
                    continue;
                }
                let found = ObservedReader {
                    model: reader.clone(),
                    effect: effect.into(),
                    via: name.clone(),
                    distance: distance + 1,
                    last_seen: edge.last_seen.clone(),
                    confidence: edge.confidence,
                    observed_count: edge.observed_count,
                    owned: true,
                };
                let better = match observed_found.get(&reader) {
                    None => true,
                    Some(old) => {
                        found.distance < old.distance
                            || (found.distance == old.distance
                                && found.last_seen.as_deref().unwrap_or("")
                                    > old.last_seen.as_deref().unwrap_or(""))
                    }
                };
                if better {
                    observed_found.insert(reader.clone(), found);
                }
                queue.push_back((reader, distance + 1));
            }
        }
    }

    let in_scope = |m: &str| options.scope.as_ref().is_none_or(|s| s.contains(m));
    let is_owned = |m: &str| {
        let outside = |m: &crate::Model| !m.fetched_from.is_empty();
        options.owned.as_ref().is_none_or(|s| s.contains(m))
            && !pipeline.models.get(m).is_some_and(outside)
    };
    let all: BTreeSet<String> = walk
        .affected
        .keys()
        .chain(walk.unknown.keys())
        .chain(observed_found.keys())
        .cloned()
        .collect();
    let mut affected: Vec<AffectedModel> = walk
        .affected
        .into_values()
        .filter(|m| in_scope(&m.model))
        .map(|mut m| {
            m.owned = is_owned(&m.model);
            m
        })
        .collect();
    affected.sort_by(|x, y| x.distance.cmp(&y.distance).then(x.model.cmp(&y.model)));
    let unknown: Vec<UnknownReader> = walk
        .unknown
        .into_iter()
        .filter(|(m, _)| in_scope(m))
        .map(|(model, reason)| UnknownReader {
            owned: is_owned(&model),
            model,
            reason,
        })
        .collect();
    let mut observed_list: Vec<ObservedReader> = observed_found
        .into_values()
        .filter(|o| in_scope(&o.model))
        .map(|mut o| {
            o.owned = is_owned(&o.model);
            o
        })
        .collect();
    observed_list.sort_by(|x, y| x.distance.cmp(&y.distance).then(x.model.cmp(&y.model)));
    let terminal =
        pipeline.models.contains_key(&table) && downstream.get(&table).is_none_or(|d| d.is_empty());
    let mut reasons = Vec::new();
    if !target_known {
        let candidates = pipeline.ambiguous_candidates(&report_table);
        if candidates.len() > 1 {
            reasons.push("ambiguous_target".to_string());
            reasons.push(format!("ambiguous_candidates: {}", candidates.join(", ")));
        } else {
            reasons.push("target_not_found".to_string());
        }
    }
    if !unknown.is_empty() {
        reasons.push("unknown_readers".into());
    }
    if report_impact
        .iter()
        .any(|read| read.effect == ReportEffect::PossiblyAffected)
    {
        reasons.push("possible_report_impact".into());
    }
    if !pipeline.completeness().view("impact") {
        reasons.push("analysis_gaps".into());
    }
    if terminal {
        reasons.push("terminal_output_may_be_read_outside_pipeline".into());
    }
    Ok(ChangeImpact {
        kind,
        target: label,
        target_known,
        affected,
        unknown,
        observed: observed_list,
        observed_checked,
        reports: report_impact,
        terminal,
        complete: reasons.is_empty(),
        incomplete_reasons: reasons,
        out_of_scope: all.iter().filter(|m| !in_scope(m)).count(),
        not_owned: all.iter().filter(|m| in_scope(m) && !is_owned(m)).count(),
        safe_to_delete: "unknown".into(),
        safe_to_delete_note: SAFE_TO_DELETE_NOTE.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_parse() {
        assert_eq!(
            ChangeKind::parse("drop_table").unwrap(),
            ChangeKind::DropTable
        );
        assert!(ChangeKind::parse("nope").is_err());
        assert!(ChangeKind::DropColumn.needs_column());
        assert_eq!(
            serde_json::to_value(Severity::MayChangeBehavior).unwrap(),
            "may_change_behavior"
        );
        assert_eq!(
            serde_json::to_value(Severity::BreaksIndirectly).unwrap(),
            "breaks_indirectly"
        );
    }
}
