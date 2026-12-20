//! `trace_column`: where does this value come from, and which rows reach it?
//!
//! The one-hop sources, the ultimate source columns, the models the value passes through
//! (nearest first) and the filters and joins that limit its rows, written once per model. `hops`
//! has one entry per column on the path, the asked column first ([`kumosql_pipeline::TraceHop`]):
//! how the value is computed there (`expression`, left out for a plain copy), the grain it is
//! computed at (`aggregation_keys`; `[]` is one aggregate over all rows) and the window partition,
//! the columns it is built from one hop back, how many conditions of its model limit its rows, the
//! scheduled job and step that compute it (`--job-sql`), and why a step stops (`opaque_view`: a
//! view whose definition is not loaded). A cut for size takes the farthest hops first, and hops
//! before the sources and filters.

use std::collections::BTreeSet;

use kumosql_pipeline::view_definitions::is_opaque_view;
use kumosql_pipeline::{ColumnRef, ColumnTrace, LineageStatus, TraceHop, Transform};

use crate::answer::{clip, group_unknown, Answer, Listing, ToolError};
use crate::json::J;
use crate::project::Project;
use crate::reasons::{bare, explain};
use crate::registry::{string, Args, Tool};
use crate::tools::{filter_text, PAGE, TABLE_ARG};

pub fn tool() -> Tool {
    Tool {
        name: "trace_column",
        title: "Trace a column to its sources",
        description: "Where does this value come from, and which rows reach it? Follows a model's output column back through every model to \
the source columns, lists the filters and joins that limit its rows once per model, and says which steps could not be followed. \
hops shows each step of the path: how the value is computed there (expression), the grain it is computed at (aggregation_keys), \
how many conditions limit its rows, the scheduled job and step that computes it (--job-sql), and why a step stops (opaque_view: \
a view whose definition is not loaded).",
        properties: vec![
            ("table", string(TABLE_ARG)),
            ("column", string("An output column of the table; a field inside a STRUCT column may follow a dot (payload.user.id).")),
        ],
        required: &["table", "column"],
        open_world: false,
        run,
        assets: None,
    }
}

fn run(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    let key = p.need_table(args.str("table").unwrap_or_default())?;
    let (name, path) = p.need_column(&key, args.str("column").unwrap_or_default())?;
    let column = if path.is_empty() {
        ColumnRef::new(key.as_str(), name.as_str())
    } else {
        ColumnRef::with_path(key.as_str(), name.as_str(), path.clone())
    };
    if !p.is_model(&key) {
        let mut answer = source_column(p, &column);
        super::boundary::trace(p, [&column], &mut answer);
        return Ok(answer);
    }
    let trace = p.pipeline.trace_column(&column);
    let records = p.records();
    let record = records.get(&column.root());
    let offset = args.offset();
    let order = p.order();

    let mut tables: Vec<String> = trace
        .upstream
        .iter()
        .map(|c| c.table.clone())
        .filter(|t| p.is_model(t))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    tables.sort_by(|a, b| {
        order
            .get(b)
            .unwrap_or(&0)
            .cmp(order.get(a).unwrap_or(&0))
            .then_with(|| a.cmp(b))
    });
    let sources: Vec<String> = trace.sources.iter().map(|c| c.to_string()).collect();
    let hop: Vec<String> = record
        .map(|r| r.sources.iter().map(|c| c.to_string()).collect())
        .unwrap_or_default();
    let groups = filter_groups(&trace);
    let touching = touching_count(&trace);
    let filters_total: usize = groups
        .iter()
        .map(|g| {
            g.get("filters").and_then(J::as_list).map_or(0, |l| l.len())
                + g.get("more").and_then(J::as_i64).unwrap_or(0) as usize
        })
        .sum();
    let hops: Vec<J> = trace.hops.iter().take(PAGE).map(hop_item).collect();
    let (jobs, job_steps) = job_chain(&trace);
    let mut views: Vec<String> = Vec::new();
    for step in &trace.hops {
        if step
            .reason
            .as_deref()
            .is_some_and(|r| r.starts_with("opaque_view"))
            && !views.contains(&step.model)
        {
            views.push(step.model.clone());
        }
    }
    let kind = record
        .map(|r| transform_name(r.transform))
        .unwrap_or("unknown");

    let mut answer = Answer::new(summary(
        &column,
        kind,
        sources.len(),
        tables.len(),
        filters_total,
        &trace,
        &jobs,
        &views,
    ));
    answer.field("column", column.to_string());
    answer.field("computed_by", kind);
    answer.field("complete", trace.complete());
    if let Some(meaning) = declared_meaning(p, &column) {
        answer.field("meaning", meaning);
    }
    if !hop.is_empty() && hop != sources {
        answer.list("from", Listing::page(&hop, 0, PAGE));
    }
    answer.count("source_columns", sources.len());
    answer.count("models_passed", tables.len());
    answer.count("upstream_columns", trace.upstream.len());
    answer.count("filters", filters_total);
    if filters_total > 0 {
        answer.count("filters_on_column", touching);
    }
    let readers = p.pipeline.downstream_columns(&column);
    answer.count("read_by_columns", readers.len());
    answer.count("hops", trace.hops.len());
    if job_steps > 0 {
        answer.count("job_steps", job_steps);
    }
    if !views.is_empty() {
        answer.count("opaque_views", views.len());
    }
    answer.list("sources", Listing::page(&sources, offset, PAGE).primary());
    answer.list(
        "hops",
        Listing::new(hops).total(trace.hops.len()).cut_first(),
    );
    let unit: crate::answer::Unit = Box::new(|group: &J| {
        let shown = group
            .get("filters")
            .and_then(J::as_list)
            .map_or(0, |l| l.len());
        let more = group.get("more").and_then(J::as_i64).unwrap_or(0) as usize;
        (shown, shown + more)
    });
    answer.list(
        "filters_by_model",
        Listing::page(&groups, 0, PAGE).unit(unit, "conditions"),
    );
    answer.list("via_models", Listing::page(&tables, 0, PAGE));

    if let Some(r) = record.filter(|r| r.status == LineageStatus::Unknown) {
        answer.unknown(
            format!("how {column} is built"),
            explain(r.reason.as_deref().unwrap_or("unknown")),
        );
    }
    let pairs: Vec<(String, String)> = trace
        .unknown
        .iter()
        .filter(|(c, _)| *c != column)
        .map(|(c, reason)| {
            (
                c.to_string(),
                reason.split(':').next().unwrap_or(reason).to_string(),
            )
        })
        .collect();
    group_unknown(&mut answer, &pairs, "column on the path");
    if !trace.filters_unknown.is_empty() {
        let pairs: Vec<(String, String)> = trace
            .filters_unknown
            .iter()
            .map(|t| (t.clone(), "conditions could not be worked out".to_string()))
            .collect();
        group_unknown(&mut answer, &pairs, "model whose row filters");
    }
    if let Some((first, _)) = trace.unknown.iter().find(|(c, _)| p.is_model(&c.table)) {
        answer.next(format!(
            "describe_table table={} shows why it could not be followed.",
            first.table
        ));
    }
    if let Some(view) = views.first() {
        answer.next(opaque_next_for(p, view));
    }
    if let Some(step) = trace
        .hops
        .iter()
        .find(|h| h.job_id.is_some() && p.file_of(&h.model).is_some())
    {
        let file = p.file_of(&step.model).unwrap_or_default();
        let job = step.job_id.clone().unwrap_or_default();
        let number = step.step.map(|n| format!(" step {n}")).unwrap_or_default();
        answer.next(format!(
            "Open {file} (job {job}{number}) for the scheduled job's SQL."
        ));
    }
    if filters_total > 3 {
        answer.next(format!(
            "rows_filtered table={key} column={name} lists every condition in path order; add predicate=... to check rows you expect."
        ));
    }
    if !readers.is_empty() {
        answer.next(format!(
            "impact table={key} column={name} lists the models that read it."
        ));
    }
    if let Some(file) = p.file_of(&key) {
        answer.next(format!("Open {file} where {name} is computed."));
    }
    super::boundary::trace(p, &trace.sources, &mut answer);
    Ok(answer)
}

/// How a column is computed, in the reference's words (`passthrough`, `renamed`, `expression`,
/// `aggregate`, `window`, `constant`, `union`, `unknown`).
pub fn transform_name(t: Transform) -> &'static str {
    match t {
        Transform::Passthrough => "passthrough",
        Transform::Rename => "renamed",
        Transform::Computed => "expression",
        Transform::Aggregated => "aggregate",
        Transform::Windowed => "window",
        Transform::Literal => "constant",
        Transform::Union => "union",
        Transform::Unknown => "unknown",
    }
}

/// The next step of a trace that stops at a view: how a person turns the (opt-in) definition
/// lookup on; nothing is fetched otherwise.
pub fn opaque_next(view: &str) -> String {
    format!(
        "The trace stops at view {view}, whose definition is not loaded. To follow it, restart the server with the BigQuery \
schema lookup on (KUMOSQL_SCHEMA_FETCH=1: a free tables.get call), or add --fetch-views-billed for INFORMATION_SCHEMA.VIEWS \
under the byte cap. Nothing is fetched otherwise."
    )
}

/// [`opaque_next`], omitting server-only BigQuery lookup flags in closed-world offline mode.
pub fn opaque_next_for(p: &Project, view: &str) -> String {
    if p.load_saved_profiles_and_equivalences {
        opaque_next(view)
    } else {
        format!("The trace stops at view {view}, whose definition is not loaded in this project.")
    }
}

#[allow(clippy::too_many_arguments)]
fn summary(
    column: &ColumnRef,
    kind: &str,
    sources: usize,
    models: usize,
    filters: usize,
    trace: &ColumnTrace,
    jobs: &[String],
    views: &[String],
) -> String {
    let s = |n: usize| if n == 1 { "" } else { "s" };
    let mut where_ = format!(
        "{sources} source column{} through {models} model{}",
        s(sources),
        s(models)
    );
    if sources == 0 && trace.complete() {
        where_ = "no source column (literals only)".into();
        if models > 0 {
            where_.push_str(&format!(", through {models} model{}", s(models)));
        }
    }
    let mut text = format!(
        "{}.{} ({kind}) comes from {where_}; {filters} row condition{} limit it.",
        bare(&column.table),
        column.dotted(),
        s(filters)
    );
    if !jobs.is_empty() {
        text.push_str(&format!(
            " The path runs through scheduled job{} {}.",
            s(jobs.len()),
            jobs.join(", ")
        ));
    }
    if !views.is_empty() {
        let mut named: Vec<String> = views.iter().take(3).map(|v| bare(v).to_string()).collect();
        if views.len() > 3 {
            named.push(format!("(+{})", views.len() - 3));
        }
        text.push_str(&format!(
            " It stops at view{} {}, whose definition is not loaded (opaque_view).",
            s(views.len()),
            named.join(", ")
        ));
    }
    if trace.complete() {
        return text;
    }
    format!(
        "{text} The trace is incomplete: {} step{} could not be followed, so the sources are a lower bound.",
        trace.unknown.len(),
        s(trace.unknown.len())
    )
}

/// One step of a trace, kept small: how the value is computed there (the expression, left out for
/// a plain copy), the grain it is computed at (`[]` is one aggregate over all rows) and the window
/// partition, the columns it is built from one hop back, how many conditions of its model limit
/// its rows (the conditions themselves are in `filters_by_model`, said once per model), the
/// scheduled job and step that compute it, and why a step that could not be followed stops.
fn hop_item(hop: &TraceHop) -> J {
    let mut item = crate::obj! {"column" => hop.column.to_string()};
    let stops = hop.status == LineageStatus::Unknown;
    let transform = transform_name(hop.transform);
    if !(stops && hop.transform == Transform::Unknown) {
        item.insert("transform", transform);
    }
    if let Some(expression) = hop.expression.as_deref().filter(|e| !e.is_empty()) {
        if !matches!(transform, "passthrough" | "renamed") {
            item.insert("expression", clip(expression, 120));
        }
    }
    if let Some(keys) = &hop.aggregation_keys {
        item.insert("aggregation_keys", keys.clone());
    }
    if let Some(keys) = &hop.partition_keys {
        item.insert("partition_keys", keys.clone());
    }
    if !hop.sources.is_empty() {
        let names: Vec<String> = hop.sources.iter().map(|c| c.to_string()).collect();
        let mut shown: Vec<String> = names.iter().take(3).cloned().collect();
        if names.len() > 3 {
            shown.push(format!("+{} more", names.len() - 3));
        }
        item.insert("from", shown);
    }
    match (&hop.reason, stops) {
        (Some(reason), true) => {
            item.insert("status", "unknown");
            item.insert("reason", explain(reason));
        }
        _ if hop.filters_unknown => item.insert("filters", "unknown"),
        _ if !hop.filters.is_empty() => item.insert("filters", hop.filters.len()),
        _ => {}
    }
    if let Some(job) = &hop.job_id {
        item.insert("job_id", job.as_str());
        if let Some(step) = hop.step {
            item.insert("step", u64::from(step));
        }
    }
    item
}

/// The scheduled jobs on the path, each with its steps in path order (`daily_orders (steps 2,
/// 1)`), and how many steps.
fn job_chain(trace: &ColumnTrace) -> (Vec<String>, usize) {
    let mut steps: Vec<(String, Vec<u32>)> = Vec::new();
    for hop in &trace.hops {
        let Some(job) = &hop.job_id else { continue };
        let slot = match steps.iter().position(|(j, _)| j == job) {
            Some(i) => i,
            None => {
                steps.push((job.clone(), Vec::new()));
                steps.len() - 1
            }
        };
        if let Some(step) = hop.step {
            if !steps[slot].1.contains(&step) {
                steps[slot].1.push(step);
            }
        }
    }
    let named = steps
        .iter()
        .map(|(job, numbers)| {
            if numbers.is_empty() {
                job.clone()
            } else {
                let list: Vec<String> = numbers.iter().map(u32::to_string).collect();
                format!(
                    "{job} (step{} {})",
                    if numbers.len() == 1 { "" } else { "s" },
                    list.join(", ")
                )
            }
        })
        .collect();
    let total = steps.iter().map(|(_, n)| n.len().max(1)).sum();
    (named, total)
}

/// The conditions that limit the rows reaching the column, grouped under the model that wrote
/// them; conditions that read the column itself (or a column it is built from) come first.
fn filter_groups(trace: &ColumnTrace) -> Vec<J> {
    let mine: BTreeSet<&ColumnRef> = trace
        .upstream
        .iter()
        .chain(std::iter::once(&trace.column))
        .collect();
    let mut grouped: Vec<(String, Vec<(String, bool)>)> = Vec::new();
    for (model, found) in &trace.filters {
        let text = filter_text(found);
        let touches = found
            .columns
            .iter()
            .any(|c| mine.contains(c) || trace.sources.contains(c));
        let slot = match grouped.iter().position(|(m, _)| m == model) {
            Some(i) => i,
            None => {
                grouped.push((model.clone(), Vec::new()));
                grouped.len() - 1
            }
        };
        let texts = &mut grouped[slot].1;
        match texts.iter_mut().find(|(t, _)| *t == text) {
            Some(entry) => entry.1 |= touches,
            None => texts.push((text, touches)),
        }
    }
    let mut groups: Vec<(bool, J)> = Vec::new();
    for (model, mut texts) in grouped {
        texts.sort_by_key(|(_, touches)| !touches);
        let any = texts.iter().any(|(_, t)| *t);
        let shown: Vec<String> = texts.iter().take(3).map(|(t, _)| t.clone()).collect();
        let mut group = crate::obj! {"model" => model, "filters" => shown};
        if texts.len() > 3 {
            group.insert("more", texts.len() - 3);
        }
        groups.push((!any, group));
    }
    groups.sort_by_key(|(later, _)| *later);
    groups.into_iter().map(|(_, g)| g).collect()
}

fn touching_count(trace: &ColumnTrace) -> usize {
    let mine: BTreeSet<&ColumnRef> = trace
        .upstream
        .iter()
        .chain(std::iter::once(&trace.column))
        .collect();
    trace
        .filters
        .iter()
        .filter(|(_, f)| {
            f.columns
                .iter()
                .any(|c| mine.contains(c) || trace.sources.contains(c))
        })
        .map(|(m, f)| (m.clone(), filter_text(f)))
        .collect::<BTreeSet<_>>()
        .len()
}

/// The declared description of a column, or the one it inherits through plain copies.
pub fn declared_meaning(p: &Project, column: &ColumnRef) -> Option<J> {
    let records = p.records();
    let mut current = column.root();
    let mut hops = 0;
    loop {
        if let Some(docs) = p.pipeline.column_docs.get(&current.table) {
            if let Some((_, attributes)) = docs
                .iter()
                .find(|(c, _)| c.eq_ignore_ascii_case(&current.column))
            {
                let mut out = J::map();
                for (attribute, text) in attributes {
                    out.insert(attribute, clip(text, 120));
                }
                if current != column.root() {
                    out.insert("inherited_from", current.to_string());
                }
                return Some(out);
            }
        }
        let record = records.get(&current)?;
        if !matches!(record.transform, Transform::Passthrough | Transform::Rename)
            || record.sources.len() != 1
            || hops > 50
        {
            return None;
        }
        current = record.sources.iter().next()?.root();
        hops += 1;
    }
}

fn source_column(p: &Project, column: &ColumnRef) -> Answer {
    let readers: Vec<String> = p
        .pipeline
        .downstream_columns(column)
        .into_iter()
        .map(|c| c.table)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let s = if readers.len() == 1 {
        " computes"
    } else {
        "s compute"
    };
    let opaque = is_opaque_view(&p.pipeline, &column.table);
    let what = if opaque {
        "a view whose definition is not loaded, so what it reads is not seen"
    } else {
        "a source: the project does not build it, so nothing is upstream"
    };
    let mut answer = Answer::new(format!(
        "{}.{} is a column of {what}; {} model{s} values from it.",
        bare(&column.table),
        column.dotted(),
        readers.len()
    ));
    answer.field("column", column.to_string());
    answer.field(
        "computed_by",
        if opaque {
            "view column (definition not loaded)"
        } else {
            "source column"
        },
    );
    if let Some(meaning) = declared_meaning(p, column) {
        answer.field("meaning", meaning);
    }
    answer.count("read_by_models", readers.len());
    answer.list("read_by", Listing::page(&readers, 0, PAGE).primary());
    if opaque {
        answer.unknown(
            format!("what {} reads", bare(&column.table)),
            explain("opaque_view"),
        );
        answer.next(opaque_next_for(p, &column.table));
    }
    answer.next(format!(
        "impact table={} column={} lists what depends on it.",
        column.table,
        column.dotted()
    ));
    answer
}
