//! The six questions of the asset index, each one bounded answer (about 2 KB) that lists what it
//! could not see.
//!
//! [`Asker::writers`], [`Asker::readers`], [`Asker::freshness`], [`Asker::owner`],
//! [`Asker::where_defined`] and [`Asker::references`] read an index (opened read-only by every
//! caller that only asks) and return an [`Answer`], rendered the same way by the command line and
//! the agent-facing server ([`crate::answer::render`]). Every answer has an `unknown` list: job
//! history for a project that was not ingested or not accessible, a history window that does not
//! reach back far enough, files that were too large to scan, custom SQL that did not parse.
//!
//! Why a gap is named per project: BigQuery logs a query in the project that *runs* it, not in the
//! project that owns the table it reads. "Who outside its project read table X" is therefore only
//! as complete as the job history of the other projects, and the answer names each project it
//! knows of whose history is missing.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use chrono::{DateTime, Duration, Utc};
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};

use super::principals as P;
use super::references::{decode_text, file_name_references, scan_text, NameBook, Target};
use super::store::{iso, parse_time_text, project_of, AssetIndex, DefinitionRow, RefRow};
use crate::answer::{clip, Answer, ToolError};
use crate::bi_workbook::tableau::py_repr;
use crate::json::J;

/// Projects named one by one in a coverage gap; the rest are counted.
pub const NAMED_PROJECTS: usize = 4;

fn since_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"(?i)^\s*(\d+(?:\.\d+)?)\s*(h|d|w|m|y)\s*$").expect("valid pattern")
    })
}

/// `90d`, `12w`, `6m`, `24h`, `1y` (before `now`), or an ISO date or time; `None` for no limit.
pub fn parse_since(
    text: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>, ToolError> {
    let Some(text) = text.filter(|t| !t.is_empty()) else {
        return Ok(None);
    };
    if let Some(found) = since_pattern().captures(text) {
        let number: f64 = found[1].parse().unwrap_or(0.0);
        let days = match found[2].to_lowercase().as_str() {
            "h" => 1.0 / 24.0,
            "d" => 1.0,
            "w" => 7.0,
            "m" => 30.0,
            _ => 365.0,
        };
        let seconds = (number * days * 86_400.0).round() as i64;
        return Ok(Some(now - Duration::seconds(seconds)));
    }
    match parse_time_text(text) {
        Some(time) => Ok(Some(time)),
        None => Err(
            ToolError::new(format!("since {} is not a time", py_repr(&clip(text, 40)))).with_next(
                "Give a duration back from now (90d, 12w, 6m, 24h) or a date (2026-09-01).",
            ),
        ),
    }
}

fn best(a: &str, b: &str) -> String {
    super::store::best_confidence(a, b)
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

fn hours(delta: Duration) -> f64 {
    delta.num_milliseconds() as f64 / 3_600_000.0
}

fn first10(text: &str) -> String {
    text.chars().take(10).collect()
}

fn clean(item: Map<String, Value>) -> Value {
    Value::Object(
        item.into_iter()
            .filter(|(_, v)| {
                !(v.is_null()
                    || v.as_str() == Some("")
                    || v.as_array().is_some_and(|a| a.is_empty()))
            })
            .collect(),
    )
}

fn text_or_null(text: &str) -> Value {
    if text.is_empty() {
        Value::Null
    } else {
        Value::String(text.to_string())
    }
}

/// What job history the index holds.
struct History {
    /// project (folded) -> (jobs, first, last)
    projects: BTreeMap<String, (usize, Option<String>, Option<String>)>,
    covers: BTreeSet<String>,
    unavailable: BTreeMap<String, String>,
    known: BTreeSet<String>,
    sources: usize,
    no_tables: i64,
}

/// The jobs of one principal and project that read a table.
struct ReadGroup {
    kind: String,
    jobs: BTreeSet<String>,
    first: Option<String>,
    last: Option<String>,
    all_job: bool,
}

/// `((shown principal, project), (loads, last load))`.
type Loaded = ((Option<String>, String), (u64, String));

/// One observed principal row before it is shown.
struct PrincipalRow {
    principal: String,
    kind: String,
    project: String,
    jobs: u64,
    first: Option<String>,
    last: Option<String>,
    confidence: String,
    role: String,
}

/// The name a table is spelled with in the index (its key when unknown).
pub fn answer_name(index: &AssetIndex, key: &str) -> String {
    index
        .asset(key)
        .map(|a| a.name.clone())
        .unwrap_or_else(|| key.to_string())
}

/// Answers over one index. `mode` is how job-history identities are shown (`show`, `redact`,
/// `hide`; see [`super::principals`]).
pub struct Asker<'a> {
    pub index: &'a AssetIndex,
    pub mode: String,
    pub salt: String,
    pub now: DateTime<Utc>,
    /// Reject stale job history instead of returning an answer with a coverage warning.
    pub strict_freshness: bool,
}

impl<'a> Asker<'a> {
    pub fn new(index: &'a AssetIndex, principals: &str, now: Option<DateTime<Utc>>) -> Self {
        Asker {
            index,
            mode: if P::MODES.contains(&principals) {
                principals
            } else {
                "redact"
            }
            .to_string(),
            salt: index.salt().to_string(),
            now: now.unwrap_or_else(Utc::now),
            strict_freshness: false,
        }
    }

    /// Reject answers whose newest relevant job is more than two days old.
    /// Missing history is still reported separately as unknown coverage.
    #[must_use]
    pub fn with_strict_freshness(mut self) -> Self {
        self.strict_freshness = true;
        self
    }

    // ------------------------------------------------------------------------------------- shared

    /// The one table `text` names, or an error that says what to give instead.
    pub fn need_table(&self, text: &str) -> Result<String, ToolError> {
        let (key, close) = self.index.resolve(text);
        if let Some(key) = key {
            return Ok(key);
        }
        if self.index.is_empty() {
            return Err(ToolError::new("the asset index is empty")
                .with_next("Add a source first: kumosql asset-index add --dataform DIR."));
        }
        if let Some(first) = close.first() {
            return Err(ToolError::new(format!(
                "no single table matches {}",
                py_repr(&clip(text, 80))
            ))
            .with_next(format!(
                "Did you mean {first}? Give the table as dataset.table or the full key."
            ))
            .with("candidates", json!(close)));
        }
        Err(ToolError::new(format!(
            "no table named {} in the asset index",
            py_repr(&clip(text, 80))
        ))
        .with_next("Check the spelling, or ingest the source that defines or reads it."))
    }

    fn principal(&self, principal: &str, kind: &str) -> Option<String> {
        P::shown(principal, kind, &self.mode, &self.salt)
    }

    fn history(&self) -> History {
        let data = &self.index.data;
        let mut projects: BTreeMap<String, (usize, Option<String>, Option<String>)> =
            BTreeMap::new();
        for job in data.jobs.values() {
            let entry = projects
                .entry(job.project.to_lowercase())
                .or_insert((0, None, None));
            entry.0 += 1;
            if let Some(created) = &job.created {
                if entry.1.as_ref().is_none_or(|f| created < f) {
                    entry.1 = Some(created.clone());
                }
                if entry.2.as_ref().is_none_or(|l| created > l) {
                    entry.2 = Some(created.clone());
                }
            }
        }
        let mut covers = BTreeSet::new();
        let mut no_tables = 0;
        let mut sources = 0;
        for source in self.index.sources() {
            if source.kind != "job_history" || source.location.starts_with("coverage:") {
                continue;
            }
            sources += 1;
            if let Some(Value::Array(items)) = source.summary.get("covers") {
                covers.extend(items.iter().filter_map(Value::as_str).map(str::to_string));
            }
            no_tables += source
                .summary
                .get("no_tables")
                .and_then(Value::as_i64)
                .unwrap_or(0);
        }
        let unavailable: BTreeMap<String, String> = data
            .gaps
            .values()
            .filter(|g| g.scope.starts_with("project:") && g.what == "job history")
            .map(|g| {
                (
                    g.scope
                        .split_once(':')
                        .map(|(_, p)| p)
                        .unwrap_or("")
                        .to_string(),
                    g.reason.clone(),
                )
            })
            .collect();
        let mut known: BTreeSet<String> = BTreeSet::new();
        known.extend(
            data.assets
                .values()
                .filter(|a| !a.project.is_empty())
                .map(|a| a.project.to_lowercase()),
        );
        known.extend(
            data.edges
                .values()
                .filter(|e| !e.actor_project.is_empty())
                .map(|e| e.actor_project.to_lowercase()),
        );
        known.extend(
            data.sources
                .values()
                .filter(|s| !s.project.is_empty())
                .map(|s| s.project.to_lowercase()),
        );
        known.extend(projects.keys().cloned());
        known.extend(unavailable.keys().cloned());
        known.extend(covers.iter().cloned());
        known.remove("");
        History {
            projects,
            covers,
            unavailable,
            known,
            sources,
            no_tables,
        }
    }

    /// Name what job history could not show for this question (`what`: `reads`, `writes` or `loads`).
    fn coverage(
        &self,
        answer: &mut Answer,
        history: &History,
        table_project: &str,
        since: Option<DateTime<Utc>>,
        what: &str,
        outside_only: bool,
    ) -> Result<(), ToolError> {
        let mut covered: BTreeSet<String> = history.projects.keys().cloned().collect();
        covered.extend(history.covers.iter().cloned());
        if history.sources == 0 && covered.is_empty() {
            answer.unknown(
                format!("observed {what}"),
                "no job history in the index, so only code is listed; add an INFORMATION_SCHEMA.JOBS export with kumosql asset-index add --job-history FILE",
            );
            return Ok(());
        }
        for (project, reason) in &history.unavailable {
            if outside_only && project == table_project {
                continue;
            }
            answer.unknown(
                format!("job history for project {project}"),
                format!("not accessible: {reason}"),
            );
        }
        let mut missing: Vec<String> = history
            .known
            .iter()
            .filter(|p| !covered.contains(*p) && !history.unavailable.contains_key(*p))
            .filter(|p| !(outside_only && p.as_str() == table_project))
            .cloned()
            .collect();
        if !table_project.is_empty() {
            if let Some(at) = missing.iter().position(|p| p == table_project) {
                missing.remove(at);
                answer.unknown(
                    format!("job history for project {table_project}"),
                    format!("not ingested: {what} run in {table_project} (the table's own project) are not seen"),
                );
            }
        }
        for project in missing.iter().take(NAMED_PROJECTS) {
            answer.unknown(
                format!("job history for project {project}"),
                format!("not ingested: {what} run in {project} are not seen"),
            );
        }
        if missing.len() > NAMED_PROJECTS {
            let named: Vec<&str> = missing[NAMED_PROJECTS..]
                .iter()
                .take(6)
                .map(String::as_str)
                .collect();
            answer.unknown(
                format!(
                    "job history for {} more projects",
                    missing.len() - NAMED_PROJECTS
                ),
                format!("not ingested: {}", named.join(", ")),
            );
        }
        if what == "reads" {
            answer.unknown(
                "reads run in other projects",
                "a query is logged in the project that runs it, so a read run from a project whose job history is not in the index is not seen",
            );
        }
        let windows: Vec<(&String, &String, Option<&String>)> = history
            .projects
            .iter()
            .filter(|(p, v)| v.1.is_some() && !(outside_only && p.as_str() == table_project))
            .map(|(p, v)| (p, v.1.as_ref().expect("filtered"), v.2.as_ref()))
            .collect();
        if let Some(since) = since {
            let mut late: Vec<(&String, &String)> = windows
                .iter()
                .filter(|(_, first, _)| parse_time_text(first).is_some_and(|f| f > since))
                .map(|(p, first, _)| (*p, *first))
                .collect();
            late.sort();
            if let Some((project, first)) = late.first() {
                let more = if late.len() > 1 {
                    format!(" ({} more projects start late too)", late.len() - 1)
                } else {
                    String::new()
                };
                answer.unknown(
                    format!("{what} before {} in project {project}", first10(first)),
                    format!("its job history starts at {first}; earlier {what} are not seen{more}"),
                );
            }
        }
        let lasts: Vec<DateTime<Utc>> = windows
            .iter()
            .filter_map(|(_, _, last)| last.and_then(|l| parse_time_text(l)))
            .collect();
        if let Some(newest) = lasts.iter().max() {
            if self.now - *newest > Duration::days(2) {
                let message = format!(
                    "stale job history: the newest job in the index is from {}; later {what} are not seen (export a newer job history and ingest it)",
                    iso(newest)
                );
                if self.strict_freshness {
                    return Err(ToolError::new(message));
                }
                // Bounded rendering may trim later coverage gaps.
                answer.summary.insert_str(0, "Stale job history. ");
                answer.unknown(format!("{what} after {}", first10(&iso(newest))), message);
            }
        }
        if history.no_tables > 0 {
            answer.unknown(
                "tables of some jobs",
                format!(
                    "{} job(s) had neither referenced tables nor query text that could be read",
                    history.no_tables
                ),
            );
        }
        Ok(())
    }

    fn source_gaps(&self, answer: &mut Answer, keys: &[String]) {
        let scopes: Vec<String> = keys.iter().map(|k| format!("table:{k}")).collect();
        for gap in self.index.gaps(&scopes).into_iter().take(3) {
            answer.unknown(gap.what.clone(), gap.reason.clone());
        }
    }

    fn definitions(&self, keys: &[String]) -> Vec<(DefinitionRow, String, String)> {
        let mut rows: Vec<(DefinitionRow, String, String)> = self
            .index
            .data
            .definitions
            .values()
            .filter(|d| keys.contains(&d.asset))
            .filter_map(|d| {
                let source = self.index.data.sources.get(&d.source)?;
                Some((d.clone(), source.kind.clone(), source.location.clone()))
            })
            .collect();
        rows.sort_by(|a, b| {
            ((a.0.kind == "codeowners"), &a.0.path).cmp(&((b.0.kind == "codeowners"), &b.0.path))
        });
        rows
    }

    fn key_fields(&self, answer: &mut Answer, key: &str, keys: &[String]) {
        answer.field("table", answer_name(self.index, key));
        if keys.len() > 1 {
            answer.field("also_matched", json!(keys[1..]));
        }
    }

    fn table_label(answer: &Answer) -> String {
        answer
            .fields
            .get("table")
            .and_then(J::as_str)
            .unwrap_or("")
            .to_string()
    }

    // ------------------------------------------------------------------------------------ writers

    /// What builds a table: the models and job files that write it in code, and the principals
    /// whose jobs wrote it in job history.
    pub fn writers(&self, table: &str, offset: usize) -> Result<Answer, ToolError> {
        let key = self.need_table(table)?;
        let keys = self.index.aliases(&key);
        let code = self.code_actors(&keys, "writes", "");
        let observed = self.observed_principals(&keys, "writes");
        let observed_items = self.principal_items(&observed, true);
        let definitions: Vec<(DefinitionRow, String, String)> = self
            .definitions(&keys)
            .into_iter()
            .filter(|(d, _, _)| d.kind != "codeowners")
            .collect();
        let mut parts = Vec::new();
        if !code.is_empty() {
            parts.push(format!("{} in code", code.len()));
        }
        if !observed_items.is_empty() {
            parts.push(format!("{} in job history", observed_items.len()));
        }
        let mut answer = Answer::new(format!(
            "{} is written by {}",
            answer_name(self.index, &key),
            if parts.is_empty() {
                "nothing the index has seen".to_string()
            } else {
                parts.join(" and ")
            }
        ));
        self.key_fields(&mut answer, &key, &keys);
        if !definitions.is_empty() {
            let items = definitions
                .iter()
                .map(|(d, kind, _)| definition_item(d, kind))
                .collect();
            answer.add_list("defined_in", items, None, 0, false);
        }
        let jobs: u64 = observed.iter().map(|r| r.jobs).sum();
        answer.add_list(
            "code_writers",
            code.iter().skip(offset).cloned().collect(),
            Some(code.len()),
            offset,
            true,
        );
        answer.add_list("observed_writers", observed_items.clone(), None, 0, false);
        answer.count("code_writers", json!(code.len()));
        answer.count("observed_writers", json!(observed_items.len()));
        answer.count("observed_jobs", json!(jobs));
        let history = self.history();
        self.coverage(
            &mut answer,
            &history,
            &project_of(&key),
            None,
            "writes",
            false,
        )?;
        if definitions.is_empty() && code.is_empty() {
            answer.unknown(
                "code that builds it",
                "no ingested project or job folder writes this table (it may be loaded by a tool outside them)",
            );
        }
        self.source_gaps(&mut answer, &keys);
        let label = Self::table_label(&answer);
        answer.next(format!(
            "freshness(table={}) for when it was last loaded; owner(...) for who answers for it.",
            py_repr(&label)
        ));
        Ok(answer)
    }

    /// Observed edges of a table grouped by principal and project, most jobs first.
    fn observed_principals(&self, keys: &[String], relation: &str) -> Vec<PrincipalRow> {
        let mut groups: IndexMap<(String, String), PrincipalRow> = IndexMap::new();
        for edge in self
            .index
            .edges_of(keys, relation)
            .filter(|e| e.origin == "observed")
        {
            let row = groups
                .entry((edge.actor.clone(), edge.actor_project.clone()))
                .or_insert(PrincipalRow {
                    principal: edge.actor.clone(),
                    kind: String::new(),
                    project: edge.actor_project.clone(),
                    jobs: 0,
                    first: None,
                    last: None,
                    confidence: edge.confidence.clone(),
                    role: String::new(),
                });
            let kind = edge
                .detail
                .get("principal_kind")
                .and_then(Value::as_str)
                .unwrap_or("");
            if kind > row.kind.as_str() {
                row.kind = kind.to_string();
            }
            let role = edge
                .detail
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("");
            if role > row.role.as_str() {
                row.role = role.to_string();
            }
            row.jobs += edge.count;
            if !edge.first_seen.is_empty()
                && row.first.as_ref().is_none_or(|f| &edge.first_seen < f)
            {
                row.first = Some(edge.first_seen.clone());
            }
            if !edge.last_seen.is_empty() && row.last.as_ref().is_none_or(|l| &edge.last_seen > l) {
                row.last = Some(edge.last_seen.clone());
            }
            if edge.confidence < row.confidence {
                row.confidence = edge.confidence.clone(); // the text minimum, as the original query takes it
            }
        }
        let mut rows: Vec<PrincipalRow> = groups.into_values().collect();
        rows.sort_by(|a, b| {
            b.jobs
                .cmp(&a.jobs)
                .then_with(|| a.principal.cmp(&b.principal))
        });
        rows
    }

    fn code_actors(&self, keys: &[String], relation: &str, outside: &str) -> Vec<Value> {
        let mut edges: Vec<&super::store::EdgeRow> = self
            .index
            .edges_of(keys, relation)
            .filter(|e| e.origin != "observed")
            .collect();
        edges.sort_by(|a, b| (&a.actor_kind, &a.actor).cmp(&(&b.actor_kind, &b.actor)));
        struct Item {
            actor: String,
            kind: String,
            project: String,
            origin: Vec<String>,
            confidence: String,
            path: String,
            first_seen: String,
            extra: BTreeMap<String, Value>,
        }
        let mut grouped: IndexMap<(String, String, String), Item> = IndexMap::new();
        for edge in edges {
            let item = grouped
                .entry((
                    edge.actor_kind.clone(),
                    edge.actor.clone(),
                    edge.actor_project.clone(),
                ))
                .or_insert(Item {
                    actor: edge.actor.clone(),
                    kind: edge.actor_kind.clone(),
                    project: edge.actor_project.clone(),
                    origin: Vec::new(),
                    confidence: "low".into(),
                    path: edge.path.clone(),
                    first_seen: edge.first_seen.clone(),
                    extra: BTreeMap::new(),
                });
            if !item.origin.contains(&edge.origin) {
                item.origin.push(edge.origin.clone());
            }
            item.confidence = best(&item.confidence, &edge.confidence);
            if edge.first_seen < item.first_seen {
                item.first_seen = edge.first_seen.clone();
            }
            for name in ["via", "statement", "schedule", "disabled", "type"] {
                if let Some(value) = edge.detail.get(name) {
                    let truthy =
                        !(value.is_null() || value.as_str() == Some("") || value == &json!(false));
                    if truthy {
                        let key = if name == "type" {
                            "exposure_type"
                        } else {
                            name
                        };
                        item.extra.insert(key.to_string(), value.clone());
                    }
                }
            }
        }
        let mut out = Vec::new();
        for item in grouped.into_values() {
            if !outside.is_empty() && item.project.to_lowercase() == outside {
                continue;
            }
            let mut origin = item.origin.clone();
            let confidence = if origin.contains(&"declared".to_string())
                && origin.contains(&"parsed".to_string())
            {
                "high".to_string()
            } else {
                item.confidence.clone()
            };
            origin.sort();
            let mut map = Map::new();
            map.insert("actor".into(), json!(item.actor));
            map.insert("kind".into(), json!(item.kind));
            map.insert("project".into(), text_or_null(&item.project));
            map.insert("origin".into(), json!(origin));
            map.insert("confidence".into(), json!(confidence));
            map.insert("path".into(), text_or_null(&item.path));
            for (k, v) in item.extra {
                map.insert(k, v);
            }
            map.insert("seen_since".into(), json!(first10(&item.first_seen)));
            out.push(clean(map));
        }
        out
    }

    fn principal_items(&self, rows: &[PrincipalRow], role_note: bool) -> Vec<Value> {
        struct Item {
            principal: Option<String>,
            project: String,
            jobs: u64,
            first: Option<String>,
            last: Option<String>,
            confidence: String,
            defines_view: bool,
        }
        let mut items: IndexMap<(Option<String>, String), Item> = IndexMap::new();
        for row in rows {
            let shown = self.principal(
                &row.principal,
                if row.kind.is_empty() {
                    "unknown"
                } else {
                    &row.kind
                },
            );
            // Under `hide` every principal is shown as nothing, so the raw one keeps distinct
            // principals apart (counted, never shown).
            let identity = if self.mode == "hide" {
                Some(row.principal.clone())
            } else {
                shown.clone()
            };
            let item = items
                .entry((identity, row.project.clone()))
                .or_insert(Item {
                    principal: shown,
                    project: row.project.clone(),
                    jobs: 0,
                    first: row.first.clone(),
                    last: row.last.clone(),
                    confidence: row.confidence.clone(),
                    defines_view: false,
                });
            item.jobs += row.jobs;
            item.first = [item.first.clone(), row.first.clone()]
                .into_iter()
                .flatten()
                .min();
            item.last = [item.last.clone(), row.last.clone()]
                .into_iter()
                .flatten()
                .max();
            if role_note && row.role == "define" {
                item.defines_view = true;
            }
        }
        let mut out: Vec<Item> = items.into_values().collect();
        let shown = |p: &Option<String>| p.clone().unwrap_or_else(|| "None".into());
        out.sort_by(|a, b| {
            b.jobs
                .cmp(&a.jobs)
                .then_with(|| shown(&a.principal).cmp(&shown(&b.principal)))
                .then_with(|| a.project.cmp(&b.project))
        });
        out.into_iter()
            .map(|item| {
                let mut map = Map::new();
                if let Some(p) = item.principal {
                    map.insert("principal".into(), json!(p));
                }
                if !item.project.is_empty() {
                    map.insert("project".into(), json!(item.project));
                }
                map.insert("jobs".into(), json!(item.jobs));
                if let Some(first) = item.first {
                    map.insert("first".into(), json!(first));
                }
                if let Some(last) = item.last {
                    map.insert("last".into(), json!(last));
                }
                map.insert("confidence".into(), json!(item.confidence));
                if item.defines_view {
                    map.insert("defines_view".into(), json!(true));
                }
                Value::Object(map)
            })
            .collect()
    }

    // ------------------------------------------------------------------------------------ readers

    /// Who read a table: the principals whose jobs read it (optionally `since` a time and only
    /// from outside its own project), by project, and the readers in code.
    pub fn readers(
        &self,
        table: &str,
        since: Option<&str>,
        outside_project: bool,
        code: bool,
        offset: usize,
    ) -> Result<Answer, ToolError> {
        let key = self.need_table(table)?;
        let keys = self.index.aliases(&key);
        let project = project_of(&key);
        if outside_project && project.is_empty() {
            return Err(ToolError::new(format!(
                "{} is known only without its project, so readers outside its project cannot be told apart",
                py_repr(&clip(table, 80))
            ))
            .with_next("Ingest the source with its project (--project P), or ask without outside_project."));
        }
        let start = parse_since(since, self.now)?;
        let start_text = start.map(|s| iso(&s));
        let data = &self.index.data;
        let mut groups: IndexMap<(String, String), ReadGroup> = IndexMap::new();
        let mut untimed: BTreeSet<&String> = BTreeSet::new();
        for r in data
            .job_refs
            .values()
            .filter(|r| r.role == "read" && keys.contains(&r.asset))
        {
            let Some(job) = data.jobs.get(&r.job_key) else {
                continue;
            };
            if start.is_some() && job.created.is_none() {
                untimed.insert(&job.job_key);
            }
            if job.failed {
                continue;
            }
            if let Some(start) = &start_text {
                match &job.created {
                    Some(created) if created >= start => {}
                    _ => continue,
                }
            }
            if outside_project && job.project.to_lowercase() == project {
                continue;
            }
            let group = groups
                .entry((job.principal.clone(), job.project.clone()))
                .or_insert_with(|| ReadGroup {
                    kind: job.principal_kind.clone(),
                    jobs: BTreeSet::new(),
                    first: None,
                    last: None,
                    all_job: true,
                });
            group.jobs.insert(job.job_key.clone());
            if let Some(created) = &job.created {
                if group.first.as_ref().is_none_or(|f| created < f) {
                    group.first = Some(created.clone());
                }
                if group.last.as_ref().is_none_or(|l| created > l) {
                    group.last = Some(created.clone());
                }
            }
            group.all_job &= job.refs_from == "job";
        }
        let mut rows: Vec<PrincipalRow> = groups
            .into_iter()
            .map(|((principal, project), group)| PrincipalRow {
                principal,
                kind: group.kind,
                project,
                jobs: group.jobs.len() as u64,
                first: group.first,
                last: group.last,
                confidence: if group.all_job { "high" } else { "medium" }.into(),
                role: String::new(),
            })
            .collect();
        rows.sort_by_key(|r| std::cmp::Reverse(r.jobs));
        let observed = self.principal_items(&rows, false);
        let mut by_project: IndexMap<String, (usize, u64)> = IndexMap::new();
        for item in &observed {
            let project = item
                .get("project")
                .and_then(Value::as_str)
                .unwrap_or("(unknown)")
                .to_string();
            let entry = by_project.entry(project).or_insert((0, 0));
            entry.0 += 1;
            entry.1 += item["jobs"].as_u64().unwrap_or(0);
        }
        let code_items = if code {
            self.code_actors(&keys, "reads", if outside_project { &project } else { "" })
        } else {
            Vec::new()
        };
        let unknown_project = if outside_project {
            code_items
                .iter()
                .filter(|i| i.get("project").is_none())
                .count()
        } else {
            0
        };
        let jobs: u64 = observed
            .iter()
            .map(|i| i["jobs"].as_u64().unwrap_or(0))
            .sum();
        let window = start
            .map(|s| format!(" since {}", first10(&iso(&s))))
            .unwrap_or_default();
        let scope = if outside_project {
            format!(" outside {project}")
        } else {
            String::new()
        };
        let history = self.history();
        let mut parts = Vec::new();
        if history.sources == 0 {
            parts.push(
                "no job history in the index, so who ran queries on it is unknown".to_string(),
            );
        } else if self.mode == "hide" {
            parts.push(format!(
                "read{window} from {} project(s){scope} in job history ({jobs} jobs)",
                by_project.len()
            ));
        } else {
            parts.push(format!(
                "read{window} by {} principal(s) in {} project(s){scope} in job history ({jobs} jobs)",
                observed.len(),
                by_project.len()
            ));
        }
        if code {
            parts.push(format!("{} reader(s) in code{scope}", code_items.len()));
        }
        let mut answer = Answer::new(format!(
            "{}: {}",
            answer_name(self.index, &key),
            parts.join("; ")
        ));
        self.key_fields(&mut answer, &key, &keys);
        if let Some(start) = &start {
            answer.field("since", iso(start));
        }
        if outside_project {
            answer.field("outside_project", project.clone());
        }
        answer.field("principals", self.mode.clone());
        if self.mode != "hide" {
            answer.add_list(
                "readers",
                observed.iter().skip(offset).cloned().collect(),
                Some(observed.len()),
                offset,
                true,
            );
        }
        let mut projects: Vec<(String, (usize, u64))> = by_project.into_iter().collect();
        projects.sort_by_key(|p| std::cmp::Reverse(p.1 .1));
        let project_items: Vec<Value> = projects
            .iter()
            .map(|(p, (readers, jobs))| json!({"project": p, "readers": readers, "jobs": jobs}))
            .collect();
        let project_count = project_items.len();
        answer.add_list("by_project", project_items, None, 0, self.mode == "hide");
        let code_count = code_items.len();
        answer.add_list("code_readers", code_items, None, 0, false);
        answer.count("observed_readers", json!(observed.len()));
        answer.count("observed_jobs", json!(jobs));
        answer.count("projects", json!(project_count));
        answer.count("code_readers", json!(code_count));
        self.coverage(
            &mut answer,
            &history,
            &project,
            start,
            "reads",
            outside_project,
        )?;
        if !untimed.is_empty() {
            answer.unknown(
                "jobs without a time",
                format!(
                    "{} job(s) that read it carry no creation time, so whether they fall in the window is unknown",
                    untimed.len()
                ),
            );
        }
        if unknown_project > 0 {
            answer.unknown(
                "project of some code readers",
                format!(
                    "{unknown_project} reader(s) in code (workbooks without a billing project) run in an unknown project; they are listed, though they may run inside it"
                ),
            );
        }
        self.source_gaps(&mut answer, &keys);
        let label = Self::table_label(&answer);
        answer.next(format!(
            "writers(table={}) for what builds it; references(name=...) for where it is named in code and docs.",
            py_repr(&label)
        ));
        Ok(answer)
    }

    // ---------------------------------------------------------------------------------- freshness

    fn loads(&self, keys: &[String]) -> Vec<(Option<String>, &super::store::JobRow)> {
        let data = &self.index.data;
        let mut out: Vec<(Option<String>, &super::store::JobRow)> = data
            .job_refs
            .values()
            .filter(|r| r.role == "write" && keys.contains(&r.asset))
            .filter_map(|r| data.jobs.get(&r.job_key))
            .map(|j| (j.ended.clone().or_else(|| j.created.clone()), j))
            .collect();
        out.sort_by(|a, b| b.0.cmp(&a.0));
        out
    }

    /// When a table was last loaded, its typical interval, and whether it is on schedule, late or
    /// failing; a view is as fresh as the tables it reads.
    pub fn freshness(&self, table: &str) -> Result<Answer, ToolError> {
        let key = self.need_table(table)?;
        let keys = self.index.aliases(&key);
        if self
            .definitions(&keys)
            .iter()
            .any(|(d, _, _)| d.kind == "view")
        {
            return self.view_freshness(&key, &keys);
        }
        let loads = self.loads(&keys);
        let good: Vec<&(Option<String>, &super::store::JobRow)> = loads
            .iter()
            .filter(|(at, j)| !j.failed && at.is_some())
            .collect();
        let failed: Vec<&(Option<String>, &super::store::JobRow)> =
            loads.iter().filter(|(_, j)| j.failed).collect();
        let history = self.history();
        let name = answer_name(self.index, &key);
        if good.is_empty() {
            let mut answer = Answer::new(format!(
                "no load of {name} was seen in job history{}",
                if failed.is_empty() {
                    String::new()
                } else {
                    format!(" ({} failed attempts)", failed.len())
                }
            ));
            self.key_fields(&mut answer, &key, &keys);
            answer.count("loads", json!(0));
            answer.count("failed_loads", json!(failed.len()));
            self.coverage(
                &mut answer,
                &history,
                &project_of(&key),
                None,
                "loads",
                false,
            )?;
            answer.unknown(
                "freshness",
                "only observed loads are counted: a table loaded by streaming inserts, a transfer service or a project whose job history is not ingested shows no load here",
            );
            let label = Self::table_label(&answer);
            answer.next(format!(
                "writers(table={}) for what is meant to build it.",
                py_repr(&label)
            ));
            return Ok(answer);
        }
        let mut times: Vec<DateTime<Utc>> = good
            .iter()
            .filter_map(|(at, _)| at.as_deref().and_then(parse_time_text))
            .collect();
        times.sort();
        let last = *times.last().expect("at least one load");
        let recent = &times[times.len().saturating_sub(51)..];
        let gaps: Vec<f64> = recent
            .windows(2)
            .filter(|w| w[1] > w[0])
            .map(|w| hours(w[1] - w[0]))
            .collect();
        let typical = (gaps.len() >= 2).then(|| round1(median(&gaps)));
        let newest = history
            .projects
            .values()
            .filter_map(|v| v.2.as_deref().and_then(parse_time_text))
            .max();
        let age = round1(hours(self.now - last));
        let (mut status, mut why) = match typical {
            None => ("unknown".to_string(), "fewer than three loads were seen, so no schedule can be told".to_string()),
            Some(typical) if newest.is_some_and(|n| hours(n - last) > 2.0 * typical) => (
                "late".to_string(),
                format!(
                    "job history runs to {} and shows no load in more than twice the typical {typical} h",
                    iso(&newest.expect("checked"))
                ),
            ),
            Some(typical) if age > 2.0 * typical => (
                "unknown".to_string(),
                format!(
                    "no load in {age} h, but job history ends at {}; later loads are not seen",
                    newest.map(|n| iso(&n)).unwrap_or_else(|| "an unknown time".into())
                ),
            ),
            Some(typical) => ("on_schedule".to_string(), format!("last load {age} h ago, typical interval {typical} h")),
        };
        let failed_after: Vec<&&(Option<String>, &super::store::JobRow)> = failed
            .iter()
            .filter(|(at, _)| {
                at.as_deref()
                    .and_then(parse_time_text)
                    .is_some_and(|t| t > last)
            })
            .collect();
        if let Some(newest_failure) = failed_after.first() {
            status = "failing".into();
            why = format!(
                "{} load attempt(s) after the last good one failed, the newest at {}",
                failed_after.len(),
                newest_failure.0.as_deref().unwrap_or("")
            );
        }
        let mut by: IndexMap<(Option<String>, String), (u64, String)> = IndexMap::new();
        for (at, job) in &good {
            let shown = self.principal(&job.principal, &job.principal_kind);
            let entry = by
                .entry((shown, job.project.clone()))
                .or_insert((0, at.clone().unwrap_or_default()));
            entry.0 += 1;
        }
        let mut answer = Answer::new(format!(
            "{name} was last loaded {} ({age} h ago); {}: {why}",
            iso(&last),
            status.replace('_', " ")
        ));
        self.key_fields(&mut answer, &key, &keys);
        answer.field("last_load", iso(&last));
        answer.field("age_hours", json!(age));
        answer.field("status", status.clone());
        answer.field(
            "typical_interval_hours",
            typical.map(|t| json!(t)).unwrap_or(Value::Null),
        );
        if let Some((at, _)) = failed.first() {
            answer.field("last_failed_attempt", json!(at));
        }
        answer.count("loads", json!(good.len()));
        answer.count("failed_loads", json!(failed.len()));
        answer.count("first_load", json!(iso(&times[0])));
        let mut statements: IndexMap<String, usize> = IndexMap::new();
        for (_, job) in &good {
            let statement = [&job.statement_type, &job.job_type]
                .into_iter()
                .find(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| "unknown".into());
            *statements.entry(statement).or_default() += 1;
        }
        let mut statements: Vec<(String, usize)> = statements.into_iter().collect();
        statements.sort_by_key(|s| std::cmp::Reverse(s.1));
        answer.field(
            "statements",
            Value::Object(statements.into_iter().map(|(k, v)| (k, json!(v))).collect()),
        );
        let mut loaded: Vec<Loaded> = by.into_iter().collect();
        loaded.sort_by_key(|l| std::cmp::Reverse(l.1 .0));
        let loaded_by = loaded
            .into_iter()
            .map(|((principal, project), (loads, last))| {
                let mut map = Map::new();
                if let Some(p) = principal {
                    map.insert("principal".into(), json!(p));
                }
                if !project.is_empty() {
                    map.insert("project".into(), json!(project));
                }
                map.insert("loads".into(), json!(loads));
                map.insert("last".into(), json!(last));
                Value::Object(map)
            })
            .collect();
        answer.add_list("loaded_by", loaded_by, None, 0, false);
        self.coverage(
            &mut answer,
            &history,
            &project_of(&key),
            None,
            "loads",
            false,
        )?;
        answer.unknown(
            "other ways in",
            "streaming inserts, transfer services and loads run in projects whose job history is not ingested do not appear",
        );
        let label = Self::table_label(&answer);
        answer.next(format!(
            "readers(table={}, since='30d') for who used it since.",
            py_repr(&label)
        ));
        Ok(answer)
    }

    fn view_freshness(&self, key: &str, keys: &[String]) -> Result<Answer, ToolError> {
        let data = &self.index.data;
        let writers: BTreeSet<&String> = data
            .edges
            .values()
            .filter(|e| e.relation == "writes" && e.origin != "observed" && keys.contains(&e.asset))
            .map(|e| &e.actor)
            .collect();
        let inputs: BTreeSet<&String> = data
            .edges
            .values()
            .filter(|e| {
                e.relation == "reads" && e.origin != "observed" && writers.contains(&e.actor)
            })
            .map(|e| &e.asset)
            .collect();
        let mut items: Vec<(String, Option<String>)> = inputs
            .into_iter()
            .map(|asset| {
                let last = data
                    .job_refs
                    .values()
                    .filter(|r| &r.asset == asset && r.role == "write")
                    .filter_map(|r| data.jobs.get(&r.job_key))
                    .filter(|j| !j.failed)
                    .filter_map(|j| j.ended.clone().or_else(|| j.created.clone()))
                    .max();
                (answer_name(self.index, asset), last)
            })
            .collect();
        items.sort_by(|a, b| {
            (a.1.is_none(), a.1.clone().unwrap_or_default())
                .cmp(&(b.1.is_none(), b.1.clone().unwrap_or_default()))
        });
        let oldest = items.iter().find(|(_, last)| last.is_some());
        let mut answer = Answer::new(format!(
            "{} is a view: it stores no rows, so it is as fresh as the tables it reads{}",
            answer_name(self.index, key),
            oldest
                .map(|(_, l)| format!(
                    "; the stalest seen was loaded {}",
                    l.as_deref().unwrap_or("")
                ))
                .unwrap_or_default()
        ));
        self.key_fields(&mut answer, key, keys);
        let missing: Vec<&String> = items
            .iter()
            .filter(|(_, l)| l.is_none())
            .map(|(t, _)| t)
            .collect();
        if let Some(first) = missing.first() {
            let reason = format!(
                "{} input(s) show no load in job history, e.g. {first}",
                missing.len()
            );
            answer.add_list(
                "inputs",
                items
                    .iter()
                    .map(|(t, l)| json!({"table": t, "last_load": l}))
                    .collect(),
                None,
                0,
                true,
            );
            answer.unknown("loads of some inputs", reason);
        } else {
            answer.add_list(
                "inputs",
                items
                    .iter()
                    .map(|(t, l)| json!({"table": t, "last_load": l}))
                    .collect(),
                None,
                0,
                true,
            );
        }
        self.coverage(
            &mut answer,
            &self.history(),
            &project_of(key),
            None,
            "loads",
            false,
        )?;
        answer.next("freshness(table=...) on an input for its schedule.");
        Ok(answer)
    }

    // -------------------------------------------------------------------------------------- owner

    /// Who answers for a table: declared owners first (config labels, a job manifest, CODEOWNERS),
    /// then the principals that write it and the last authors of its file.
    pub fn owner(&self, table: &str) -> Result<Answer, ToolError> {
        let key = self.need_table(table)?;
        let keys = self.index.aliases(&key);
        let definitions = self.definitions(&keys);
        let mut owners: Vec<Map<String, Value>> = Vec::new();
        for (d, _, _) in &definitions {
            if d.owner.is_empty() {
                continue;
            }
            let mut map = Map::new();
            map.insert("owner".into(), json!(d.owner));
            map.insert("origin".into(), json!("declared"));
            map.insert(
                "via".into(),
                json!(if d.owner_origin.is_empty() {
                    &d.kind
                } else {
                    &d.owner_origin
                }),
            );
            map.insert("path".into(), text_or_null(&d.path));
            map.insert(
                "confidence".into(),
                json!(if d.kind != "codeowners" {
                    "high"
                } else {
                    "medium"
                }),
            );
            owners.push(map);
        }
        for row in self
            .observed_principals(&keys, "writes")
            .into_iter()
            .take(3)
        {
            let Some(shown) = self.principal(
                &row.principal,
                if row.kind.is_empty() {
                    "unknown"
                } else {
                    &row.kind
                },
            ) else {
                continue;
            };
            let mut map = Map::new();
            map.insert("owner".into(), json!(shown));
            map.insert("origin".into(), json!("observed"));
            map.insert(
                "via".into(),
                json!(format!(
                    "wrote it in {} job(s), last {}",
                    row.jobs,
                    row.last.as_deref().unwrap_or("at an unknown time")
                )),
            );
            map.insert("project".into(), text_or_null(&row.project));
            map.insert("confidence".into(), json!("low"));
            owners.push(map);
        }
        let mut changed: Vec<&(DefinitionRow, String, String)> = definitions
            .iter()
            .filter(|(d, _, _)| {
                d.last_author.as_deref().is_some_and(|a| !a.is_empty()) && d.kind != "codeowners"
            })
            .collect();
        changed.sort_by(|a, b| b.0.last_changed.cmp(&a.0.last_changed));
        for (d, _, _) in changed.into_iter().take(2) {
            let mut map = Map::new();
            map.insert("owner".into(), json!(d.last_author));
            map.insert("origin".into(), json!("git"));
            map.insert(
                "via".into(),
                json!(format!(
                    "last changed {} on {} ({})",
                    d.path,
                    first10(d.last_changed.as_deref().unwrap_or("")),
                    d.last_commit.as_deref().unwrap_or("None")
                )),
            );
            map.insert("confidence".into(), json!("low"));
            owners.push(map);
        }
        let name = answer_name(self.index, &key);
        let declared: Vec<&Map<String, Value>> = owners
            .iter()
            .filter(|o| o["origin"] == "declared")
            .collect();
        let text = |o: &Map<String, Value>, k: &str| {
            o.get(k).and_then(Value::as_str).unwrap_or("").to_string()
        };
        let summary = if let Some(first) = declared.first() {
            format!(
                "{name} is owned by {} (declared: {})",
                text(first, "owner"),
                text(first, "via")
            )
        } else if let Some(first) = owners.first() {
            format!(
                "{name} has no declared owner; the closest signal is {} ({}: {})",
                text(first, "owner"),
                text(first, "origin"),
                text(first, "via")
            )
        } else {
            format!("no owner of {name} is known")
        };
        let has_declared = !declared.is_empty();
        let mut answer = Answer::new(summary);
        self.key_fields(&mut answer, &key, &keys);
        answer.add_list(
            "owners",
            owners.into_iter().map(clean).collect(),
            None,
            0,
            true,
        );
        if !has_declared {
            answer.unknown(
                "declared owner",
                "nothing declares one: no owner/team label in a SQLX config, no job manifest owner and no CODEOWNERS line covers its file",
            );
        }
        if definitions.is_empty() {
            answer.unknown(
                "defining file",
                "no ingested code defines this table, so neither CODEOWNERS nor git history can be consulted",
            );
        }
        let label = Self::table_label(&answer);
        answer.next(format!(
            "writers(table={}) for the code and jobs that build it.",
            py_repr(&label)
        ));
        Ok(answer)
    }

    // ------------------------------------------------------------------------------ where_defined

    /// Where a column comes from: the tables that compute it, declare it, or pass it through.
    pub fn where_defined(
        &self,
        column: &str,
        table: Option<&str>,
        offset: usize,
    ) -> Result<Answer, ToolError> {
        let mut text = column.trim().trim_matches('`').to_string();
        if text.is_empty() {
            return Err(ToolError::new("missing column")
                .with_next("Pass column: a column name, or table.column."));
        }
        let mut keys: Option<Vec<String>> = None;
        if let Some(table) = table.filter(|t| !t.is_empty()) {
            keys = Some(self.index.aliases(&self.need_table(table)?));
        } else if let Some((head, tail)) = text.rsplit_once('.') {
            if let (Some(found), _) = self.index.resolve(head) {
                keys = Some(self.index.aliases(&found));
                text = tail.to_string();
            }
        }
        let folded = text.to_lowercase();
        let data = &self.index.data;
        let mut rows: Vec<(&super::store::ColumnRow, String)> = data
            .columns
            .values()
            .filter(|c| c.column_folded == folded)
            .filter(|c| keys.as_ref().is_none_or(|k| k.contains(&c.asset)))
            .filter_map(|c| data.assets.get(&c.asset).map(|a| (c, a.name.clone())))
            .collect();
        rows.sort_by(|a, b| (&a.0.asset, &a.0.origin).cmp(&(&b.0.asset, &b.0.origin)));
        if rows.is_empty() {
            let names: BTreeSet<&str> = data
                .columns
                .values()
                .map(|c| c.column_name.as_str())
                .collect();
            let close = super::store::close_matches(&text, names.into_iter(), 5, 0.7);
            let mut error = ToolError::new(format!(
                "no table in the index has a column named {}",
                py_repr(&clip(&text, 60))
            ));
            error = match close.first() {
                Some(first) => error.with_next(format!("Did you mean {first}?")).with("candidates", json!(close)),
                None => error.with_next("Column lists come from ingested projects (model outputs, declared schemas and docs)."),
            };
            return Err(error);
        }
        let (mut computed, mut passed, mut declared, mut unknown_role) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for (row, spelled) in &rows {
            let mut item = Map::new();
            item.insert("table".into(), json!(spelled));
            item.insert("path".into(), text_or_null(&row.path));
            if row.origin == "declared" {
                item.insert("type".into(), text_or_null(&row.data_type));
                let description = if row.description.is_empty() {
                    String::new()
                } else {
                    clip(&row.description, 120)
                };
                item.insert("description".into(), text_or_null(&description));
                declared.push(clean(item));
            } else if row.role == "computed" || row.role == "renamed" {
                item.insert("how".into(), json!(row.role));
                if !row.from_columns.is_empty() {
                    item.insert("from".into(), json!(row.from_columns));
                }
                computed.push(clean(item));
            } else if row.role == "passthrough" {
                item.insert("from".into(), json!(row.from_columns));
                passed.push(clean(item));
            } else {
                unknown_role.push(clean(item));
            }
        }
        let mut answer = Answer::new(format!(
            "{text}: computed in {} table(s), declared in {}, passed through by {}{}",
            computed.len(),
            declared.len(),
            passed.len(),
            if unknown_role.is_empty() {
                String::new()
            } else {
                format!(", {} not traced", unknown_role.len())
            }
        ));
        answer.field("column", rows[0].0.column_name.clone());
        let total = computed.len();
        answer.add_list(
            "computed_in",
            computed.into_iter().skip(offset).collect(),
            Some(total),
            offset,
            true,
        );
        answer.add_list("declared_in", declared, None, 0, false);
        answer.add_list("passed_through", passed, None, 0, false);
        let not_traced = unknown_role.len();
        answer.add_list("not_traced", unknown_role, None, 0, false);
        let tables: BTreeSet<&String> = rows.iter().map(|(r, _)| &r.asset).collect();
        answer.count("tables", json!(tables.len()));
        if not_traced > 0 {
            answer.unknown(
                "how some tables build it",
                format!(
                    "{not_traced} table(s) output the column but its lineage could not be traced"
                ),
            );
        }
        let with_columns: BTreeSet<&String> = data.columns.values().map(|c| &c.asset).collect();
        let observed_only = data
            .assets
            .keys()
            .filter(|k| !with_columns.contains(k))
            .count();
        if observed_only > 0 {
            answer.unknown(
                "columns of other tables",
                format!(
                    "{observed_only} known table(s) have no column list (seen only in job history, workbooks or as undeclared sources), so they may carry this column too"
                ),
            );
        }
        answer.next("trace_column(table=..., column=...) on the agent server follows a computed column to its sources.");
        Ok(answer)
    }

    // --------------------------------------------------------------------------------- references

    /// Where a table is named in code, docs, YAML, notebooks and workbooks, with exact spans when
    /// `exact`. A name the index does not know is searched for in the ingested files now.
    pub fn references(
        &self,
        name: &str,
        kind: Option<&str>,
        generated: bool,
        exact: bool,
        offset: usize,
    ) -> Result<Answer, ToolError> {
        let text = name.trim().trim_matches('`').to_string();
        if text.is_empty() {
            return Err(ToolError::new("missing name").with_next(
                "Pass name: a table as table, dataset.table or project.dataset.table.",
            ));
        }
        let (key, close) = self.index.resolve(&text);
        if key.is_none() && !self.index.ending_with(&text).is_empty() {
            let mut error = ToolError::new(format!(
                "no single table matches {}",
                py_repr(&clip(&text, 80))
            ));
            if let Some(first) = close.first() {
                error = error.with_next(format!(
                    "Did you mean {first}? Give the table as dataset.table or the full key."
                ));
            }
            return Err(error.with("candidates", json!(close)));
        }
        let mut problems: Vec<(String, String)> = Vec::new();
        let scanned_now = key.is_none();
        let (keys, mut records): (Vec<String>, Vec<(RefRow, String)>) = match &key {
            None => {
                let (records, found_problems) = self.scan_now(&text)?;
                problems = found_problems;
                (vec![text.to_lowercase()], records)
            }
            Some(key) => {
                let keys = self.index.aliases(key);
                let mut records: Vec<(RefRow, String)> = self
                    .index
                    .data
                    .refs
                    .iter()
                    .filter(|r| keys.contains(&r.asset))
                    .filter_map(|r| {
                        self.index
                            .data
                            .sources
                            .get(&r.source)
                            .map(|s| (r.clone(), s.location.clone()))
                    })
                    .collect();
                records.sort_by(|a, b| {
                    (a.0.generated, &a.0.source, &a.0.path, a.0.line, a.0.col).cmp(&(
                        b.0.generated,
                        &b.0.source,
                        &b.0.path,
                        b.0.line,
                        b.0.col,
                    ))
                });
                (keys, records)
            }
        };
        if let Some(kind) = kind.filter(|k| !k.is_empty()) {
            records.retain(|(r, _)| r.kind == kind);
        }
        if !generated {
            records.retain(|(r, _)| !r.generated);
        }
        let mut locations: IndexMap<String, usize> = IndexMap::new();
        let mut items = Vec::new();
        for (record, location) in &records {
            let next = locations.len() + 1;
            let number = *locations.entry(location.clone()).or_insert(next);
            let mut item = Map::new();
            item.insert("s".into(), json!(number));
            item.insert("path".into(), json!(record.path));
            item.insert("line".into(), json!(record.line));
            item.insert("col".into(), json!(record.col));
            item.insert("kind".into(), json!(record.kind));
            item.insert("text".into(), json!(clip(&record.text, 120)));
            if record.generated {
                item.insert("generated".into(), json!(true));
            }
            if record.ambiguity > 1 {
                item.insert("ambiguity".into(), json!(record.ambiguity));
            }
            if exact {
                item.insert("offset".into(), json!(record.offset));
                item.insert("length".into(), json!(record.length));
                item.insert(
                    "parts".into(),
                    Value::Array(
                        record
                            .parts
                            .iter()
                            .map(|(r, s, e)| json!([r, s, e]))
                            .collect(),
                    ),
                );
                item.insert("file_sha256".into(), json!(record.file_sha256));
                item.insert("form".into(), json!(record.form));
            }
            items.push(Value::Object(item));
        }
        let mut by_kind: IndexMap<String, usize> = IndexMap::new();
        for (record, _) in &records {
            *by_kind.entry(record.kind.clone()).or_default() += 1;
        }
        let files: BTreeSet<(&String, &String)> =
            records.iter().map(|(r, l)| (l, &r.path)).collect();
        let label = key
            .as_deref()
            .map(|k| answer_name(self.index, k))
            .unwrap_or_else(|| text.clone());
        let mut kinds: Vec<(&String, &usize)> = by_kind.iter().collect();
        kinds.sort_by(|a, b| b.1.cmp(a.1));
        let mut summary = format!(
            "{label} is named {} time(s) in {} file(s)",
            records.len(),
            files.len()
        );
        if !records.is_empty() {
            summary.push_str(&format!(
                ": {}",
                kinds
                    .iter()
                    .map(|(k, n)| format!("{n} {k}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if scanned_now {
            summary.push_str(" (scanned now: the name is not a table the index knows)");
        }
        let mut answer = Answer::new(summary);
        match &key {
            Some(key) => self.key_fields(&mut answer, key, &keys),
            None => {
                answer.field("name", text.clone());
                if !close.is_empty() {
                    answer.field(
                        "close_tables",
                        json!(close.iter().take(3).collect::<Vec<_>>()),
                    );
                }
            }
        }
        answer.field(
            "roots",
            Value::Object(
                locations
                    .iter()
                    .map(|(loc, n)| (n.to_string(), json!(loc)))
                    .collect(),
            ),
        );
        answer.count("references", json!(records.len()));
        answer.count("files", json!(files.len()));
        answer.count(
            "generated",
            json!(records.iter().filter(|(r, _)| r.generated).count()),
        );
        answer.count(
            "by_kind",
            Value::Object(by_kind.iter().map(|(k, v)| (k.clone(), json!(v))).collect()),
        );
        let total = items.len();
        answer.add_list(
            "references",
            items.into_iter().skip(offset).collect(),
            Some(total),
            offset,
            true,
        );
        for (what, reason) in problems {
            answer.unknown(what, reason);
        }
        let gaps = self.index.reference_gaps();
        for gap in gaps.iter().take(3) {
            answer.unknown(format!("references in {}", gap.scope), gap.reason.clone());
        }
        if gaps.len() > 3 {
            answer.unknown(
                "more reference gaps",
                format!(
                    "{} more reference gap(s) in the index were omitted",
                    gaps.len() - 3
                ),
            );
        }
        let scanned = self.index.data.files.values().filter(|f| f.scanned).count();
        answer.unknown(
            "files outside the ingested folders",
            format!(
                "only the {scanned} text file(s) under the ingested projects and docs folders are searched; BI workbooks are read for their data sources only"
            ),
        );
        answer.next("exact=true adds each reference's character offsets, name parts and file hash (what a rename needs); kind=framework_ref (or qualified_name, yaml_name, markdown_link, ...) narrows the list.");
        answer.next("To rename the table everywhere: kumosql rename-asset OLD NEW shows the plan, and --apply writes it.");
        Ok(answer)
    }

    #[allow(clippy::type_complexity)]
    fn scan_now(
        &self,
        text: &str,
    ) -> Result<(Vec<(RefRow, String)>, Vec<(String, String)>), ToolError> {
        let Some(name) = super::store::table_name(text) else {
            return Err(ToolError::new(format!(
                "{} is not a table name",
                py_repr(&clip(text, 80))
            ))
            .with_next("Give it as table, dataset.table or project.dataset.table."));
        };
        let mut target = Target::new(
            &name.key,
            &name.parts().iter().map(String::as_str).collect::<Vec<_>>(),
        );
        target.ref_names.insert(name.table.to_lowercase());
        let book = NameBook::new([&target]);
        let mut records = Vec::new();
        let mut problems = Vec::new();
        let mut budget: i64 = 50_000_000;
        let mut files: Vec<(&super::store::FileRow, String)> = self
            .index
            .data
            .files
            .values()
            .filter(|f| f.scanned)
            .filter_map(|f| {
                self.index
                    .data
                    .sources
                    .get(&f.source)
                    .filter(|s| !s.is_in_memory())
                    .map(|s| (f, s.location.clone()))
            })
            .collect();
        files.sort_by(|a, b| (&a.0.source, &a.0.path).cmp(&(&b.0.source, &b.0.path)));
        for (row, location) in files {
            let file = absolute_file(&location, &row.path);
            let Ok(data) = kumosql_core::fs_paths::read(&file) else {
                continue;
            };
            budget -= data.len() as i64;
            if budget < 0 {
                problems.push((
                    "later files".to_string(),
                    "the search stopped after 50 MB of files".to_string(),
                ));
                break;
            }
            let content = decode_text(&data);
            let mut found = scan_text(
                &content,
                &book,
                &row.path,
                Some(&row.file_kind),
                Some(row.generated),
                &row.sha256,
            );
            found.extend(file_name_references(
                &row.path,
                &book,
                &row.file_kind,
                row.generated,
                &row.sha256,
            ));
            for r in found {
                records.push((
                    RefRow {
                        asset: r.asset,
                        source: row.source.clone(),
                        path: r.path,
                        line: r.line,
                        col: r.col,
                        end_col: r.end_col,
                        offset: r.offset as i64,
                        length: r.length,
                        text: r.text,
                        parts: r.parts,
                        kind: r.kind,
                        form: r.form,
                        file_kind: r.file_kind,
                        generated: r.generated,
                        file_sha256: r.file_sha256,
                        context: r.context,
                        ambiguity: r.ambiguity,
                    },
                    location.clone(),
                ));
            }
        }
        Ok((records, problems))
    }
}

/// The file a record names: its path when absolute, else relative to the source's folder.
pub fn absolute_file(location: &str, path: &str) -> PathBuf {
    let candidate = Path::new(path);
    if candidate.is_absolute() || path.starts_with('/') || path.chars().nth(1) == Some(':') {
        return candidate.to_path_buf();
    }
    let base = Path::new(location);
    if base.is_dir() {
        base.join(path)
    } else {
        base.parent()
            .map(|p| p.join(path))
            .unwrap_or_else(|| candidate.to_path_buf())
    }
}

fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = sorted.len();
    if n % 2 == 1 {
        sorted[n / 2]
    } else {
        (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
    }
}

fn definition_item(d: &DefinitionRow, source_kind: &str) -> Value {
    let mut map = Map::new();
    map.insert("path".into(), text_or_null(&d.path));
    map.insert("kind".into(), json!(d.kind));
    map.insert("model".into(), text_or_null(&d.model));
    map.insert("source".into(), json!(source_kind));
    if let Some(changed) = d.last_changed.as_deref().filter(|c| !c.is_empty()) {
        let text = format!(
            "{} {} {}",
            first10(changed),
            d.last_commit.as_deref().unwrap_or(""),
            d.last_author.as_deref().unwrap_or("")
        );
        map.insert("last_changed".into(), json!(text.trim()));
    }
    Value::Object(map.into_iter().filter(|(_, v)| !v.is_null()).collect())
}
