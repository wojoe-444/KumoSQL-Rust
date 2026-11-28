//! Views the project reads but does not define: name where lineage stops, and optionally read
//! their definitions.
//!
//! Mirrors `kumosql.view_definitions`. A project often reads a BigQuery view it does not define.
//! Its columns come from tables the project cannot see, so a trace that reaches it cannot go on.
//! When KumoSQL knows the table is a view, [`Pipeline::trace_column`] stops there with status
//! `unknown` and reason `opaque_view` instead of calling its columns sources. It knows a table is a
//! view from [`Pipeline::table_types`], which [`attach`] fills, a caller may set, and
//! [`remember_catalog_types`] copies from the saved BigQuery catalog (calling nothing). When it
//! does not know, nothing changes: nothing is guessed.
//!
//! **Reading the definitions** ([`attach`]) is off unless the caller turns it on (the same opt-in
//! as the schema lookup: `KUMOSQL_SCHEMA_FETCH=1`, the Settings checkbox, `--fetch-schema`). For
//! every table the project's SQL reads and does not define it asks a [`ViewSource`] (BigQuery's free
//! `tables.get` through the catalog cache, for [`kumosql_bq::Catalog`]) for the table's metadata. A
//! view with a definition becomes a model of kind `view` with `fetched_from` (`tables.get`) and
//! `fetched_at`, so the trace continues through it, and through the views it reads in turn (a few
//! levels deep). A view BigQuery will not describe is a gap, `view_definition_unreadable`, never a
//! guess. `INFORMATION_SCHEMA.VIEWS` (a billed query) is asked only with `billed`, only for views
//! the free call could not define, one query per dataset, through the source's own guarded runner.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use kumosql_bq::catalog::TableMetadata;

use crate::pipeline::Pipeline;
use crate::types::{Model, ModelKind, PipelineDiagnostic, Target};

pub const VIEW_TYPES: [&str; 2] = ["VIEW", "MATERIALIZED_VIEW"];
/// Definitions read per load; the rest stay opaque.
pub const MAX_VIEWS: usize = 200;
/// Views read through views.
pub const MAX_DEPTH: usize = 4;
/// Per load, like the schema lookup; tables not described by then stay as they are.
pub const MAX_SECONDS: u64 = 60;
pub const FREE_SOURCE: &str = "tables.get";
pub const BILLED_SOURCE: &str = "INFORMATION_SCHEMA.VIEWS";

/// Where view definitions come from.
pub trait ViewSource {
    /// `tables.get` for one table: its metadata and when it was fetched (epoch seconds), or why
    /// it could not be read (`permission`, `not found`, `error`).
    fn describe(
        &self,
        project: &str,
        dataset: &str,
        table: &str,
    ) -> Result<(TableMetadata, f64), String>;

    /// The table's type from its dataset's listing (free), when `describe` would not say.
    fn listed_type(&self, _project: &str, _dataset: &str, _table: &str) -> Option<String> {
        None
    }

    /// `INFORMATION_SCHEMA.VIEWS` of one dataset for some views: `(table, definition, standard
    /// SQL)` rows, or why the query was not run. The default runs nothing.
    fn billed_definitions(
        &self,
        _project: &str,
        _dataset: &str,
        _tables: &[String],
    ) -> Result<Vec<(String, String, bool)>, String> {
        Err("not available".into())
    }
}

impl ViewSource for kumosql_bq::Catalog {
    fn describe(
        &self,
        project: &str,
        dataset: &str,
        table: &str,
    ) -> Result<(TableMetadata, f64), String> {
        let reason = |e: &kumosql_bq::CatalogError| match e.status {
            Some(403) => "permission".to_string(),
            Some(404) => "not found".to_string(),
            _ => "error".to_string(),
        };
        let mut entry = self
            .describe_table(project, dataset, table, false)
            .map_err(|e| reason(&e))?;
        let read =
            |data: &serde_json::Value| serde_json::from_value::<TableMetadata>(data.clone()).ok();
        let mut meta = read(&entry.data).ok_or_else(|| "error".to_string())?;
        if meta.is_view() && meta.view_legacy_sql.is_none() {
            // saved before definitions were asked for
            entry = self
                .describe_table(project, dataset, table, true)
                .map_err(|e| reason(&e))?;
            meta = read(&entry.data).ok_or_else(|| "error".to_string())?;
        }
        Ok((meta, entry.fetched_at))
    }

    fn listed_type(&self, project: &str, dataset: &str, table: &str) -> Option<String> {
        let listing = self.cached_tables(project, dataset, false).ok()?;
        listing.data.as_array()?.iter().find_map(|item| {
            (item.get("id").and_then(|v| v.as_str()) == Some(table))
                .then(|| {
                    item.get("type")
                        .and_then(|v| v.as_str())
                        .map(str::to_ascii_uppercase)
                })
                .flatten()
                .filter(|t| !t.is_empty())
        })
    }
}

// ------------------------------------------------------------------ knowing a table is a view

fn full_name(pipeline: &Pipeline, key: &str) -> String {
    let mut parts: Vec<String> = key
        .replace('`', "")
        .split('.')
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect();
    if parts.len() == 2 && !pipeline.default_project.is_empty() {
        parts.insert(0, pipeline.default_project.clone());
    }
    parts.join(".")
}

/// What BigQuery says the table is (`VIEW`, `TABLE`, ...), when KumoSQL knows; `None` otherwise.
/// Calls nothing.
pub fn table_type(pipeline: &Pipeline, key: &str) -> Option<String> {
    for name in [key.to_string(), full_name(pipeline, key)] {
        if let Some(found) = pipeline.table_types.get(&name).or_else(|| {
            pipeline
                .table_types
                .iter()
                .find(|(other, _)| other.eq_ignore_ascii_case(&name))
                .map(|(_, kind)| kind)
        }) {
            if !found.is_empty() {
                return Some(found.to_ascii_uppercase());
            }
        }
    }
    None
}

/// Whether `key` is a view the pipeline has no definition for, so a trace that reaches it stops.
pub fn is_opaque_view(pipeline: &Pipeline, key: &str) -> bool {
    !pipeline.models.contains_key(key)
        && table_type(pipeline, key).is_some_and(|t| VIEW_TYPES.contains(&t.as_str()))
}

/// Copy the table types the saved BigQuery catalog knows (table entries and dataset listings)
/// into `pipeline.table_types`, without replacing a type already there. Calls nothing.
pub fn remember_catalog_types(pipeline: &mut Pipeline, catalog: &kumosql_bq::Catalog) {
    let mut found: BTreeMap<String, String> = BTreeMap::new();
    for (project, dataset, table, data) in catalog.saved_tables() {
        if let Some(kind) = data
            .get("type")
            .and_then(|v| v.as_str())
            .filter(|t| !t.is_empty())
        {
            found.insert(
                format!("{project}.{dataset}.{table}"),
                kind.to_ascii_uppercase(),
            );
        }
    }
    for (project, dataset, items) in catalog.saved_listings() {
        for item in items {
            let (Some(id), Some(kind)) = (
                item.get("id").and_then(|v| v.as_str()),
                item.get("type").and_then(|v| v.as_str()),
            ) else {
                continue;
            };
            found
                .entry(format!("{project}.{dataset}.{id}"))
                .or_insert_with(|| kind.to_ascii_uppercase());
        }
    }
    for (name, kind) in found {
        pipeline.table_types.entry(name).or_insert(kind);
    }
}

// ------------------------------------------------------------------ reading definitions

/// `{key: spelling}` for every table the models' SQL reads that no model defines.
fn read_tables<'m>(
    pipeline: &Pipeline,
    models: impl IntoIterator<Item = &'m Model>,
    defined: &BTreeMap<String, Model>,
) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    for model in models {
        for text in std::iter::once(&model.sql).chain(model.scripts()) {
            if text.trim().is_empty() {
                continue;
            }
            let (reads, _) = kumosql_sql::scripts::token_reads(text);
            for table in reads {
                if table.name.is_empty() || table.dataset.is_none() {
                    continue; // a temporary table, a CTE or a name with no dataset
                }
                let spelled = table.dotted();
                let key = pipeline
                    .resolve(&spelled)
                    .unwrap_or_else(|| spelled.clone());
                if !defined.contains_key(&key) {
                    found.entry(key).or_insert(spelled);
                }
            }
        }
    }
    found
}

fn triple(pipeline: &Pipeline, name: &str) -> Option<(String, String, String)> {
    let mut parts: Vec<String> = name
        .replace('`', "")
        .split('.')
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect();
    if parts.len() == 2 && !pipeline.default_project.is_empty() {
        parts.insert(0, pipeline.default_project.clone());
    }
    if parts.len() != 3 {
        return None;
    }
    let (p, d, t) = (parts[0].clone(), parts[1].clone(), parts[2].clone());
    if t.contains('*')
        || d.starts_with('_')
        || parts
            .iter()
            .any(|x| x.eq_ignore_ascii_case("INFORMATION_SCHEMA"))
    {
        return None;
    }
    Some((p, d, t))
}

fn iso(at: f64) -> String {
    let secs = at.max(0.0) as i64;
    chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0)
        .map(|d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_default()
}

fn view_model(
    pipeline: &Pipeline,
    key: &str,
    (project, dataset, table): &(String, String, String),
    query: &str,
    source: &str,
    at: &str,
) -> Model {
    let target = pipeline
        .sources
        .get(key)
        .cloned()
        .unwrap_or_else(|| Target::new(project.clone(), dataset.clone(), table.clone()));
    // A view's partial names mean the view's own project (BigQuery views name their datasets).
    let sql = crate::job_sql::qualify_statement(query, project, "", &BTreeSet::new());
    let mut model = Model::new(target, ModelKind::View, sql);
    model.fetched_from = source.to_string();
    model.fetched_at = at.to_string();
    model
}

/// Options of [`attach`].
#[derive(Debug, Clone, Copy, Default)]
pub struct AttachOptions {
    /// The opt-in: without it nothing is asked and the pipeline is returned unchanged.
    pub fetch: bool,
    /// Also ask `INFORMATION_SCHEMA.VIEWS` (billed) for views the free call could not define.
    pub billed: bool,
}

/// `pipeline` with the definitions of the views it reads as models, when `options.fetch` is on.
///
/// Off: returns a copy of `pipeline` unchanged and asks nothing; a view known from
/// [`Pipeline::table_types`] still stops a trace as `opaque_view`. On: every table the SQL reads
/// that no model defines is described; views with a definition become models (their own reads are
/// described in turn, up to [`MAX_DEPTH`] levels and [`MAX_VIEWS`] views), every type learnt is
/// kept in `table_types`, and a view or table BigQuery would not describe is a
/// `view_definition_unreadable` gap.
pub fn attach(pipeline: &Pipeline, source: &dyn ViewSource, options: AttachOptions) -> Pipeline {
    let mut out = pipeline.clone();
    if !options.fetch {
        return out;
    }
    let mut diagnostics: Vec<PipelineDiagnostic> = Vec::new();
    let mut models = pipeline.models.clone();
    let mut types = pipeline.table_types.clone();
    let mut asked: BTreeSet<(String, String, String)> = BTreeSet::new();
    // triple -> (key, reason) for views the free call did not define
    let mut unread: BTreeMap<(String, String, String), (String, String)> = BTreeMap::new();
    let mut added = 0usize;
    let deadline = Instant::now() + Duration::from_secs(MAX_SECONDS);
    let mut pending = read_tables(pipeline, pipeline.models.values(), &models);
    for _ in 0..MAX_DEPTH {
        let mut todo: Vec<(String, (String, String, String))> = Vec::new();
        for (key, spelled) in &pending {
            let name = if pipeline.sources.contains_key(key) {
                key
            } else {
                spelled
            };
            let Some(t) = triple(pipeline, name) else {
                continue;
            };
            if asked.contains(&t) || asked.len() + todo.len() >= MAX_VIEWS * 5 {
                continue;
            }
            todo.push((key.clone(), t));
        }
        if todo.is_empty() {
            break;
        }
        asked.extend(todo.iter().map(|(_, t)| t.clone()));
        let mut new_views: BTreeMap<String, Model> = BTreeMap::new();
        for (key, t) in &todo {
            if Instant::now() > deadline {
                continue; // not asked: it stays as it is, with no gap claimed
            }
            let name = format!("{}.{}.{}", t.0, t.1, t.2);
            let (data, fetched_at) = match source.describe(&t.0, &t.1, &t.2) {
                Ok(found) => found,
                Err(reason) => {
                    let listed = if reason == "permission" {
                        source.listed_type(&t.0, &t.1, &t.2)
                    } else {
                        None
                    };
                    if let Some(kind) = &listed {
                        types.insert(key.clone(), kind.clone());
                        types.insert(name.clone(), kind.clone());
                    }
                    if listed.as_deref().is_some_and(|k| VIEW_TYPES.contains(&k)) {
                        unread.insert(t.clone(), (key.clone(), reason));
                    } else if reason == "permission" || reason == "not found" {
                        diagnostics.push(PipelineDiagnostic::new(
                            key.clone(),
                            "view_definition_unreadable",
                            format!("{name}: metadata not readable ({reason}), so whether it is a view, and what it reads, is unknown"),
                        ));
                    }
                    continue;
                }
            };
            let kind = if data.table_type.is_empty() {
                "TABLE".to_string()
            } else {
                data.table_type.to_ascii_uppercase()
            };
            types.insert(key.clone(), kind.clone());
            types.insert(name.clone(), kind.clone());
            if !VIEW_TYPES.contains(&kind.as_str()) {
                continue;
            }
            let legacy = data.view_legacy_sql == Some(true);
            let query = data.view_query.clone().filter(|q| !q.trim().is_empty());
            let Some(query) = query.filter(|_| !legacy) else {
                let why = if legacy {
                    "it is legacy SQL, which is not read"
                } else {
                    "BigQuery gave no definition"
                };
                diagnostics.push(PipelineDiagnostic::new(
                    key.clone(),
                    "view_definition_unreadable",
                    format!("view {name}: definition not readable ({why})"),
                ));
                continue;
            };
            if added + new_views.len() >= MAX_VIEWS {
                diagnostics.push(PipelineDiagnostic::new(
                    key.clone(),
                    "view_definition_unreadable",
                    format!("view {name}: not read, more than {MAX_VIEWS} views"),
                ));
                continue;
            }
            let view = view_model(pipeline, key, t, &query, FREE_SOURCE, &iso(fetched_at));
            new_views.insert(view.key(), view);
        }
        added += new_views.len();
        let fresh: Vec<Model> = new_views.values().cloned().collect();
        models.extend(new_views);
        pending = read_tables(pipeline, fresh.iter(), &models);
        if fresh.is_empty() {
            break;
        }
    }
    if !unread.is_empty() && options.billed {
        let mut by_dataset: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
        for (p, d, t) in unread.keys() {
            by_dataset
                .entry((p.clone(), d.clone()))
                .or_default()
                .push(t.clone());
        }
        let mut found: BTreeMap<(String, String, String), String> = BTreeMap::new();
        let mut failed: BTreeMap<(String, String), String> = BTreeMap::new();
        for ((p, d), tables) in &by_dataset {
            match source.billed_definitions(p, d, tables) {
                Ok(rows) => {
                    for (name, definition, standard) in rows {
                        if standard && !definition.trim().is_empty() {
                            found.insert((p.clone(), d.clone(), name), definition);
                        }
                    }
                }
                Err(reason) => {
                    failed.insert((p.clone(), d.clone()), reason);
                }
            }
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        for (t, query) in &found {
            let key = unread[t].0.clone();
            let view = view_model(pipeline, &key, t, query, BILLED_SOURCE, &iso(now));
            models.insert(view.key(), view);
            added += 1;
        }
        for (t, (_, reason)) in unread.iter_mut() {
            if !found.contains_key(t) {
                let again = failed.get(&(t.0.clone(), t.1.clone()));
                *reason = match again {
                    Some(a) => format!("{reason}; {BILLED_SOURCE}: {a}"),
                    None => format!("{reason}; not in {BILLED_SOURCE}"),
                };
            }
        }
        unread.retain(|t, _| !found.contains_key(t));
    }
    for (t, (key, reason)) in &unread {
        let hint = if options.billed {
            String::new()
        } else {
            format!(" (with --fetch-views-billed, {BILLED_SOURCE} is asked too)")
        };
        diagnostics.push(PipelineDiagnostic::new(
            key.clone(),
            "view_definition_unreadable",
            format!(
                "view {}.{}.{}: definition not readable ({reason}){hint}",
                t.0, t.1, t.2
            ),
        ));
    }
    if added > 0 {
        diagnostics.push(PipelineDiagnostic::new(
            "",
            "view_definition_fetched",
            format!("read the definitions of {added} view(s) from BigQuery"),
        ));
    }
    out.models = models;
    out.table_types = types;
    out.diagnostics.extend(diagnostics);
    out.invalidate();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct Fake {
        tables: BTreeMap<String, TableMetadata>,
        asked: RefCell<Vec<String>>,
    }

    impl ViewSource for Fake {
        fn describe(&self, p: &str, d: &str, t: &str) -> Result<(TableMetadata, f64), String> {
            let name = format!("{p}.{d}.{t}");
            self.asked.borrow_mut().push(name.clone());
            self.tables
                .get(&name)
                .cloned()
                .map(|m| (m, 1_700_000_000.0))
                .ok_or_else(|| "permission".to_string())
        }
    }

    fn meta(kind: &str, query: Option<&str>) -> TableMetadata {
        kumosql_bq::table_metadata_from(
            &serde_json::json!({"type": kind, "view": query.map(|q| serde_json::json!({"query": q})).unwrap_or(serde_json::json!({}))}),
            "x",
        )
    }

    fn pipeline() -> Pipeline {
        let mut p = Pipeline::new(
            [Model::new(
                Target::new("p", "mart", "report"),
                ModelKind::Table,
                "SELECT id, total FROM p.raw.v_orders",
            )],
            [Target::new("p", "raw", "v_orders")],
            Default::default(),
        );
        p.default_project = "p".into();
        p
    }

    #[test]
    fn off_by_default_and_opaque_views_stop_traces() {
        let fake = Fake {
            tables: BTreeMap::new(),
            asked: RefCell::new(Vec::new()),
        };
        let unchanged = attach(&pipeline(), &fake, AttachOptions::default());
        assert!(
            fake.asked.borrow().is_empty(),
            "nothing is asked without the opt-in"
        );
        assert_eq!(unchanged.models.len(), 1);
        let mut known = pipeline();
        known
            .table_types
            .insert("p.raw.v_orders".into(), "VIEW".into());
        assert!(is_opaque_view(&known, "p.raw.v_orders"));
        let trace = known.trace_column(&crate::ColumnRef::new("p.mart.report", "total"));
        assert!(
            trace.unknown.iter().any(|(_, r)| r == "opaque_view"),
            "{trace:?}"
        );
        let stop = trace
            .hops
            .iter()
            .find(|h| h.reason.as_deref() == Some("opaque_view"))
            .unwrap();
        assert_eq!(stop.model, "p.raw.v_orders");
        // a table of unknown type is a source, as before
        let plain = pipeline().trace_column(&crate::ColumnRef::new("p.mart.report", "total"));
        assert!(plain.unknown.is_empty());
    }

    #[test]
    fn definitions_become_models_and_unreadable_ones_are_gaps() {
        let mut tables = BTreeMap::new();
        tables.insert(
            "p.raw.v_orders".to_string(),
            meta("VIEW", Some("SELECT id, amount AS total FROM raw.orders")),
        );
        let fake = Fake {
            tables,
            asked: RefCell::new(Vec::new()),
        };
        let out = attach(
            &pipeline(),
            &fake,
            AttachOptions {
                fetch: true,
                billed: false,
            },
        );
        let view = &out.models["p.raw.v_orders"];
        assert_eq!(view.kind, ModelKind::View);
        assert_eq!(view.fetched_from, FREE_SOURCE);
        assert!(view.sql.contains("p.raw.orders"), "{}", view.sql);
        assert!(view.fetched_at.ends_with('Z'));
        // the view's own read was asked for too, and could not be read
        assert!(fake.asked.borrow().contains(&"p.raw.orders".to_string()));
        assert!(out
            .diagnostics
            .iter()
            .any(|d| d.code == "view_definition_unreadable" && d.model == "p.raw.orders"));
        let trace = out.trace_column(&crate::ColumnRef::new("p.mart.report", "total"));
        assert!(
            trace
                .upstream
                .iter()
                .any(|c| c.table == "p.raw.orders" && c.column == "amount"),
            "{trace:?}"
        );
    }
}
