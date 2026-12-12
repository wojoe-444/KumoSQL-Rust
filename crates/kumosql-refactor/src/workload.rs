//! What runs against a project, how often, and what it measured, from job history.
//!
//! [`workload`] sorts every counted job (cache hits, dry runs, failed jobs and script parents whose
//! children are present are left out, as are unmeasured jobs: a missing measurement is never zero)
//! into a **build** of a model (it writes the model's table), a **write** to a declared source (kept
//! for its time only), or a **read** of the outermost nodes it read. Reads are grouped into templates
//! by their query text, so a dashboard tile run 300 times is one template with 300 runs. Query text
//! never leaves this module: a template's JSON form shows a hash.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use kumosql_pipeline::Pipeline;
use serde_json::{json, Value};

use crate::costs::{is_temporary, outermost, resolve_observed, ObservedJob, Resolution};
use crate::util::{median, parse_iso, sha256_hex};

/// Measured totals over a set of jobs.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Runs {
    pub jobs: u64,
    pub bytes_processed: u64,
    pub bytes_billed: u64,
    pub slot_ms: u64,
    pub times: Vec<String>,
}

impl Runs {
    pub fn add(&mut self, job: &ObservedJob) {
        self.jobs += 1;
        self.bytes_processed += job.total_bytes_processed.unwrap_or(0);
        self.bytes_billed += job.total_bytes_billed.unwrap_or(0);
        self.slot_ms += job.total_slot_ms.unwrap_or(0);
        if let Some(t) = &job.creation_time {
            self.times.push(t.clone());
        }
    }

    /// `(bytes_processed, bytes_billed, slot_ms)` per run.
    pub fn per_run(&self) -> (f64, f64, f64) {
        if self.jobs == 0 {
            return (0.0, 0.0, 0.0);
        }
        let n = self.jobs as f64;
        (
            self.bytes_processed as f64 / n,
            self.bytes_billed as f64 / n,
            self.slot_ms as f64 / n,
        )
    }

    pub fn to_json(&self) -> Value {
        json!({"jobs": self.jobs, "bytes_processed": self.bytes_processed,
               "bytes_billed": self.bytes_billed, "slot_ms": self.slot_ms})
    }
}

/// Reads that ran the same query text (or, without text, read the same nodes).
#[derive(Debug, Clone, PartialEq)]
pub struct ReadTemplate {
    pub id: String,
    pub nodes: Vec<String>,
    /// For the cost model only; never serialized.
    pub sql: Option<String>,
    pub runs: Runs,
    pub readers: BTreeSet<String>,
}

impl ReadTemplate {
    pub fn to_json(&self, days: f64) -> Value {
        json!({
            "id": self.id, "nodes": self.nodes, "has_query_text": self.sql.is_some(),
            "runs": self.runs.jobs,
            "runs_per_day": if days > 0.0 { json!(self.runs.jobs as f64 / days) } else { Value::Null },
            "readers": self.readers.len(), "measured": self.runs.to_json(),
        })
    }
}

/// How one node is used.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeUse {
    pub node: String,
    pub kind: String,
    pub builds: Runs,
    pub reads: Runs,
    pub writes: Vec<String>,
    pub readers: BTreeSet<String>,
}

impl NodeUse {
    fn new(node: &str, kind: &str) -> Self {
        NodeUse {
            node: node.into(),
            kind: kind.into(),
            builds: Runs::default(),
            reads: Runs::default(),
            writes: Vec::new(),
            readers: BTreeSet::new(),
        }
    }

    /// Refreshes per day from the spacing of observed builds; `None` with fewer than two.
    pub fn builds_per_day(&self) -> Option<f64> {
        let mut times: Vec<DateTime<Utc>> = self
            .builds
            .times
            .iter()
            .filter_map(|t| parse_iso(t))
            .collect();
        times.sort();
        if times.len() < 2 {
            return None;
        }
        let span = (*times.last()? - times[0]).num_milliseconds() as f64 / 86_400_000.0;
        (span > 0.0).then(|| (times.len() - 1) as f64 / span)
    }

    pub fn to_json(&self, days: f64) -> Value {
        json!({
            "node": self.node, "kind": self.kind, "builds": self.builds.to_json(),
            "builds_per_day": self.builds_per_day(), "reads": self.reads.to_json(),
            "reads_per_day": if days > 0.0 { json!(self.reads.jobs as f64 / days) } else { Value::Null },
            "readers": self.readers.len(), "source_writes": self.writes.len(),
        })
    }
}

/// The workload of a project over a window.
#[derive(Debug, Clone, PartialEq)]
pub struct Workload {
    pub start: Option<String>,
    pub end: Option<String>,
    pub days: f64,
    pub nodes: BTreeMap<String, NodeUse>,
    pub templates: BTreeMap<String, ReadTemplate>,
    pub excluded: BTreeMap<String, u64>,
    pub unplaced: u64,
}

impl Workload {
    pub fn build_times(&self, node: &str) -> Vec<DateTime<Utc>> {
        let mut out: Vec<DateTime<Utc>> = self
            .nodes
            .get(node)
            .map(|u| u.builds.times.iter().filter_map(|t| parse_iso(t)).collect())
            .unwrap_or_default();
        out.sort();
        out
    }

    pub fn to_json(&self) -> Value {
        let mut templates: Vec<&ReadTemplate> = self.templates.values().collect();
        templates.sort_by(|a, b| {
            b.runs
                .slot_ms
                .cmp(&a.runs.slot_ms)
                .then(b.runs.bytes_billed.cmp(&a.runs.bytes_billed))
                .then(a.id.cmp(&b.id))
        });
        json!({
            "window": {"start": self.start, "end": self.end, "days": self.days},
            "nodes": self.nodes.values().map(|n| n.to_json(self.days)).collect::<Vec<_>>(),
            "templates": templates.iter().map(|t| t.to_json(self.days)).collect::<Vec<_>>(),
            "excluded": self.excluded,
            "unplaced_jobs": self.unplaced,
        })
    }
}

fn reader_key(job: &ObservedJob) -> String {
    let label = job.labels.get("reader").cloned().unwrap_or_default();
    let who = [&job.user_email, &label, &job.query, &job.job_id]
        .into_iter()
        .find(|s| !s.is_empty())
        .cloned()
        .unwrap_or_default();
    sha256_hex(&who)[..16].to_string()
}

fn template_id(sql: Option<&str>, nodes: &[String]) -> String {
    let text = match sql {
        Some(sql) => sql.split_whitespace().collect::<Vec<_>>().join(" "),
        None => format!("nodes:{}", nodes.join(",")),
    };
    format!("t-{}", &sha256_hex(&text)[..12])
}

/// Group jobs against inline `(name, sql)` models, deriving the window from observed times.
///
/// ```
/// use kumosql_refactor::{costs::ObservedJob, workload::workload_sql};
///
/// let jobs = [ObservedJob::read("active", 12)];
/// let usage = workload_sql([("active", "SELECT 1 AS id")], &jobs);
/// assert_eq!(usage.nodes["active"].reads.jobs, 1);
/// ```
pub fn workload_sql(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    jobs: &[ObservedJob],
) -> Workload {
    workload(&Pipeline::from_queries(models, None), jobs, None)
}

/// Like [`workload_sql`] for a query or script. DDL can declare sources and a bare query is `query`.
pub fn workload_script(sql: &str, jobs: &[ObservedJob]) -> Workload {
    workload(&Pipeline::from_sql(sql), jobs, None)
}

/// Like [`workload_sql`] for `(name, sqlx)` definitions, resolving config and `ref()` in memory.
pub fn workload_sqlx(
    models: impl IntoIterator<Item = (impl AsRef<str>, impl Into<String>)>,
    jobs: &[ObservedJob],
) -> kumosql_pipeline::Result<Workload> {
    Ok(workload(&crate::costs::inline_sqlx(models)?, jobs, None))
}

/// Sort job history into builds, source writes and read templates per node.
pub fn workload(pipeline: &Pipeline, jobs: &[ObservedJob], days: Option<f64>) -> Workload {
    let parents: BTreeSet<&String> = jobs
        .iter()
        .filter(|j| !j.parent_job_id.is_empty())
        .map(|j| &j.parent_job_id)
        .collect();
    let upstream = pipeline.upstream();
    let mut nodes: BTreeMap<String, NodeUse> = BTreeMap::new();
    for (key, model) in &pipeline.models {
        nodes.insert(key.clone(), NodeUse::new(key, model.kind.as_str()));
    }
    for key in pipeline.sources.keys() {
        nodes
            .entry(key.clone())
            .or_insert_with(|| NodeUse::new(key, "source"));
    }
    let mut templates: BTreeMap<String, ReadTemplate> = BTreeMap::new();
    let mut excluded: BTreeMap<String, u64> = BTreeMap::new();
    let mut unplaced = 0;
    let mut times: Vec<String> = Vec::new();
    for job in jobs {
        let skip = if !job.counted() {
            Some(if job.cache_hit {
                "cache_hit"
            } else {
                "dry_run"
            })
        } else if !job.job_id.is_empty() && parents.contains(&job.job_id) {
            Some("script_parent")
        } else if job.error_result.as_ref().is_some_and(crate::util::truthy) {
            Some("failed")
        } else if !job.measured() {
            Some("unmeasured")
        } else {
            None
        };
        if let Some(reason) = skip {
            *excluded.entry(reason.into()).or_default() += 1;
            continue;
        }
        if let Some(t) = &job.creation_time {
            times.push(t.clone());
        }
        if let Some(destination) = &job.destination_table {
            if !is_temporary(destination) {
                if let Resolution::Matched(key) = resolve_observed(pipeline, destination) {
                    if let Some(usage) = nodes.get_mut(&key) {
                        if usage.kind == "source" {
                            if let Some(t) = &job.creation_time {
                                usage.writes.push(t.clone());
                            }
                        } else {
                            usage.builds.add(job);
                        }
                        continue;
                    }
                }
            }
        }
        let refs: Vec<String> = job
            .referenced_tables
            .iter()
            .filter_map(|r| match resolve_observed(pipeline, r) {
                Resolution::Matched(k) if nodes.contains_key(&k) => Some(k),
                _ => None,
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let outer = outermost(upstream, &refs);
        if outer.is_empty() {
            unplaced += 1;
            continue;
        }
        let reader = reader_key(job);
        for node in &outer {
            if let Some(usage) = nodes.get_mut(node) {
                usage.reads.add(job);
                usage.readers.insert(reader.clone());
            }
        }
        let sql = Some(job.query.trim()).filter(|s| !s.is_empty());
        let id = template_id(sql, &outer);
        let template = templates.entry(id.clone()).or_insert_with(|| ReadTemplate {
            id,
            nodes: outer.clone(),
            sql: sql.map(str::to_string),
            runs: Runs::default(),
            readers: BTreeSet::new(),
        });
        template.runs.add(job);
        template.readers.insert(reader);
    }
    let start = times.iter().min().cloned();
    let end = times.iter().max().cloned();
    let days = days.unwrap_or_else(|| {
        match (
            start.as_deref().and_then(parse_iso),
            end.as_deref().and_then(parse_iso),
        ) {
            (Some(s), Some(e)) => ((e - s).num_milliseconds() as f64 / 86_400_000.0).max(1.0),
            _ => 1.0,
        }
    });
    Workload {
        start,
        end,
        days,
        nodes,
        templates,
        excluded,
        unplaced,
    }
}

/// Rate of a periodic job from its run times; `None` with fewer than two runs.
pub fn runs_per_day(times: &[String]) -> Option<f64> {
    let mut parsed: Vec<DateTime<Utc>> = times.iter().filter_map(|t| parse_iso(t)).collect();
    parsed.sort();
    if parsed.len() < 2 {
        return None;
    }
    let gaps: Vec<f64> = parsed
        .windows(2)
        .map(|w| (w[1] - w[0]).num_milliseconds() as f64 / 1000.0)
        .collect();
    let gap = median(&gaps)?;
    (gap > 0.0).then(|| 86_400.0 / gap)
}
