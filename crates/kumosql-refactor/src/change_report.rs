//! Semantic change report: behavior, cost and blast radius side by side.
//!
//! Two project snapshots (base and head) are compared model by model. Each changed model carries:
//!
//! * `verification`: the rewrite verifier's evidence label, on the raw file text where it exists;
//!   a model whose text is unchanged but whose resolved output contract moved (a source schema
//!   changed under a `SELECT *`) is `unproven`, never `unchanged`;
//! * `definition_changed`: the execution-relevant parts besides the full-refresh query that
//!   changed, by name ([`definition_changes`]): `disabled`, the operations, and for an incremental
//!   table its incremental query and operations, merge key and update partition filter. The
//!   comparison reads the loaded models, so it works the same for SQLX projects, compiled graphs
//!   and in-memory files. When any part changed, a proof about the query text is never reported
//!   as verification: the label is `unproven` and the reason names the parts, never their SQL;
//! * `cost`: caller-supplied figures only (`unavailable` when none are given);
//! * `cost_estimate` (only with cost inputs): the bytes, slot time and money of the model's query
//!   before and after, each with its source or the input that is missing
//!   ([`kumosql_analysis::cost`]);
//! * `consumers`: transitive readers from the query graph, `complete: false` whenever the graph has
//!   gaps;
//! * `class` and `class_evidence`: one of `config_only`, `refactor`, `behavior_change` and
//!   `unclassified` per modified model, with the evidence ([`classes`]);
//! * `overlaps` (advisory): existing tables that already provide the same attributes.
//!
//! Nothing here needs credentials or network access, and a failure in one model becomes a
//! diagnostic, not a failed report.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::AtomicUsize;

use kumosql_analysis::overlap::{mark_retiring, unavailable_section, OverlapChecker};
use kumosql_pipeline::{
    build_query_graph, AssertionClaimKind, Confidence, ExecutionPathKind, GraphOptions, Model,
    ModelKind, Pipeline,
};
use kumosql_prover::{Resolution, ResolutionKind, UnknownReasonCode, VerdictReason};
use kumosql_rewrite::verify_rewrite;
use serde_json::{json, Map, Value};

use crate::catalogs::Owned;
use crate::consumer_usage::{table_key, ConsumerUsage};

mod classes;
pub use classes::CLASSES;
use classes::{classify, config_only, count, redact_unknown_reason, Facts, ProofSummary};

pub const COST_BASES: &[&str] = &["measured", "estimate", "upper_bound"];
pub const PARSE_CODES: &[&str] = &[
    "parse_error",
    "no_query",
    "qualify_error",
    "sqlx_parse_error",
    "unsupported_ref",
];
/// Only the first changed models are compared for overlaps.
pub const MAX_COMPARED_MODELS: usize = 25;

fn display(model: &Model) -> String {
    let t = &model.target;
    let short = [&t.schema, &t.name]
        .iter()
        .filter(|p| !p.is_empty())
        .map(|p| p.as_str())
        .collect::<Vec<_>>()
        .join(".");
    if !short.is_empty() {
        return short;
    }
    let key = model.key();
    if !key.is_empty() {
        return key;
    }
    model.path.clone().unwrap_or_default()
}

/// A file of a snapshot as read from its texts or its folder, when it can be read.
fn read_file(
    root: Option<&Path>,
    texts: Option<&BTreeMap<String, String>>,
    path: &str,
) -> Option<String> {
    if let Some(text) = texts.and_then(|t| t.get(path)) {
        return Some(text.clone());
    }
    let root = root?;
    kumosql_core::fs_paths::read_to_string(root.join(path)).ok()
}

/// The model's file as read from the snapshot, when it can be read.
fn file_text(
    root: Option<&Path>,
    texts: Option<&BTreeMap<String, String>>,
    model: &Model,
) -> Option<String> {
    read_file(root, texts, model.path.as_deref()?)
}

/// The project-relative file a model came from: the loader's source path, else the model's own.
fn source_file(pipeline: &Pipeline, key: &str, model: &Model) -> Option<String> {
    pipeline
        .source_paths
        .get(key)
        .cloned()
        .or_else(|| model.path.clone())
        .map(|p| p.replace('\\', "/"))
}

/// The text of `model` the verifier reads: the raw file where it exists, so template syntax is
/// masked by the verifier itself. A model whose definition came from a compiled graph
/// (`Pipeline::compiled_keys`) already holds its fully compiled SQL in `model.sql`; its `.sqlx`
/// file still holds template syntax, so it is never re-read.
fn raw_text(
    pipeline: &Pipeline,
    key: &str,
    root: Option<&Path>,
    texts: Option<&BTreeMap<String, String>>,
    model: &Model,
) -> String {
    if pipeline.compiled_keys.contains(key) {
        return model.sql.clone();
    }
    file_text(root, texts, model).unwrap_or_else(|| model.sql.clone())
}

/// The 1-based line of `after` where it first differs from `before`: the first line that is
/// not the same, or the line after the last one of `after` when it only lost lines (then
/// clamped to its last line). Line endings do not count as a difference.
fn first_changed_line(before: &str, after: &str) -> u32 {
    let mut old = before.lines();
    let mut line = 0u32;
    for new in after.lines() {
        line += 1;
        if old.next() != Some(new) {
            return line;
        }
    }
    line.max(1)
}

/// Parts of a model other than its full-refresh query whose change can alter what it materializes
/// or whether it runs, by name (never the SQL itself):
///
/// * `kind`, `disabled` (a literal `disabled`, or one that is computed);
/// * `pre_operations`, `post_operations` (full refresh);
/// * for an incremental table, its incremental run ([`kumosql_pipeline::IncrementalExecution`]):
///   `incremental_query`, `incremental_pre_operations`, `incremental_post_operations`,
///   `merge_key`, `update_partition_filter` and `incremental_settings` (settings the loader could
///   not read);
/// * `dependencies`, `constraints` (`nonNull` and asserted unique keys).
pub fn definition_changes(old: &Model, new: &Model) -> Vec<&'static str> {
    let mut changed = Vec::new();
    if old.kind != new.kind {
        changed.push("kind");
    }
    let disabled = |m: &Model| (m.disabled, m.assertion_scope.model_disabled);
    if disabled(old) != disabled(new) {
        changed.push("disabled");
    }
    let trimmed = |items: &[String]| {
        items
            .iter()
            .map(|t| t.trim().to_string())
            .collect::<Vec<_>>()
    };
    if trimmed(&old.pre_operations) != trimmed(&new.pre_operations) {
        changed.push("pre_operations");
    }
    if trimmed(&old.post_operations) != trimmed(&new.post_operations) {
        changed.push("post_operations");
    }
    fn incremental_path(m: &Model) -> Option<kumosql_pipeline::ExecutionPath<'_>> {
        m.execution_paths()
            .into_iter()
            .find(|p| p.kind == ExecutionPathKind::Incremental)
    }
    if let (Some(a), Some(b)) = (incremental_path(old), incremental_path(new)) {
        if a.query.trim() != b.query.trim() {
            changed.push("incremental_query");
        }
        if trimmed(a.pre_operations) != trimmed(b.pre_operations) {
            changed.push("incremental_pre_operations");
        }
        if trimmed(a.post_operations) != trimmed(b.post_operations) {
            changed.push("incremental_post_operations");
        }
    }
    let run = |m: &Model| m.incremental_execution.clone().unwrap_or_default();
    let (a, b) = (run(old), run(new));
    if a.merge_key != b.merge_key {
        changed.push("merge_key");
    }
    let filter = |r: &kumosql_pipeline::IncrementalExecution| {
        r.update_partition_filter
            .as_deref()
            .map(|f| f.trim().to_string())
    };
    if filter(&a) != filter(&b) {
        changed.push("update_partition_filter");
    }
    if a.unread != b.unread {
        changed.push("incremental_settings");
    }
    let deps = |m: &Model| {
        m.dependencies
            .iter()
            .map(|d| d.key())
            .collect::<BTreeSet<_>>()
    };
    if deps(old) != deps(new) {
        changed.push("dependencies");
    }
    // The merge key is in `unique_keys` too; a change of it alone is `merge_key`, not a constraint.
    let constraints = |m: &Model| {
        let merge = m.incremental_execution.as_ref().map(|r| &r.merge_key);
        let asserted = |k: &Vec<String>| {
            m.assertion_unique_keys.contains(k)
                || m.assertion_scope.claims.iter().any(|c| {
                    matches!(
                        c.kind,
                        AssertionClaimKind::UniqueKey | AssertionClaimKind::UniqueKeys
                    ) && &c.columns == k
                })
        };
        (
            m.non_null.iter().cloned().collect::<BTreeSet<_>>(),
            m.unique_keys
                .iter()
                .filter(|k| Some(*k) != merge || asserted(k))
                .cloned()
                .collect::<BTreeSet<_>>(),
        )
    };
    if constraints(old) != constraints(new) {
        changed.push("constraints");
    }
    changed
}

/// `{"basis": "unavailable", "missing_input": ...}`: the cost is unavailable and says which input
/// would make it available.
fn unavailable_cost(missing_input: &str) -> Value {
    json!({"basis": "unavailable", "missing_input": missing_input})
}

/// Why the effect of a change that leaves the query text alone (or changes it together with the
/// execution settings or the resolved output) is not verified.
fn unverified_definition(delta: &Map<String, Value>, definition: &[&str]) -> VerdictReason {
    let mut parts: Vec<String> = Vec::new();
    if !delta.is_empty() {
        parts.push("resolved output".to_string());
    }
    parts.extend(definition.iter().map(|d| d.to_string()));
    VerdictReason::new(
        UnknownReasonCode::StatementMismatch,
        format!("changed: {}", parts.join(", ")),
        Resolution {
            kind: ResolutionKind::ProverRule,
            detail: "the proof compares query text only: a change to execution settings or to the resolved output needs its own equivalence rule, or a check on data".into(),
            rule_family: Some("execution settings and resolved output".into()),
        },
    )
}

/// A model with only one snapshot cannot be compared.
fn no_comparison(detail: &str) -> VerdictReason {
    VerdictReason::new(
        UnknownReasonCode::InvalidRequest,
        "one snapshot only",
        Resolution {
            kind: ResolutionKind::ReviseInput,
            detail: detail.into(),
            rule_family: None,
        },
    )
}

/// Validate one caller-supplied cost entry; absent input reads as unavailable.
pub fn normalize_cost(entry: Option<&Value>) -> Result<Value, String> {
    let Some(entry) = entry.filter(|e| crate::util::truthy(e)) else {
        return Ok(unavailable_cost(
            "no cost figures were supplied for this model: pass an entry with a basis (measured, estimate or upper_bound) and a before and an after figure",
        ));
    };
    let basis = entry.get("basis").and_then(Value::as_str);
    let Some(basis) = basis.filter(|b| COST_BASES.contains(b)) else {
        return Err(format!(
            "cost basis must be one of {}, got {}",
            COST_BASES.join(", "),
            entry
                .get("basis")
                .map(Value::to_string)
                .unwrap_or_else(|| "None".into())
        ));
    };
    let mut out = Map::new();
    out.insert("basis".into(), json!(basis));
    for key in ["before", "after"] {
        match entry.get(key) {
            None | Some(Value::Null) => {}
            Some(Value::Number(n)) => {
                out.insert(key.into(), Value::Number(n.clone()));
            }
            Some(_) => return Err(format!("cost {key} must be a number")),
        }
    }
    if !out.contains_key("before") && !out.contains_key("after") {
        return Ok(unavailable_cost(
            "the cost entry names a basis but gives neither a before nor an after figure",
        ));
    }
    Ok(Value::Object(out))
}

/// Reader closure over one pipeline's query graph.
struct Consumers {
    ids: BTreeMap<String, String>,
    names: BTreeMap<String, String>,
    /// The ids of the assertions: they read tables but are listed apart from the models.
    assertions: BTreeSet<String>,
    readers: BTreeMap<String, BTreeSet<String>>,
    low: BTreeSet<String>,
    /// What makes every answer incomplete: reason code -> the actions it concerns (display
    /// names), empty when it concerns the graph as a whole.
    gaps: BTreeMap<String, BTreeSet<String>>,
}

/// Whether `pipeline` reads the tables of the action `asset` from a compiled graph's dependencies:
/// the action came from the graph and the graph lists what it depends on. A failure to parse its
/// SQL then leaves its readers and its reads known, so it does not make an answer incomplete.
fn reads_declared_by_graph(pipeline: &Pipeline, asset: &str) -> bool {
    let key = if pipeline.models.contains_key(asset) {
        Some(asset.to_string())
    } else {
        pipeline.resolve(asset)
    };
    key.is_some_and(|key| {
        pipeline.compiled_keys.contains(&key)
            && pipeline
                .models
                .get(&key)
                .is_some_and(|m| !m.dependencies.is_empty())
    })
}

impl Consumers {
    fn new(pipeline: &Pipeline) -> Self {
        let graph = build_query_graph(pipeline, &[], &GraphOptions::default());
        let mut ids = BTreeMap::new();
        let mut names = BTreeMap::new();
        let mut assertions = BTreeSet::new();
        for (key, model) in &pipeline.models {
            let id = key.to_lowercase();
            names.insert(id.clone(), display(model));
            if model.kind == ModelKind::Assertion {
                assertions.insert(id.clone());
            }
            ids.insert(key.clone(), id);
        }
        let mut readers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut low = BTreeSet::new();
        for edge in &graph.edges {
            readers
                .entry(edge.upstream.clone())
                .or_default()
                .insert(edge.downstream.clone());
            if edge.confidence == Confidence::Low {
                low.insert(edge.downstream.clone());
            }
        }
        let mut gaps: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        // the action a diagnostic concerns, by its display name
        let shown = |asset: &str| -> Option<String> {
            if asset.is_empty() {
                return None;
            }
            let key = if pipeline.models.contains_key(asset) {
                Some(asset.to_string())
            } else {
                pipeline.resolve(asset)
            };
            Some(
                key.and_then(|k| names.get(&k.to_lowercase()).cloned())
                    .unwrap_or_else(|| asset.to_string()),
            )
        };
        // a failure to read one action's SQL is a gap only where its reads are not declared by a
        // compiled graph's dependencies
        for diagnostic in pipeline.all_diagnostics() {
            if PARSE_CODES.contains(&diagnostic.code.as_str())
                && !reads_declared_by_graph(pipeline, &diagnostic.model)
            {
                gaps.entry(diagnostic.code.clone())
                    .or_default()
                    .extend(shown(&diagnostic.model));
            }
        }
        for gap in pipeline.completeness().blocking() {
            if gap.effect.iter().any(|e| e == "impact")
                && !(PARSE_CODES.contains(&gap.code.as_str())
                    && reads_declared_by_graph(pipeline, &gap.asset))
            {
                gaps.entry(gap.code.clone())
                    .or_default()
                    .extend(shown(&gap.asset));
            }
        }
        if graph.unresolved_observation_count > 0 {
            gaps.entry("unresolved_observed_reads".into()).or_default();
        }
        if graph.unattributed_observation_count > 0 {
            gaps.entry("unattributed_observed_reads".into())
                .or_default();
        }
        Consumers {
            ids,
            names,
            assertions,
            readers,
            low,
            gaps,
        }
    }

    /// `{"models", "assertions", "complete", "incomplete_reasons"}`: the transitive readers of
    /// `key` (models and assertions apart, sorted), and when the list may miss a reader, why:
    /// reason codes with the actions they concern, sorted, never SQL.
    fn of(&self, key: &str) -> Value {
        let start = self.ids.get(key);
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut stack: Vec<String> = start.into_iter().cloned().collect();
        while let Some(node) = stack.pop() {
            for next in self.readers.get(&node).into_iter().flatten() {
                if seen.insert(next.clone()) {
                    stack.push(next.clone());
                }
            }
        }
        let name = |id: &String| self.names.get(id).cloned().unwrap_or_else(|| id.clone());
        let mut reasons = self.gaps.clone();
        let low: BTreeSet<String> = seen.intersection(&self.low).map(name).collect();
        if !low.is_empty() {
            reasons.insert("low_confidence_edge".into(), low);
        }
        if start.is_none() {
            reasons.insert("unknown_model".into(), BTreeSet::from([key.to_string()]));
        }
        let (assertions, models): (Vec<&String>, Vec<&String>) =
            seen.iter().partition(|id| self.assertions.contains(*id));
        let sorted = |ids: Vec<&String>| -> Vec<String> {
            let mut names: Vec<String> = ids.into_iter().map(name).collect();
            names.sort();
            names
        };
        json!({
            "models": sorted(models),
            "assertions": sorted(assertions),
            "complete": reasons.is_empty(),
            "incomplete_reasons": reasons
                .into_iter()
                .map(|(code, affected)| json!({"code": code, "affected": affected}))
                .collect::<Vec<_>>(),
        })
    }
}

/// A model's resolved output contract: columns, one-hop lineage and tables read.
fn contract(pipeline: &Pipeline, key: &str) -> Value {
    let mut lineage = Map::new();
    for (column, record) in pipeline.explain_lineage() {
        if column.table != key {
            continue;
        }
        let sources: BTreeSet<String> = record
            .sources
            .iter()
            .map(|s| format!("{}.{}", s.table, s.dotted()))
            .collect();
        let status = serde_json::to_value(record.status).unwrap_or(Value::Null);
        lineage.insert(column.dotted(), json!([status, sources]));
    }
    let reads: Vec<String> = pipeline
        .table_reads()
        .get(key)
        .map(|r| r.iter().cloned().collect())
        .unwrap_or_default();
    json!({"columns": pipeline.output_columns(key), "lineage": lineage, "reads": reads})
}

/// What differs between two models' resolved contracts; empty when nothing does.
pub fn contract_delta(old: &Value, new: &Value) -> Map<String, Value> {
    let mut delta = Map::new();
    let list = |v: &Value| -> Vec<String> {
        v.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let (old_cols, new_cols) = (list(&old["columns"]), list(&new["columns"]));
    if old_cols != new_cols {
        let added: Vec<&String> = new_cols.iter().filter(|c| !old_cols.contains(c)).collect();
        let removed: Vec<&String> = old_cols.iter().filter(|c| !new_cols.contains(c)).collect();
        if added.is_empty() && removed.is_empty() {
            delta.insert("columns_reordered".into(), json!(true));
        }
        delta.insert("columns_added".into(), json!(added));
        delta.insert("columns_removed".into(), json!(removed));
    }
    let empty = Map::new();
    let old_lin = old["lineage"].as_object().unwrap_or(&empty);
    let new_lin = new["lineage"].as_object().unwrap_or(&empty);
    let moved: Vec<&String> = old_lin
        .iter()
        .filter(|(c, v)| new_lin.get(*c).is_some_and(|n| n != *v))
        .map(|(c, _)| c)
        .collect();
    if !moved.is_empty() {
        delta.insert("lineage_changed".into(), json!(moved));
    }
    let (old_reads, new_reads): (BTreeSet<String>, BTreeSet<String>) = (
        list(&old["reads"]).into_iter().collect(),
        list(&new["reads"]).into_iter().collect(),
    );
    if old_reads != new_reads {
        delta.insert(
            "reads_added".into(),
            json!(new_reads.difference(&old_reads).collect::<Vec<_>>()),
        );
        delta.insert(
            "reads_removed".into(),
            json!(old_reads.difference(&new_reads).collect::<Vec<_>>()),
        );
    }
    delta
}

fn delta_reason(delta: &Map<String, Value>) -> String {
    let mut parts = Vec::new();
    for (key, text) in [
        ("columns_added", "output columns added"),
        ("columns_removed", "output columns removed"),
        ("lineage_changed", "column lineage changed for"),
        ("reads_added", "now reads"),
        ("reads_removed", "no longer reads"),
    ] {
        if let Some(items) = delta
            .get(key)
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            let names: Vec<String> = items.iter().map(crate::util::py_str).collect();
            parts.push(format!("{text} {}", names.join(", ")));
        }
    }
    if delta.get("columns_reordered") == Some(&json!(true)) {
        parts.push("output column order changed".into());
    }
    parts.join("; ")
}

/// The changed parts by name, `disabled` with its direction. Never the SQL of a part.
fn describe_definition(definition: &[&str], new: &Model) -> String {
    definition
        .iter()
        .map(|part| match *part {
            "disabled" if new.disabled => "disabled (Dataform no longer runs it)".to_string(),
            "disabled" if !new.assertion_scope.model_disabled.is_enabled() => {
                "disabled (now computed, so whether Dataform runs it is not known)".to_string()
            }
            "disabled" => "disabled (Dataform runs it again)".to_string(),
            other => other.to_string(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn unchanged_text_reason(delta: &Map<String, Value>, definition: &[&str], new: &Model) -> String {
    let mut parts = Vec::new();
    if !delta.is_empty() {
        parts.push(format!(
            "its resolved output changed: {}",
            delta_reason(delta)
        ));
    }
    if !definition.is_empty() {
        parts.push(format!(
            "{} changed; the effect is not verified",
            describe_definition(definition, new)
        ));
    }
    format!("model text is unchanged but {}", parts.join("; "))
}

/// Options of [`build_change_report`].
#[derive(Debug, Clone, Default)]
pub struct ReportOptions<'a> {
    pub base_root: Option<&'a Path>,
    pub head_root: Option<&'a Path>,
    /// The text of each file by path relative to the project folder, for a snapshot read from
    /// memory (a git revision) instead of a folder; tried before the root.
    pub base_texts: Option<&'a BTreeMap<String, String>>,
    pub head_texts: Option<&'a BTreeMap<String, String>>,
    /// `schema.name` -> `{basis, before?, after?}`.
    pub costs: BTreeMap<String, Value>,
    pub title: Option<String>,
    pub base_label: Option<String>,
    pub head_label: Option<String>,
    pub generated_at: Option<String>,
    /// Model keys the overlap comparison may consider (a scope's models).
    pub scope: Option<BTreeSet<String>>,
    /// `(base, head)` ownership by the active catalogs.
    pub owned: Option<(Owned, Owned)>,
    /// Attach the advisory "already done elsewhere" section (default on).
    pub skip_overlaps: bool,
    /// Estimate each changed model's bytes, slot time and money before and after (`cost_estimate`)
    /// from statistics, dry-run bytes and rates; absent: no `cost_estimate` member.
    pub cost_inputs: Option<&'a kumosql_analysis::cost::CostContext>,
    /// Add `except_when` to unproven query rewrites (runs a search per model).
    pub explain_differences: bool,
    /// Readers outside the project (BI workbooks, scheduled jobs, warehouse readers): each change
    /// lists the ones it reaches as `external_consumers`, and the report lists those that read a
    /// table neither snapshot has as `unmatched_external_consumers`.
    pub usage: Option<&'a ConsumerUsage>,
    /// Counts every run of the equivalence prover and of the difference search, so a test can show
    /// that a change (a config-only one) never reached them.
    pub prover_runs: Option<&'a AtomicUsize>,
}

/// The line of the changed model's file to point a reviewer at (see [`first_changed_line`]): only
/// when the files of both snapshots could be read.
fn source_line(
    options: &ReportOptions<'_>,
    before: Option<&str>,
    after: Option<&str>,
) -> Option<u32> {
    let after = read_file(options.head_root, options.head_texts, after?)?;
    match before {
        Some(path) => {
            let before = read_file(options.base_root, options.base_texts, path)?;
            Some(first_changed_line(&before, &after))
        }
        None => Some(1),
    }
}

/// The files whose actions could not all be read, each with its side (`base` or `head`). A change
/// to what makes those actions would go unsaid, so a comparison must name them. Empty when the
/// JavaScript and the settings of both sides are the same.
pub fn unread_definition_files<'a>(
    base: &'a Pipeline,
    head: &'a Pipeline,
) -> Vec<(&'static str, &'a str)> {
    let same_support = !base.support_digest.is_empty()
        && base.support_digest == head.support_digest
        && !head.reads_unlisted_files;
    if same_support {
        return Vec::new();
    }
    [("base", base), ("head", head)]
        .into_iter()
        .flat_map(|(side, pipeline)| {
            pipeline
                .unread_definitions
                .iter()
                .map(move |path| (side, path.as_str()))
        })
        .collect()
}

/// Compare two pipelines and return the `report` payload. Models are matched by key, so a rename is
/// a removal plus an addition.
pub fn build_change_report(base: &Pipeline, head: &Pipeline, options: &ReportOptions<'_>) -> Value {
    let mut diagnostics: Vec<Value> = Vec::new();
    let mut changes: Vec<Value> = Vec::new();
    let mut consumers: BTreeMap<&str, Consumers> = BTreeMap::new();
    let mut compare: Vec<(usize, String)> = Vec::new();
    // each side reads partition columns from its own models
    let cost_contexts = options.cost_inputs.map(|ctx| {
        (
            ctx.clone().with_partition_hints(base),
            ctx.clone().with_partition_hints(head),
        )
    });
    let keys: BTreeSet<&String> = base.models.keys().chain(head.models.keys()).collect();
    // What was not evaluated may differ although every text compared below is the same, unless
    // the two folders are byte for byte the same.
    let identical_files = !base.input_digest.is_empty()
        && base.input_digest == head.input_digest
        && !head.reads_unlisted_files;
    let unread = if identical_files {
        BTreeMap::new()
    } else {
        let mut unread = base.unread_closure(&|_| false);
        unread.extend(head.unread_closure(&|_| false));
        unread
    };
    let mut surfaces = 0;
    for key in keys {
        let old = base.models.get(key);
        let new = head.models.get(key);
        // a view outside the project joins a snapshot with the tables it reads: no change made it
        if matches!((old, new), (Some(one), None) | (None, Some(one)) if !one.fetched_from.is_empty())
        {
            continue;
        }
        let name = display(new.or(old).expect("in one snapshot"));
        let mut kind = "modified";
        let mut delta = Map::new();
        let mut texts: Option<(String, String)> = None;
        let mut definition: Vec<&str> = Vec::new();
        let mut verification: Value;
        let mut unknown: Option<VerdictReason>;
        let readers: Value;
        // what the class is read from (see [`classes`]); only a modified model has one
        let mut config: Option<Vec<&'static str>> = None;
        let mut proof: Option<ProofSummary> = None;
        let mut diff: Option<classes::QueryDiff> = None;
        let mut surface: Option<kumosql_prover::DifferenceSurface> = None;
        // the text and the execution settings are unchanged: only the resolved output moved
        let mut contract_only = false;
        match (old, new) {
            (Some(old), Some(new)) => {
                let before = raw_text(base, key, options.base_root, options.base_texts, old);
                let after = raw_text(head, key, options.head_root, options.head_texts, new);
                delta = contract_delta(&contract(base, key), &contract(head, key));
                definition = definition_changes(old, new);
                config = config_only(old, new, &delta, &definition);
                if before == after
                    && delta.is_empty()
                    && definition.is_empty()
                    && classes::config_changes(old, new).is_empty()
                    && !unread.contains_key(key)
                {
                    continue;
                }
                contract_only = before == after && definition.is_empty() && config.is_none();
                let mut v = if let Some(changed) = &config {
                    // nothing to prove: the query is identical after normalization
                    unknown = None;
                    json!({
                        "label": "unchanged",
                        "reason": format!("the query is identical after normalization; only {} changed", changed.join(", ")),
                        "checks": [],
                    })
                } else if before == after {
                    unknown = Some(unverified_definition(&delta, &definition));
                    json!({"label": "unproven", "reason": unchanged_text_reason(&delta, &definition, new), "checks": []})
                } else if old.is_query() && new.is_query() {
                    count(options.prover_runs);
                    let result = verify_rewrite(&before, &after, None);
                    proof = Some(ProofSummary::of(&result));
                    unknown = result.unknown_reason.clone();
                    let mut v = json!({
                        "label": result.status.as_str(), "reason": result.reason,
                        "checks": result.checks.iter().map(|c| c.to_json()).collect::<Vec<_>>(),
                    });
                    // the verifier compares the query text only: it says nothing about a changed
                    // execution setting (incremental run, operations, merge, disabled)
                    if !definition.is_empty()
                        && matches!(
                            result.status.as_str(),
                            "proven" | "planner_checked" | "unchanged"
                        )
                    {
                        unknown = Some(unverified_definition(&delta, &definition));
                        v["label"] = json!("unproven");
                        v["reason"] = json!(format!(
                            "query rewrite {}, but {} changed; the effect is not verified",
                            match result.status.as_str() {
                                "planner_checked" => "planner-checked",
                                "unchanged" => "unchanged",
                                _ => "proven",
                            },
                            describe_definition(&definition, new)
                        ));
                    }
                    v
                } else {
                    unknown = Some(VerdictReason::new(
                        UnknownReasonCode::UnsupportedSyntax,
                        "not a query model",
                        Resolution {
                            kind: ResolutionKind::ProverRule,
                            detail: "only query models are compared; a model of another type needs its own comparison rule".into(),
                            rule_family: Some("non-query model types".into()),
                        },
                    ));
                    json!({"label": "unproven", "reason": "not analyzed: not a query model", "checks": []})
                };
                let label = v["label"].as_str().unwrap_or("").to_string();
                if !delta.is_empty()
                    && before != after
                    && (label == "proven" || label == "planner_checked")
                {
                    // the proof compares the texts over one schema; here the schema moved too
                    unknown = Some(unverified_definition(&delta, &definition));
                    v["label"] = json!("unproven");
                    v["reason"] = json!(format!(
                        "resolved output changed between the snapshots: {}",
                        delta_reason(&delta)
                    ));
                }
                if before != after && old.is_query() && new.is_query() && config.is_none() {
                    texts = Some((before, after));
                }
                if config.is_none() {
                    diff = classes::query_diff(old, new);
                }
                verification = v;
                readers = consumers
                    .entry("head")
                    .or_insert_with(|| Consumers::new(head))
                    .of(key);
            }
            (None, Some(_)) => {
                kind = "added";
                unknown = Some(no_comparison("the model is new: supply the base snapshot that holds it, or review it as new code"));
                verification = json!({"label": "unproven", "reason": "new model; no baseline to compare", "checks": []});
                readers = consumers
                    .entry("head")
                    .or_insert_with(|| Consumers::new(head))
                    .of(key);
            }
            _ => {
                kind = "removed";
                unknown = Some(no_comparison(
                    "the model was removed: confirm its readers no longer need it",
                ));
                verification = json!({"label": "unproven", "reason": "model removed; its readers may break", "checks": []});
                readers = consumers
                    .entry("base")
                    .or_insert_with(|| Consumers::new(base))
                    .of(key);
            }
        }
        // nothing may call a model the same when what it computes was not read
        if let Some(why) = unread.get(key) {
            if matches!(
                verification["label"].as_str(),
                Some("unchanged" | "proven" | "planner_checked" | "unproven")
            ) && kind == "modified"
            {
                unknown = Some(VerdictReason::new(
                    UnknownReasonCode::MaskedTemplate,
                    why.clone(),
                    Resolution {
                        kind: ResolutionKind::CompiledGraph,
                        detail: "supply the compiled graph of each snapshot (--base-compiled and --head-compiled)".into(),
                        rule_family: None,
                    },
                ));
                verification = json!({"label": "unproven", "reason": format!("{why}, so what it computes and reads is not known; supply compiled graphs to check it"), "checks": []});
                config = None;
                proof = None;
                diff = None;
                texts = None;
            }
        }
        if let Some(reason) = unknown {
            if matches!(
                verification["label"].as_str(),
                Some("unproven" | "planner_checked")
            ) {
                let mut reason = reason.within(&format!("model {name}"));
                redact_unknown_reason(&mut reason);
                verification["unknown_reason"] = json!(reason);
            }
        }
        let cost = match normalize_cost(options.costs.get(&name)) {
            Ok(cost) => cost,
            Err(error) => {
                diagnostics.push(json!({"asset": name, "message": format!("ValueError: {error}")}));
                unavailable_cost(
                    "the supplied cost entry was rejected: fix it (see the diagnostic)",
                )
            }
        };
        let external = options
            .usage
            .map(|usage| {
                external_consumers(
                    usage,
                    &name,
                    kind,
                    contract_only.then_some(&delta),
                    &verification,
                    &readers,
                )
            })
            .unwrap_or_default();
        let mut change = json!({
            "model": name, "kind": kind, "verification": verification, "cost": cost, "consumers": readers,
        });
        // where to look: the model's file, and for a modified or added model the first line of
        // the file that changed (only when both files could be read, so the line is the source's
        // and never the compiled SQL's)
        let old_file = old.and_then(|m| source_file(base, key, m));
        let new_file = new.and_then(|m| source_file(head, key, m));
        if let Some(path) = new_file.as_ref().or(old_file.as_ref()) {
            change["file"] = json!(path);
            if new.is_some() {
                if let Some(line) = source_line(options, old_file.as_deref(), new_file.as_deref()) {
                    change["line"] = json!(line);
                }
            }
        }
        if let Some((before_ctx, after_ctx)) = &cost_contexts {
            let estimate =
                |ctx: &kumosql_analysis::cost::CostContext, model: Option<&Model>, gone: &str| {
                    let value = match model {
                        Some(model) => ctx.estimate_model(model),
                        None => kumosql_analysis::cost::CostEstimate::unavailable(gone),
                    };
                    serde_json::to_value(value).unwrap_or(Value::Null)
                };
            change["cost_estimate"] = json!({
                "before": estimate(before_ctx, old, "a base snapshot that holds the model: it is new in head"),
                "after": estimate(after_ctx, new, "a head snapshot that holds the model: it was removed"),
            });
        }
        let delta_for_class = delta.clone();
        if !delta.is_empty() {
            change["contract"] = Value::Object(delta);
        }
        if !definition.is_empty() {
            // which execution-relevant parts changed, by name ([`definition_changes`])
            change["definition_changed"] = json!(definition);
        }
        if !external.is_empty() {
            change["external_consumers"] = json!(external);
        }
        if kind == "modified"
            && matches!(
                change["verification"]["label"].as_str(),
                Some("unproven" | "planner_checked")
            )
            && surfaces < MAX_COMPARED_MODELS
        {
            if let Some((before, after)) = &texts {
                // the search is bounded: a model past the limit is classified on the rest of its
                // evidence
                surfaces += 1;
                count(options.prover_runs);
                surface = kumosql_prover::find_difference_surface(
                    before,
                    after,
                    &kumosql_prover::ProveOptions::default(),
                );
            }
        }
        if options.explain_differences && change["verification"]["label"] == "unproven" {
            if let Some(found) = surface.as_ref().filter(|s| s.verified) {
                change["except_when"] = json!({
                    "sql": found.predicate_sql, "tables": found.tables, "exact": found.exact,
                    "description": found.description,
                });
            }
        }
        if kind == "modified" {
            let (class, evidence) = classify(&Facts {
                config,
                delta: &delta_for_class,
                definition: &definition,
                verification: &change["verification"],
                proof: proof.as_ref(),
                surface: surface.as_ref(),
                diff: diff.as_ref(),
            });
            change["class"] = json!(class);
            change["class_evidence"] = evidence;
        }
        if let Some((base_owned, head_owned)) = &options.owned {
            let owner = if kind == "removed" {
                base_owned
            } else {
                head_owned
            };
            change["owned"] = json!(owner.contains(key));
        }
        if kind == "added" || kind == "modified" {
            compare.push((changes.len(), key.clone()));
        }
        changes.push(change);
    }
    if !options.skip_overlaps {
        attach_overlaps(&mut changes, &compare, base, head, options.scope.as_ref());
    }
    for (side, pipeline) in [("base", base), ("head", head)] {
        for d in pipeline.all_diagnostics() {
            if PARSE_CODES.contains(&d.code.as_str()) {
                diagnostics
                    .push(json!({"asset": d.model, "message": format!("{side}: {}", d.message)}));
            }
        }
    }
    for (side, path) in unread_definition_files(base, head) {
        diagnostics.push(json!({
            "asset": path,
            "message": format!(
                "{side}: not every action this file defines could be read without running it, so \
                 a change to one may be missing here; supply a compiled graph (--compiled)"
            ),
        }));
    }
    let unmatched = options.usage.map(|usage| {
        let known: BTreeSet<String> = base
            .models
            .iter()
            .chain(head.models.iter())
            .flat_map(|(key, model)| [table_key(key), table_key(&display(model))])
            .collect();
        usage
            .unmatched(|table| known.contains(&table_key(table)))
            .into_iter()
            .map(|mut e| {
                e["reason"] = json!("table_not_in_project");
                e
            })
            .collect::<Vec<_>>()
    });
    let mut report = json!({
        "title": options.title.clone().unwrap_or_else(|| "Change report".into()),
        "base": options.base_label.clone().unwrap_or_else(|| "base".into()),
        "head": options.head_label.clone().unwrap_or_else(|| "head".into()),
        "generated_at": options.generated_at.clone().unwrap_or_else(|| crate::util::iso_z_micros(&chrono::Utc::now())),
        "changes": changes,
        "diagnostics": diagnostics,
    });
    if let Some(unmatched) = unmatched.filter(|u| !u.is_empty()) {
        report["unmatched_external_consumers"] = json!(unmatched);
    }
    report
}

/// The readers outside the project that one model's change reaches, with why.
///
/// * a removed model: every reader of its table (`table_removed`);
/// * a model whose text and settings are unchanged but whose output columns moved (`contract_only`,
///   the delta says which): the readers of a removed column or of a column whose lineage moved, plus
///   readers that read `*` or do not say which columns (`columns_changed`);
/// * any other modified model, unless its rewrite is proven equivalent: every reader of its table
///   (`query_changed`);
/// * the readers of the tables downstream of an affected model, at table level
///   (`downstream_of_change`), since columns are not carried through.
fn external_consumers(
    usage: &ConsumerUsage,
    name: &str,
    kind: &str,
    contract_only: Option<&Map<String, Value>>,
    verification: &Value,
    readers: &Value,
) -> Vec<Value> {
    fn reason(entries: Vec<Value>, why: &str) -> Vec<Value> {
        entries
            .into_iter()
            .map(|mut e| {
                e["reason"] = json!(why);
                e
            })
            .collect()
    }
    let mut out = Vec::new();
    let reaches_downstream = match (kind, contract_only) {
        ("removed", _) => {
            out.extend(reason(usage.affected(name, None), "table_removed"));
            true
        }
        ("modified", Some(delta)) => {
            let mut changed: BTreeSet<String> = BTreeSet::new();
            for key in ["columns_removed", "lineage_changed"] {
                for column in delta
                    .get(key)
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    // a nested path changes its top-level column
                    changed.insert(column.split('.').next().unwrap_or(column).to_lowercase());
                }
            }
            if changed.is_empty() {
                false
            } else {
                out.extend(reason(
                    usage.affected(name, Some(&changed)),
                    "columns_changed",
                ));
                true
            }
        }
        ("modified", None) => {
            let equivalent = matches!(
                verification["label"].as_str(),
                Some("proven" | "planner_checked" | "unchanged")
            );
            if !equivalent {
                out.extend(reason(usage.affected(name, None), "query_changed"));
            }
            !equivalent
        }
        _ => false,
    };
    if reaches_downstream {
        for model in readers["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            out.extend(reason(usage.affected(model, None), "downstream_of_change"));
        }
    }
    out
}

/// The "already done elsewhere" section of each added or modified model: the tables of the head
/// that already compute it, coarser or finer ones it could be rolled up from, and the tables this
/// change removes that computed it before.
fn attach_overlaps(
    changes: &mut [Value],
    compare: &[(usize, String)],
    base: &Pipeline,
    head: &Pipeline,
    scope: Option<&BTreeSet<String>>,
) {
    if compare.is_empty() {
        return;
    }
    let changed: BTreeMap<String, String> = compare
        .iter()
        .map(|(index, key)| {
            let kind = changes[*index]["kind"].as_str().unwrap_or_default();
            (key.clone(), kind.to_string())
        })
        .collect();
    let removed: BTreeSet<String> = base
        .models
        .iter()
        .filter(|(key, model)| model.fetched_from.is_empty() && !head.models.contains_key(*key))
        .map(|(key, _)| key.clone())
        .collect();
    let in_head = OverlapChecker::new(head, scope);
    let in_base = (!removed.is_empty()).then(|| OverlapChecker::new(base, None));
    for (position, (index, key)) in compare.iter().enumerate() {
        if position >= MAX_COMPARED_MODELS {
            changes[*index]["overlaps"] = unavailable_section(&format!(
                "limit_exceeded: only the first {MAX_COMPARED_MODELS} changed models are compared"
            ));
            continue;
        }
        let mut section = in_head.section(key, &changed);
        if let (Some(in_base), Some(model)) = (&in_base, head.models.get(key)) {
            let retired = in_base.retired_matches(&model.sql, &removed);
            section = mark_retiring(section, retired, "among the tables this change removes");
        }
        let unknown: Vec<Value> = section["unknown"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|m| json!({"table": m["table"], "reason": m["reason"]}))
            .collect();
        section["unknown"] = Value::Array(unknown);
        changes[*index]["overlaps"] = section;
    }
}

/// Load a project folder or compiled graph file; also return the raw-text root.
pub fn load_snapshot(
    root: &Path,
    source_schema: Option<kumosql_pipeline::SourceSchema>,
) -> Result<(Pipeline, Option<std::path::PathBuf>), String> {
    if root.is_file() {
        return kumosql_pipeline::load_compiled_graph(root, source_schema)
            .map(|p| (p, None))
            .map_err(|e| e.to_string());
    }
    kumosql_pipeline::load_sqlx_project(root, source_schema)
        .map(|p| (p, Some(root.to_path_buf())))
        .map_err(|e| e.to_string())
}
