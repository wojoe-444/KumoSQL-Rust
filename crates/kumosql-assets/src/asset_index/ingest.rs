//! Reading sources into the asset index: code (Dataform projects, compiled graphs, folders of
//! scheduled-job SQL), job history, BI workbooks, notebooks, boundary files and docs.
//!
//! Every function here takes an index opened for writing. [`refresh`] rereads local file sources.
//! To replace an in-memory source, supply its contents again under the same source name.
//! Nothing here reaches a network; job history comes from supplied records or an exported file
//! (`INFORMATION_SCHEMA.JOBS` rows or API job resources, as JSON, JSON lines or CSV).
//!
//! Edges and their evidence:
//!
//! * **declared**: the code or a file states it: a Dataform config's target and `dependencies`, a
//!   `${ref()}`, a job manifest's destination, a workbook connection's table, a boundary file.
//!   Confidence `high`.
//! * **parsed**: read from SQL: tables a query or script reads or writes, custom SQL in a
//!   workbook, SQL cells of a notebook. Confidence `medium`, `low` when part of the SQL could not
//!   be read.
//! * **observed**: job history saw it happen. Confidence `high` when the warehouse listed the
//!   tables, `medium` when they were read from the job's query text.
//!
//! `first_seen` and `last_seen` are job times for observed edges, and the times this index first
//! and last read the edge from code for declared and parsed ones (an edge the code still has keeps
//! its `first_seen` across refreshes).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use kumosql_pipeline::{LineageStatus, ModelKind, Pipeline, Transform};

use super::principals as P;
use super::references::{
    scan_files_in_memory, walk_and_scan, NameBook, Target, Walk, MAX_TOTAL_BYTES,
};
use super::store::{
    iso, now_iso, parse_time, AssetIndex, AssetIndexError, ColumnRow, DefinitionRow, EdgeKey,
    EdgeRow, FileRow, JobRef, JobRow, Keyed, NameOptions, RefRow, TableName,
};
use crate::bi_workbook::{Workbook, WorkbookError};
use crate::fsutil::{absolute, posix, relative_to};
use crate::notebook_text::{Notebook, NotebookError};

pub const JOB_MANIFEST_NAMES: &[&str] = &["jobs.yml", "jobs.yaml", "jobs.json"];
pub const CODEOWNERS_PLACES: &[&str] = &[
    "CODEOWNERS",
    ".github/CODEOWNERS",
    "docs/CODEOWNERS",
    ".gitlab/CODEOWNERS",
];
const VIEW_STATEMENTS: &[&str] = &[
    "CREATE_VIEW",
    "ALTER_VIEW",
    "DROP_VIEW",
    "CREATE_MATERIALIZED_VIEW",
];

/// A source cannot be read at all; the message names it and why.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct IngestError(pub String);

impl From<AssetIndexError> for IngestError {
    fn from(e: AssetIndexError) -> Self {
        IngestError(e.0)
    }
}

/// What one ingest found: counts and notes, as recorded on the source.
pub type Summary = Map<String, Value>;

fn file_label(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| posix(path))
}

/// The id of a source: its kind and its absolute location.
pub fn source_id(kind: &str, location: &str) -> String {
    if location.starts_with("coverage:") || location.starts_with("memory:") {
        return format!("{kind}:{location}");
    }
    format!("{kind}:{}", posix(&absolute(Path::new(location))))
}

fn absolute_text(path: Option<&Path>) -> String {
    path.map(|p| posix(&absolute(p))).unwrap_or_default()
}

fn clip200(text: &str) -> String {
    text.chars().take(200).collect()
}

/// One code source being read: the rows it adds and what it could not see.
struct Code<'a> {
    index: &'a mut AssetIndex,
    source: String,
    when: String,
    kept: BTreeMap<EdgeKey, String>,
    project: String,
    dataset: String,
    gaps: Vec<(String, String, String)>,
    counts: BTreeMap<String, i64>,
}

impl Code<'_> {
    fn name(&self, reference: &str) -> Option<TableName> {
        self.name_in(reference, &self.project.clone(), &self.dataset.clone())
    }

    fn name_in(&self, reference: &str, project: &str, dataset: &str) -> Option<TableName> {
        super::store::table_name_with(
            &Value::String(reference.to_string()),
            &NameOptions {
                default_project: project,
                default_dataset: dataset,
                fold_shards: false,
            },
        )
    }

    fn count(&mut self, key: &str) {
        *self.counts.entry(key.to_string()).or_default() += 1;
    }

    #[allow(clippy::too_many_arguments)]
    fn edge(
        &mut self,
        relation: &str,
        asset: &TableName,
        actor_kind: &str,
        actor: &str,
        origin: &str,
        confidence: &str,
        actor_project: &str,
        path: &str,
        detail: Map<String, Value>,
    ) -> Result<(), IngestError> {
        self.index.add_asset(asset)?;
        let row = EdgeRow {
            relation: relation.into(),
            asset: asset.key.clone(),
            actor_kind: actor_kind.into(),
            actor: actor.into(),
            actor_project: actor_project.into(),
            origin: origin.into(),
            source: self.source.clone(),
            path: path.into(),
            first_seen: String::new(),
            last_seen: self.when.clone(),
            confidence: confidence.into(),
            count: 1,
            detail,
        };
        let first = self
            .kept
            .get(&row.key())
            .cloned()
            .unwrap_or_else(|| self.when.clone());
        let row = EdgeRow {
            first_seen: first.min(self.when.clone()),
            ..row
        };
        self.index.add_edge(row)?;
        self.count(&format!("{relation}_{origin}"));
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn define(
        &mut self,
        asset: &TableName,
        kind: &str,
        path: &str,
        model: &str,
        owner: &str,
        owner_origin: &str,
        tags: &[String],
    ) -> Result<(), IngestError> {
        self.index.add_asset(asset)?;
        let mut tags: Vec<String> = tags
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        tags.sort();
        let row = DefinitionRow {
            asset: asset.key.clone(),
            source: self.source.clone(),
            kind: kind.into(),
            path: path.into(),
            model: model.into(),
            owner: owner.into(),
            owner_origin: owner_origin.into(),
            tags,
            ..DefinitionRow::default()
        };
        let definitions = &mut self.index.data.definitions;
        match definitions.get_mut(&row.key()) {
            Some(existing) => {
                existing.model = row.model;
                existing.owner = row.owner;
                existing.owner_origin = row.owner_origin;
                existing.tags = row.tags;
            }
            None => {
                definitions.insert(row.key(), row);
            }
        }
        self.count("definitions");
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn column(
        &mut self,
        asset: &str,
        name: &str,
        origin: &str,
        path: &str,
        data_type: &str,
        description: &str,
        role: &str,
        from_columns: &[String],
    ) {
        let row = ColumnRow {
            asset: asset.into(),
            column_name: name.into(),
            column_folded: name.to_lowercase(),
            source: self.source.clone(),
            origin: origin.into(),
            path: path.into(),
            data_type: data_type.into(),
            description: description.into(),
            role: role.into(),
            from_columns: from_columns.iter().take(5).cloned().collect(),
        };
        let columns = &mut self.index.data.columns;
        match columns.get_mut(&row.key()) {
            Some(existing) => {
                if !row.data_type.is_empty() {
                    existing.data_type = row.data_type;
                }
                if !row.description.is_empty() {
                    existing.description = row.description;
                }
                if !row.role.is_empty() {
                    existing.role = row.role;
                }
                if !row.from_columns.is_empty() {
                    existing.from_columns = row.from_columns;
                }
            }
            None => {
                columns.insert(row.key(), row);
            }
        }
        self.count("columns");
    }

    fn gap(&mut self, scope: &str, what: &str, reason: &str) {
        self.gaps.push((scope.into(), what.into(), reason.into()));
    }

    fn finish(
        mut self,
        root: Option<&Path>,
        git: bool,
        status: &str,
        extra: Summary,
    ) -> Result<Summary, IngestError> {
        if let Some(root) = root {
            if git {
                self.git_dates(root);
            }
            self.codeowners(root);
        }
        for (scope, what, reason) in self.gaps.clone() {
            self.index.add_gap(&self.source, &scope, &what, &reason)?;
        }
        let mut summary: Summary = self
            .counts
            .iter()
            .map(|(k, v)| (k.clone(), json!(v)))
            .collect();
        summary.insert("gaps".into(), json!(self.gaps.len()));
        summary.extend(extra);
        let status = if self.gaps.is_empty() || status != "ok" {
            status
        } else {
            "partial"
        };
        let source = self.source.clone();
        self.index.finish_source(&source, status, summary.clone())?;
        self.index.commit()?;
        Ok(summary)
    }

    fn definition_paths(&self) -> Vec<String> {
        self.index
            .data
            .definitions
            .values()
            .filter(|d| d.source == self.source && !d.path.is_empty())
            .map(|d| d.path.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    fn git_dates(&mut self, root: &Path) {
        let paths = self.definition_paths();
        if paths.is_empty() {
            return;
        }
        let (found, problem) = git_last_changed(root, &paths);
        if let Some(problem) = problem {
            self.gap("source", "last changed", &problem);
            return;
        }
        for row in self.index.data.definitions.values_mut() {
            if row.source != self.source {
                continue;
            }
            if let Some((date, commit, author)) = found.get(&row.path) {
                row.last_changed = Some(date.clone());
                row.last_commit = Some(commit.clone());
                row.last_author = Some(author.clone());
            }
        }
        let missing: Vec<&String> = paths.iter().filter(|p| !found.contains_key(*p)).collect();
        if let Some(first) = missing.first() {
            let reason = format!(
                "{} file(s) have no commit in git yet (new or ignored), e.g. {first}",
                missing.len()
            );
            self.gap("source", "last changed", &reason);
        }
    }

    fn codeowners(&mut self, root: &Path) {
        let Some((file, base, entries)) = read_codeowners(root) else {
            return;
        };
        for path in self.definition_paths() {
            let Some(relative) = relative_to(&root.join(&path), &base) else {
                continue;
            };
            let Some((line, owners)) = codeowners_match(&entries, &relative) else {
                continue;
            };
            let rows: Vec<DefinitionRow> = self
                .index
                .data
                .definitions
                .values()
                .filter(|d| d.source == self.source && d.path == path && d.kind != "codeowners")
                .cloned()
                .collect();
            for row in rows {
                let owned = DefinitionRow {
                    kind: "codeowners".into(),
                    owner: owners.join(" "),
                    owner_origin: format!("{file} line {line}"),
                    tags: Vec::new(),
                    last_changed: None,
                    last_commit: None,
                    last_author: None,
                    ..row
                };
                self.index.data.definitions.insert(owned.key(), owned);
            }
        }
    }
}

fn start<'a>(
    index: &'a mut AssetIndex,
    kind: &str,
    location: &str,
    options: Map<String, Value>,
    project: &str,
    sid: Option<&str>,
) -> Result<Code<'a>, IngestError> {
    let sid = sid
        .map(str::to_string)
        .unwrap_or_else(|| source_id(kind, location));
    let when = now_iso();
    let shown = if location.starts_with("coverage:") || location.starts_with("memory:") {
        location.to_string()
    } else {
        posix(&absolute(Path::new(location)))
    };
    index.upsert_source(&sid, kind, &shown, options, project, &when)?;
    let kept = index.clear_code_rows(&sid)?;
    Ok(Code {
        index,
        source: sid,
        when,
        kept,
        project: project.to_string(),
        dataset: String::new(),
        gaps: Vec::new(),
        counts: BTreeMap::new(),
    })
}

fn options(pairs: Value) -> Map<String, Value> {
    match pairs {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn scan_list(scan: &[PathBuf]) -> Value {
    Value::Array(
        scan.iter()
            .map(|p| Value::String(absolute_text(Some(p))))
            .collect(),
    )
}

// --------------------------------------------------------------------------- Dataform and .sql models

/// A Dataform project folder (`definitions/**.sqlx`), a folder of `.sql` models, or the JSON of
/// `dataform compile --json`.
pub fn ingest_dataform(
    index: &mut AssetIndex,
    root: &Path,
    source_schema: Option<&Path>,
    git: bool,
    scan: &[PathBuf],
) -> Result<Summary, IngestError> {
    if !root.exists() {
        return Err(IngestError(format!(
            "{} was not found",
            kumosql_core::fs_paths::display_path(root)
        )));
    }
    let schema = match source_schema {
        Some(path) => Some(
            kumosql_pipeline::SchemaFile::load(path)
                .map_err(|e| IngestError(format!("the source schema file cannot be read: {e}")))?
                .to_source_schema(),
        ),
        None => None,
    };
    let pipeline = if root.is_file() {
        kumosql_pipeline::load_compiled_graph(root, schema)
    } else {
        kumosql_pipeline::load_sqlx_project(root, schema)
    }
    .map_err(|e| IngestError(format!("{}: {e}", file_label(root))))?;
    let opts = options(json!({"source_schema": absolute_text(source_schema), "git": git}));
    ingest_pipeline(
        index,
        &pipeline,
        "dataform",
        Some(root),
        opts,
        git,
        scan,
        None,
    )
}

fn role_of(record: Option<&kumosql_pipeline::ColumnLineage>) -> (&'static str, Vec<String>) {
    let Some(record) = record else {
        return ("unknown", Vec::new());
    };
    let sources: Vec<String> = record
        .sources
        .iter()
        .map(|s| format!("{}.{}", s.table, s.column))
        .collect();
    if record.status == LineageStatus::Unknown {
        return ("unknown", sources);
    }
    let role = match record.transform {
        Transform::Passthrough => "passthrough",
        Transform::Rename => "renamed",
        _ => "computed",
    };
    (role, sources)
}

fn config_block(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut at = None;
    let mut i = 0;
    while i + 6 <= chars.len() {
        if chars[i..i + 6].iter().collect::<String>() == "config"
            && (i == 0
                || !(chars[i - 1].is_alphanumeric() || chars[i - 1] == '_' || chars[i - 1] == '$'))
        {
            let mut j = i + 6;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if chars.get(j) == Some(&'{') {
                at = Some(j);
                break;
            }
        }
        i += 1;
    }
    let Some(open) = at else {
        return String::new();
    };
    let (mut depth, mut quote, mut i) = (0i32, None::<char>, open);
    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = quote {
            if c == '\\' {
                i += 1;
            } else if c == q {
                quote = None;
            }
        } else if matches!(c, '"' | '\'' | '`') {
            quote = Some(c);
        } else if c == '{' {
            depth += 1;
        } else if c == '}' {
            depth -= 1;
            if depth == 0 {
                return chars[open + 1..i].iter().collect();
            }
        }
        i += 1;
    }
    String::new()
}

fn owner_label() -> &'static Regex {
    static PATTERN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r#"(?:^|[^\w$])["']?(owner|team|data_owner|maintainer|steward)["']?\s*:\s*(["'])([^"'\n]{1,200})["']"#)
            .expect("valid pattern")
    })
}

/// An owner the SQLX config states in its `labels` (`owner`, `team`, ...), with where it was found.
fn sqlx_owner(root: Option<&Path>, path: Option<&str>) -> (String, String) {
    let (Some(root), Some(path)) = (root, path) else {
        return (String::new(), String::new());
    };
    if !path.ends_with(".sqlx") {
        return (String::new(), String::new());
    }
    let Ok(data) = kumosql_core::fs_paths::read(root.join(path)) else {
        return (String::new(), String::new());
    };
    let config = config_block(&String::from_utf8_lossy(&data));
    let Some(labels_at) = config.find("labels") else {
        return (String::new(), String::new());
    };
    let rest = config[labels_at + "labels".len()..].trim_start();
    let Some(rest) = rest.strip_prefix(':') else {
        return (String::new(), String::new());
    };
    let rest = rest.trim_start();
    let Some(body) = rest.strip_prefix('{') else {
        return (String::new(), String::new());
    };
    let body = &body[..body.find('}').unwrap_or(body.len())];
    match owner_label().captures(body) {
        Some(found) => (
            found[3].trim().to_string(),
            format!("labels.{} in the config of {path}", &found[1]),
        ),
        None => (String::new(), String::new()),
    }
}

/// The tables, edges and columns of a loaded [`Pipeline`] (shared by the command line and the
/// agent server). `location` is the project folder (or compiled graph file) it was loaded from;
/// `None` for a project with no folder (no git dates, no CODEOWNERS, no files to search).
#[allow(clippy::too_many_arguments)]
pub fn ingest_pipeline(
    index: &mut AssetIndex,
    pipeline: &Pipeline,
    kind: &str,
    location: Option<&Path>,
    mut opts: Map<String, Value>,
    git: bool,
    scan: &[PathBuf],
    sid: Option<&str>,
) -> Result<Summary, IngestError> {
    let root: Option<PathBuf> = location.map(|l| {
        if l.is_file() {
            l.parent().map(Path::to_path_buf).unwrap_or_default()
        } else {
            l.to_path_buf()
        }
    });
    let shown = location
        .map(posix)
        .or_else(|| {
            sid.and_then(|s| s.strip_prefix(&format!("{kind}:")))
                .map(str::to_string)
        })
        .unwrap_or_else(|| "memory:project".into());
    opts.insert("scan".into(), scan_list(scan));
    let project = pipeline.default_project.clone();
    let mut code = start(index, kind, &shown, opts, &project, sid)?;
    code.dataset = pipeline.default_dataset.clone();
    let diagnostics = pipeline.all_diagnostics();
    let incomplete: BTreeSet<String> = diagnostics
        .iter()
        .filter(|d| {
            matches!(
                d.code.as_str(),
                "parse_error" | "no_query" | "qualify_error" | "unparsed_operation"
            )
        })
        .map(|d| d.model.clone())
        .collect();
    let mut actors: BTreeMap<String, (String, String)> = BTreeMap::new();
    for (key, model) in &pipeline.models {
        let name = code.name(key);
        let model_project = if model.target.database.is_empty() {
            project.clone()
        } else {
            model.target.database.clone()
        };
        actors.insert(key.clone(), (key.clone(), model_project.clone()));
        if model.kind == ModelKind::Sql {
            continue; // a plain .sql file: what it writes comes from its statements below
        }
        let path = model.path.clone().unwrap_or_default();
        let Some(name) = name else {
            let scope = format!("file:{}", if path.is_empty() { key } else { &path });
            code.gap(&scope, "target", "the table it builds is not a table name");
            continue;
        };
        let (owner, via) = sqlx_owner(root.as_deref(), model.path.as_deref());
        let model_name = if model.name.is_empty() {
            model.target.name.clone()
        } else {
            model.name.clone()
        };
        code.define(
            &name,
            model.kind.as_str(),
            &path,
            &model_name,
            &owner,
            &via,
            &model.tags,
        )?;
        if model.kind == ModelKind::Declaration {
            continue;
        }
        if model.kind == ModelKind::Operations && !model.has_output {
            continue;
        }
        let mut detail = Map::new();
        detail.insert("kind".into(), json!(model.kind.as_str()));
        if model.disabled {
            detail.insert("disabled".into(), json!(true));
        }
        code.edge(
            "writes",
            &name,
            "model",
            key,
            "declared",
            "high",
            &model_project,
            &path,
            detail,
        )?;
    }
    for (key, target) in &pipeline.sources {
        if let Some(name) = code.name(key) {
            // declared as a source: read by the project, built elsewhere
            code.define(&name, "declaration", "", &target.name, "", "", &[])?;
        }
    }
    let model_keys: HashMap<String, String> = pipeline
        .models
        .keys()
        .map(|k| (k.to_lowercase(), k.clone()))
        .collect();
    let graph = kumosql_pipeline::build_query_graph(
        pipeline,
        &[],
        &kumosql_pipeline::GraphOptions::default(),
    );
    let nodes: HashMap<&str, &kumosql_pipeline::GraphNode> =
        graph.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    for edge in &graph.edges {
        let Some(downstream) = model_keys.get(&edge.downstream.to_lowercase()) else {
            continue;
        };
        let Some(upstream_node) = nodes.get(edge.upstream.as_str()) else {
            continue;
        };
        let spelled = if upstream_node.key.is_empty() {
            &upstream_node.id
        } else {
            &upstream_node.key
        };
        let Some(upstream) = code.name(spelled) else {
            continue;
        };
        if code.name(downstream).map(|n| n.key) == Some(upstream.key.clone()) {
            continue;
        }
        let (actor, actor_project) = actors[downstream].clone();
        let path = pipeline.models[downstream].path.clone().unwrap_or_default();
        if edge.declared {
            code.edge(
                "reads",
                &upstream,
                "model",
                &actor,
                "declared",
                "high",
                &actor_project,
                &path,
                Map::new(),
            )?;
        }
        if edge.parsed {
            let confidence = if incomplete.contains(downstream) {
                "low"
            } else {
                "medium"
            };
            code.edge(
                "reads",
                &upstream,
                "model",
                &actor,
                "parsed",
                confidence,
                &actor_project,
                &path,
                Map::new(),
            )?;
        }
    }
    for (key, tables) in pipeline.table_writes() {
        let Some(model) = pipeline.models.get(&key) else {
            continue;
        };
        let (actor, actor_project) = actors[&key].clone();
        let path = model.path.clone().unwrap_or_default();
        for table in tables {
            let Some(name) = code.name(&table) else {
                continue;
            };
            let confidence = if incomplete.contains(&key) {
                "low"
            } else {
                "medium"
            };
            let detail = options(json!({"by": "a statement of its script"}));
            code.edge(
                "writes",
                &name,
                "model",
                &actor,
                "parsed",
                confidence,
                &actor_project,
                &path,
                detail,
            )?;
            if model.kind == ModelKind::Sql {
                code.define(&name, "script", &path, &model.target.name, "", "", &[])?;
            }
        }
    }
    let records: HashMap<(String, String), &kumosql_pipeline::ColumnLineage> = pipeline
        .explain_lineage()
        .iter()
        .map(|(c, r)| ((c.table.to_lowercase(), c.column.to_lowercase()), r))
        .collect();
    for (key, model) in &pipeline.models {
        if matches!(
            model.kind,
            ModelKind::Declaration | ModelKind::Assertion | ModelKind::Sql | ModelKind::Operations
        ) {
            continue;
        }
        let Some(name) = code.name(key) else {
            continue;
        };
        let path = model.path.clone().unwrap_or_default();
        for column in pipeline.output_columns(key) {
            let record = records
                .get(&(key.to_lowercase(), column.to_lowercase()))
                .copied();
            let (role, sources) = role_of(record);
            code.column(&name.key, &column, "parsed", &path, "", "", role, &sources);
        }
    }
    for (key, columns) in &pipeline.source_schema {
        let Some(name) = code.name(key) else {
            continue;
        };
        code.index.add_asset(&name)?;
        for (column, data_type) in columns {
            code.column(&name.key, column, "declared", "", data_type, "", "", &[]);
        }
    }
    let mut docs: BTreeMap<String, kumosql_pipeline::ColumnDocs> = pipeline.column_docs.clone();
    for (key, model) in &pipeline.models {
        if !model.columns_doc.is_empty() {
            let entry = docs.entry(key.clone()).or_default();
            for (column, attributes) in &model.columns_doc {
                entry
                    .entry(column.clone())
                    .or_insert_with(|| attributes.clone());
            }
        }
    }
    for (key, columns) in &docs {
        let Some(name) = code.name(key) else {
            continue;
        };
        let path = pipeline
            .models
            .get(key)
            .and_then(|m| m.path.clone())
            .unwrap_or_default();
        for (column, attributes) in columns {
            let description = attributes.get("description").cloned().unwrap_or_default();
            code.column(
                &name.key,
                column,
                "declared",
                &path,
                "",
                &description,
                "",
                &[],
            );
        }
    }
    for diagnostic in &diagnostics {
        if matches!(
            diagnostic.code.as_str(),
            "parse_error"
                | "unparsed_operation"
                | "unknown_reads"
                | "unresolved_template"
                | "dynamic_config"
                | "untraced_operation"
                | "table_function_unread"
                | "udf_reads_tables"
        ) {
            let path = pipeline
                .models
                .get(&diagnostic.model)
                .and_then(|m| m.path.clone())
                .unwrap_or_else(|| diagnostic.model.clone());
            code.gap(
                &format!("file:{path}"),
                &diagnostic.code,
                &clip200(&diagnostic.message),
            );
        }
    }
    let extra = options(json!({"models": pipeline.models.len()}));
    code.finish(root.as_deref(), git, "ok", extra)
}

fn memory_location(source_name: &str, default_name: &str) -> String {
    let name = source_name.trim();
    if name.is_empty() {
        format!("memory:{default_name}")
    } else if name.starts_with("memory:") {
        name.to_string()
    } else {
        format!("memory:{name}")
    }
}

/// Ingest a single SQL query or multi-statement script (DDL, CTAS, views, DML/queries) into the
/// asset index with zero filesystem I/O.
///
/// Builds an in-memory [`Pipeline`] via [`Pipeline::from_sql_with_schema`] and delegates to
/// [`ingest_pipeline`] with `location = None`.
pub fn ingest_sql(
    index: &mut AssetIndex,
    sql: &str,
    schema: Option<&kumosql_pipeline::SchemaFile>,
    source_name: &str,
) -> Result<Summary, IngestError> {
    let pipeline = Pipeline::from_sql_with_schema(sql, schema);
    let location = memory_location(source_name, "sql");
    let sid = source_id("sql", &location);
    let opts = options(json!({"source_name": source_name}));
    ingest_pipeline(index, &pipeline, "sql", None, opts, false, &[], Some(&sid))
}

/// Ingest `(name, sql)` model pairs into the asset index with zero filesystem I/O.
///
/// Builds an in-memory [`Pipeline`] via [`Pipeline::from_queries`] (promoting each named query to
/// a table model so its definition, `writes` edge, and output columns are recorded) and delegates
/// to [`ingest_pipeline`] with `location = None`.
pub fn ingest_queries(
    index: &mut AssetIndex,
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    source_schema: Option<kumosql_pipeline::SourceSchema>,
    source_name: &str,
) -> Result<Summary, IngestError> {
    let mut pipeline = Pipeline::from_queries(models, source_schema);
    for model in pipeline.models.values_mut() {
        model.kind = ModelKind::Table;
    }
    let location = memory_location(source_name, "queries");
    let sid = source_id("queries", &location);
    let opts = options(json!({"source_name": source_name}));
    ingest_pipeline(
        index,
        &pipeline,
        "queries",
        None,
        opts,
        false,
        &[],
        Some(&sid),
    )
}

// ------------------------------------------------------------------------------ scheduled-job SQL

/// One scheduled job's SQL, from a folder of `.sql` files or any other loader.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobDefinition {
    pub path: String,
    pub sql: Option<String>,
    pub name: String,
    /// A destination table set outside the SQL (a scheduled query's destination setting).
    pub destination: String,
    pub project: String,
    pub dataset: String,
    pub owner: String,
    pub schedule: String,
    pub disabled: bool,
}

fn yaml_or_json(path: &Path) -> Result<Value, IngestError> {
    let text = kumosql_core::fs_paths::read_to_string(path)
        .map_err(|e| IngestError(format!("{} cannot be read ({e})", file_label(path))))?;
    let is_json = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("json"));
    let parsed = if is_json {
        serde_json::from_str::<Value>(&text).map_err(|e| e.to_string())
    } else {
        serde_yaml::from_str::<serde_yaml::Value>(&text)
            .map_err(|e| e.to_string())
            .and_then(|v| serde_json::to_value(v).map_err(|e| e.to_string()))
    };
    parsed.map_err(|_| IngestError(format!("{} is not valid YAML or JSON", file_label(path))))
}

fn value_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn sql_files(folder: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = super::references::files_under(folder)
        .into_iter()
        .map(|(p, _)| p)
        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("sql")))
        .collect();
    out.sort();
    out
}

/// The `.sql` files of `folder` as job definitions, with what a manifest (`jobs.yml`/`.json`)
/// says about each: a list (or `{jobs: [...]}`) of `{file, destination, project, dataset, owner,
/// schedule, name, disabled}`; `file` is relative to the manifest (`script` and `job_id` are read
/// too, and `defaults` give `project` and `dataset`). A file the manifest names that does not
/// exist is a problem, not a guess.
pub fn read_job_folder(
    folder: &Path,
    manifest: Option<&Path>,
) -> Result<(Vec<JobDefinition>, Vec<String>), IngestError> {
    let mut problems = Vec::new();
    let mut entries: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    let manifest: Option<PathBuf> = manifest.map(Path::to_path_buf).or_else(|| {
        JOB_MANIFEST_NAMES
            .iter()
            .map(|n| folder.join(n))
            .find(|p| p.is_file())
    });
    let base = manifest
        .as_ref()
        .and_then(|m| m.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| folder.to_path_buf());
    let key_of = |path: &Path| posix(&absolute(path)).to_lowercase();
    if let Some(manifest) = &manifest {
        let data = yaml_or_json(manifest)?;
        let items = match &data {
            Value::Object(map) => map.get("jobs").cloned().unwrap_or(Value::Null),
            other => other.clone(),
        };
        let defaults = data
            .get("defaults")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for (number, item) in items
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .enumerate()
        {
            let map = item.as_object().cloned().unwrap_or_default();
            let file = ["file", "path", "script"].iter().find_map(|k| {
                map.get(*k)
                    .map(|v| value_text(Some(v)))
                    .filter(|v| !v.is_empty())
            });
            let Some(file) = file else {
                problems.push(format!(
                    "{} entry {} has no file",
                    file_label(manifest),
                    number + 1
                ));
                continue;
            };
            let mut entry = Map::new();
            for key in ["project", "dataset"] {
                if let Some(v) = defaults
                    .get(key)
                    .filter(|v| !value_text(Some(v)).is_empty())
                {
                    entry.insert(key.into(), v.clone());
                }
            }
            for (k, v) in &map {
                if !(v.is_null() || v.as_str() == Some("")) {
                    entry.insert(k.clone(), v.clone());
                }
            }
            entry.insert("file".into(), json!(file));
            entries.insert(key_of(&base.join(&file)), entry);
        }
    }
    let mut definitions = Vec::new();
    let mut seen = BTreeSet::new();
    for path in sql_files(folder) {
        let key = key_of(&path);
        seen.insert(key.clone());
        let item = entries.get(&key).cloned().unwrap_or_default();
        let relative = relative_to(&path, folder).unwrap_or_else(|| posix(&path));
        let sql = match kumosql_core::fs_paths::read(&path) {
            Ok(data) => Some(super::references::decode_text(&data)),
            Err(_) => {
                problems.push(format!("{relative} cannot be read"));
                None
            }
        };
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let text = |k: &str| value_text(item.get(k));
        let name = [text("name"), text("job_id"), stem]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or_default();
        let destination = [text("destination"), text("destination_table")]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or_default();
        definitions.push(JobDefinition {
            path: relative,
            sql,
            name,
            destination,
            project: text("project"),
            dataset: text("dataset"),
            owner: text("owner"),
            schedule: text("schedule"),
            disabled: item
                .get("disabled")
                .is_some_and(|v| v.as_bool().unwrap_or(!v.is_null())),
        });
    }
    for (key, item) in &entries {
        if !seen.contains(key) {
            problems.push(format!(
                "the manifest names {}, which is not a .sql file in the folder",
                value_text(item.get("file"))
            ));
        }
    }
    Ok((definitions, problems))
}

/// A folder of scheduled-job SQL (scheduled queries, Airflow or cron SQL), optionally with a
/// `jobs.yml` manifest.
pub fn ingest_sql_jobs(
    index: &mut AssetIndex,
    folder: &Path,
    manifest: Option<&Path>,
    project: &str,
    dataset: &str,
    git: bool,
    scan: &[PathBuf],
) -> Result<Summary, IngestError> {
    if !folder.is_dir() {
        return Err(IngestError(format!(
            "{} is not a folder",
            kumosql_core::fs_paths::display_path(folder)
        )));
    }
    let (definitions, problems) = read_job_folder(folder, manifest)?;
    let opts = options(
        json!({"manifest": absolute_text(manifest), "project": project, "dataset": dataset,
                              "git": git, "scan": scan_list(scan)}),
    );
    ingest_job_definitions(
        index,
        &definitions,
        "sql_jobs",
        folder,
        opts,
        project,
        dataset,
        git,
        &problems,
    )
}

fn sql_name(table: &kumosql_sql::ast::TableName) -> String {
    table.dotted()
}

/// Job definitions from any loader: what each job's SQL writes and reads, and its declared
/// destination and owner.
#[allow(clippy::too_many_arguments)]
pub fn ingest_job_definitions(
    index: &mut AssetIndex,
    definitions: &[JobDefinition],
    kind: &str,
    location: &Path,
    opts: Map<String, Value>,
    project: &str,
    dataset: &str,
    git: bool,
    problems: &[String],
) -> Result<Summary, IngestError> {
    let mut code = start(index, kind, &posix(location), opts, project, None)?;
    code.dataset = dataset.to_string();
    for problem in problems {
        code.gap("source", "manifest", problem);
    }
    let routines = Routines::of(definitions.iter().filter_map(|j| j.sql.as_deref()));
    for job in definitions {
        let job_project = if job.project.is_empty() {
            project
        } else {
            &job.project
        };
        let job_dataset = if job.dataset.is_empty() {
            dataset
        } else {
            &job.dataset
        };
        let actor = job.path.clone();
        let stem = Path::new(&job.path)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut detail = Map::new();
        if !job.schedule.is_empty() {
            detail.insert("schedule".into(), json!(job.schedule));
        }
        if !job.name.is_empty() && job.name != stem {
            detail.insert("name".into(), json!(job.name));
        }
        if job.disabled {
            detail.insert("disabled".into(), json!(true));
        }
        let owner_origin = if job.owner.is_empty() {
            ""
        } else {
            "the job manifest"
        };
        let mut written: BTreeSet<String> = BTreeSet::new();
        if !job.destination.is_empty() {
            match code.name_in(&job.destination, job_project, job_dataset) {
                None => code.gap(
                    &format!("file:{}", job.path),
                    "destination",
                    &format!(
                        "the manifest's destination {:?} is not a table name",
                        job.destination
                    ),
                ),
                Some(name) => {
                    code.define(
                        &name,
                        "job",
                        &job.path,
                        &job.name,
                        &job.owner,
                        owner_origin,
                        &[],
                    )?;
                    code.edge(
                        "writes",
                        &name,
                        "job_file",
                        &actor,
                        "declared",
                        "high",
                        job_project,
                        &job.path,
                        detail.clone(),
                    )?;
                    written.insert(name.key);
                }
            }
        }
        let Some(sql) = &job.sql else {
            code.gap(
                &format!("file:{}", job.path),
                "sql",
                "the file could not be read",
            );
            continue;
        };
        let analysis = routines.analyse(sql);
        let unknown = analysis
            .statements
            .iter()
            .filter(|s| {
                s.disposition == kumosql_sql::scripts::Disposition::Unknown && !s.definition
            })
            .count();
        let confidence = if unknown > 0 { "low" } else { "medium" };
        if unknown > 0 {
            code.gap(
                &format!("file:{}", job.path),
                "statements",
                &format!(
                    "{unknown} statement(s) could not be read; the tables they use may be missing"
                ),
            );
        }
        for write in &analysis.writes {
            let Some(name) = code.name_in(&sql_name(&write.table), job_project, job_dataset) else {
                continue;
            };
            if !written.contains(&name.key) {
                code.define(
                    &name,
                    "job",
                    &job.path,
                    &job.name,
                    &job.owner,
                    owner_origin,
                    &[],
                )?;
            }
            let mut statement = detail.clone();
            statement.insert("statement".into(), json!(write.kind));
            code.edge(
                "writes",
                &name,
                "job_file",
                &actor,
                "parsed",
                confidence,
                job_project,
                &job.path,
                statement,
            )?;
            written.insert(name.key);
        }
        for table in analysis.all_reads() {
            let Some(name) = code.name_in(&sql_name(&table), job_project, job_dataset) else {
                continue;
            };
            code.edge(
                "reads",
                &name,
                "job_file",
                &actor,
                "parsed",
                confidence,
                job_project,
                &job.path,
                detail.clone(),
            )?;
        }
        if written.is_empty() {
            code.gap(
                &format!("file:{}", job.path),
                "destination",
                "the SQL writes no table and the manifest names no destination (a scheduled query's destination setting lives outside the SQL: add it to jobs.yml)",
            );
        }
    }
    let extra = options(json!({"jobs": definitions.len()}));
    code.finish(Some(location), git, "ok", extra)
}

// ------------------------------------------------------------------------------------ job history

/// Load, copy and extract jobs of an API job resource: the tables they read and write, and the
/// job type.
fn api_extras(record: &Map<String, Value>) -> Map<String, Value> {
    let mut extras = Map::new();
    let configuration = record.get("configuration").and_then(Value::as_object);
    if let Some(configuration) = configuration {
        if let Some(job_type) = configuration.get("jobType").filter(|v| !v.is_null()) {
            extras.insert("job_type".into(), job_type.clone());
        }
        for kind in ["load", "copy", "extract", "query"] {
            let Some(section) = configuration.get(kind).and_then(Value::as_object) else {
                continue;
            };
            extras
                .entry("job_type")
                .or_insert_with(|| json!(kind.to_uppercase()));
            if let Some(destination) = section.get("destinationTable").filter(|v| !v.is_null()) {
                extras.insert("destination_table".into(), destination.clone());
            }
            if kind == "copy" {
                let sources = match section.get("sourceTables") {
                    Some(Value::Array(items)) => items.clone(),
                    _ => section
                        .get("sourceTable")
                        .map(|v| vec![v.clone()])
                        .unwrap_or_default(),
                };
                extras.insert("copy_sources".into(), Value::Array(sources));
            }
            if kind == "extract" {
                if let Some(source) = section.get("sourceTable") {
                    extras.insert("copy_sources".into(), Value::Array(vec![source.clone()]));
                }
            }
        }
    }
    if let Some(end) = record
        .get("statistics")
        .and_then(Value::as_object)
        .and_then(|s| s.get("endTime"))
        .filter(|v| !v.is_null())
    {
        extras.insert("end_time".into(), end.clone());
    }
    extras
}

fn present(value: Option<&Value>) -> Option<&Value> {
    value.filter(|v| !v.is_null() && v.as_str() != Some(""))
}

fn failed_value(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !s.is_empty() && s != "null",
        Some(Value::Object(map)) => !map.is_empty(),
        Some(_) => true,
    }
}

/// One job-history export. `covers` names projects the export covers completely
/// (`JOBS_BY_PROJECT` of each); `unavailable` maps a project to why its job history could not be
/// read, so answers name that gap. With no `path`, only the coverage notes are recorded.
///
/// Jobs are deduplicated by project and job id, so ingesting an overlapping export again adds only
/// the new jobs. Dry runs and script parents whose child jobs are present are skipped (their
/// children carry the reads). Query text is hashed, never stored.
pub fn ingest_jobs(
    index: &mut AssetIndex,
    path: Option<&Path>,
    project: &str,
    covers: &[String],
    unavailable: &BTreeMap<String, String>,
) -> Result<Summary, IngestError> {
    index.writable()?;
    let Some(path) = path else {
        return index_jobs(
            index,
            None,
            project,
            covers,
            unavailable,
            "coverage:declared",
        );
    };
    let records = kumosql_refactor::costs::read_job_records(path).map_err(|e| {
        IngestError(format!(
            "{} cannot be read as job history ({})",
            file_label(path),
            clip200(&e)
        ))
    })?;
    index_jobs(
        index,
        Some(&records),
        project,
        covers,
        unavailable,
        &absolute_text(Some(path)),
    )
}

/// Index supplied BigQuery job resources or JOBS rows under a logical source name.
/// Uses the same deduplication, coverage and principal storage policy as [`ingest_jobs`].
/// Only the index is committed, and only when opened with a backing file.
pub fn ingest_job_records(
    index: &mut AssetIndex,
    records: &[Value],
    project: &str,
    covers: &[String],
    unavailable: &BTreeMap<String, String>,
    source_name: &str,
) -> Result<Summary, IngestError> {
    index_jobs(
        index,
        Some(records),
        project,
        covers,
        unavailable,
        &memory_location(source_name, "jobs"),
    )
}

fn index_jobs(
    index: &mut AssetIndex,
    records: Option<&[Value]>,
    project: &str,
    covers: &[String],
    unavailable: &BTreeMap<String, String>,
    location: &str,
) -> Result<Summary, IngestError> {
    let opts = options(json!({"project": project, "covers": covers, "unavailable": unavailable}));
    let sid = source_id("job_history", location);
    let when = now_iso();
    index.upsert_source(&sid, "job_history", location, opts, project, &when)?;
    index.data.gaps.retain(|_, g| g.source != sid);
    for (name, reason) in unavailable {
        let reason = if reason.is_empty() {
            "not accessible"
        } else {
            reason
        };
        index.add_gap(
            &sid,
            &format!("project:{}", name.to_lowercase()),
            "job history",
            reason,
        )?;
    }
    let Some(records) = records else {
        let summary =
            options(json!({"declared_unavailable": unavailable.keys().collect::<Vec<_>>()}));
        index.finish_source(&sid, "ok", summary.clone())?;
        index.commit()?;
        return Ok(summary);
    };
    let storage = index.meta().principal_storage.clone();
    let salt = index.salt().to_string();
    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    let bump = |counts: &mut BTreeMap<String, i64>, key: &str, by: i64| {
        *counts.entry(key.to_string()).or_default() += by;
    };
    let mut flats: Vec<Map<String, Value>> = Vec::new();
    for raw in records {
        let Some(map) = raw.as_object() else {
            bump(&mut counts, "invalid_record", 1);
            continue;
        };
        let mut flat = kumosql_refactor::costs::flatten_job_resource(map);
        for (k, v) in api_extras(map) {
            flat.entry(k).or_insert(v);
        }
        flats.push(flat);
    }
    let parents: BTreeSet<String> = flats
        .iter()
        .filter_map(|f| present(f.get("parent_job_id")).map(|v| value_text(Some(v))))
        .collect();
    let mut seen_projects: BTreeSet<String> = BTreeSet::new();
    let mut times: Vec<String> = Vec::new();
    for flat in &flats {
        let job = kumosql_refactor::costs::ObservedJob::from_record(&Value::Object(flat.clone()));
        if job.dry_run {
            bump(&mut counts, "dry_run", 1);
            continue;
        }
        if !job.job_id.is_empty() && parents.contains(&job.job_id) {
            bump(&mut counts, "script_parent", 1);
            continue;
        }
        let job_project = if job.project.is_empty() {
            project.to_string()
        } else {
            job.project.clone()
        };
        if !job_project.is_empty() {
            seen_projects.insert(job_project.to_lowercase());
        }
        let raw_principal = [
            "user_email",
            "principal_subject",
            "principal",
            "user",
            "service_account",
            "reader",
        ]
        .iter()
        .find_map(|k| present(flat.get(*k)).map(|v| value_text(Some(v))))
        .unwrap_or_default();
        let principal = P::normalise(&raw_principal);
        let principal_kind = P::kind(&raw_principal);
        if principal.is_empty() {
            bump(&mut counts, "no_principal", 1);
        }
        let statement = job.statement_type.to_uppercase();
        let job_type = value_text(flat.get("job_type")).to_uppercase();
        let created = present(flat.get("creation_time"))
            .or_else(|| present(flat.get("creationTime")))
            .and_then(parse_time)
            .or_else(|| {
                job.creation_time
                    .as_deref()
                    .and_then(super::store::parse_time_text)
            })
            .map(|t| iso(&t))
            .unwrap_or_default();
        let ended = present(flat.get("end_time"))
            .and_then(parse_time)
            .map(|t| iso(&t))
            .unwrap_or_default();
        if !created.is_empty() {
            times.push(created.clone());
        }
        let text = job.query.clone();
        let query_hash = if text.is_empty() {
            String::new()
        } else {
            let normal = text.split_whitespace().collect::<Vec<_>>().join(" ");
            hex::encode(Sha256::digest(normal.as_bytes()))[..16].to_string()
        };
        let failed = failed_value(job.error_result.as_ref());
        let name_options = NameOptions {
            default_project: &job_project,
            default_dataset: "",
            fold_shards: true,
        };
        let mut reads: BTreeSet<String> = BTreeSet::new();
        let mut writes: BTreeSet<String> = BTreeSet::new();
        let mut assets: Vec<TableName> = Vec::new();
        let add = |reference: &Value, into: &mut BTreeSet<String>, assets: &mut Vec<TableName>| {
            if let Some(name) = super::store::table_name_with(reference, &name_options) {
                into.insert(name.key.clone());
                assets.push(name);
            }
        };
        for reference in &job.referenced_tables {
            add(reference, &mut reads, &mut assets);
        }
        if let Some(Value::Array(sources)) = flat.get("copy_sources") {
            for reference in sources {
                add(reference, &mut reads, &mut assets);
            }
        }
        let mut refs_from = "none";
        if !reads.is_empty() {
            refs_from = "job";
        }
        let mut destination_key = String::new();
        if let Some(destination) = present(job.destination_table.as_ref()) {
            // an anonymous result table (a dataset starting with _) is no destination
            if let Some(name) = super::store::table_name_with(destination, &name_options) {
                destination_key = name.key.clone();
                writes.insert(name.key.clone());
                assets.push(name);
                refs_from = "job";
            }
        }
        if reads.is_empty() && !text.is_empty() {
            if present(flat.get("query_truncated")).is_some()
                || present(flat.get("truncated")).is_some()
            {
                bump(&mut counts, "truncated_text", 1);
            }
            let analysis = kumosql_sql::analyse_script(&text);
            for table in analysis.all_reads() {
                add(&Value::String(sql_name(&table)), &mut reads, &mut assets);
            }
            for write in &analysis.writes {
                add(
                    &Value::String(sql_name(&write.table)),
                    &mut writes,
                    &mut assets,
                );
            }
            if !reads.is_empty() || !writes.is_empty() {
                refs_from = "parsed_text";
            }
        }
        if refs_from == "none" {
            bump(&mut counts, "no_tables", 1);
        }
        let is_view = VIEW_STATEMENTS.contains(&statement.as_str());
        let role_write = if is_view { "define" } else { "write" };
        if is_view {
            reads.clear(); // a view definition moves no data: it reads nothing
        }
        let stored_principal = P::stored(&principal, &storage, &salt);
        let job_key = if job.job_id.is_empty() {
            let identity = json!([job_project, created, principal, query_hash, reads, writes]);
            format!(
                "row:{}",
                &hex::encode(Sha256::digest(identity.to_string().as_bytes()))[..24]
            )
        } else {
            format!("{job_project}:{}", job.job_id)
        };
        for name in &assets {
            index.add_asset(name)?;
        }
        if index.data.jobs.contains_key(&job_key) {
            bump(&mut counts, "already_indexed", 1);
            continue;
        }
        index.data.jobs.insert(
            job_key.clone(),
            JobRow {
                job_key: job_key.clone(),
                source: sid.clone(),
                project: job_project.clone(),
                principal: stored_principal,
                principal_kind: principal_kind.to_string(),
                created: (!created.is_empty()).then(|| created.clone()),
                ended: (!ended.is_empty()).then(|| ended.clone()),
                statement_type: statement.clone(),
                job_type,
                destination: destination_key,
                query_hash,
                failed,
                refs_from: refs_from.into(),
            },
        );
        bump(&mut counts, "jobs", 1);
        bump(&mut counts, "failed", i64::from(failed));
        for key in &reads {
            let r = JobRef {
                job_key: job_key.clone(),
                asset: key.clone(),
                role: "read".into(),
            };
            index.data.job_refs.insert(r.key(), r);
        }
        for key in &writes {
            let r = JobRef {
                job_key: job_key.clone(),
                asset: key.clone(),
                role: role_write.into(),
            };
            index.data.job_refs.insert(r.key(), r);
        }
    }
    rebuild_observed_edges(index)?;
    let mut summary: Summary = counts.into_iter().map(|(k, v)| (k, json!(v))).collect();
    summary.insert("records".into(), json!(records.len()));
    let covered: BTreeSet<String> = covers.iter().map(|c| c.to_lowercase()).collect();
    let projects: BTreeSet<String> = seen_projects.union(&covered).cloned().collect();
    summary.insert("projects".into(), json!(projects));
    summary.insert("covers".into(), json!(covered));
    summary.insert("first_job".into(), json!(times.iter().min()));
    summary.insert("last_job".into(), json!(times.iter().max()));
    index.finish_source(&sid, "ok", summary.clone())?;
    index.commit()?;
    Ok(summary)
}

/// Observed edges, recomputed from every stored job: one per table, role, principal, project and
/// source.
pub fn rebuild_observed_edges(index: &mut AssetIndex) -> Result<(), IngestError> {
    index.writable()?;
    index.data.edges.retain(|_, e| e.origin != "observed");
    struct Group {
        first: Option<String>,
        last: Option<String>,
        all_job: bool,
        jobs: BTreeSet<String>,
        kind: String,
    }
    let mut groups: BTreeMap<(String, String, String, String, String), Group> = BTreeMap::new();
    for r in index.data.job_refs.values() {
        let Some(job) = index.data.jobs.get(&r.job_key) else {
            continue;
        };
        if job.failed {
            continue;
        }
        let key = (
            r.role.clone(),
            r.asset.clone(),
            job.principal.clone(),
            job.project.clone(),
            job.source.clone(),
        );
        let at = job.ended.clone().or_else(|| job.created.clone());
        let group = groups.entry(key).or_insert(Group {
            first: None,
            last: None,
            all_job: true,
            jobs: BTreeSet::new(),
            kind: String::new(),
        });
        if let Some(at) = at {
            if group.first.as_ref().is_none_or(|f| at < *f) {
                group.first = Some(at.clone());
            }
            if group.last.as_ref().is_none_or(|l| at > *l) {
                group.last = Some(at);
            }
        }
        group.all_job &= job.refs_from == "job";
        group.jobs.insert(job.job_key.clone());
        if job.principal_kind > group.kind {
            group.kind = job.principal_kind.clone();
        }
    }
    for ((role, asset, principal, project, source), group) in groups {
        let mut detail = Map::new();
        detail.insert("principal_kind".into(), json!(group.kind));
        detail.insert("role".into(), json!(role));
        index.add_edge(EdgeRow {
            relation: if role == "read" { "reads" } else { "writes" }.into(),
            asset,
            actor_kind: "principal".into(),
            actor: principal,
            actor_project: project,
            origin: "observed".into(),
            source,
            path: String::new(),
            first_seen: group.first.unwrap_or_default(),
            last_seen: group.last.unwrap_or_default(),
            confidence: if group.all_job { "high" } else { "medium" }.into(),
            count: group.jobs.len() as u64,
            detail,
        })?;
    }
    Ok(())
}

// ----------------------------------------------------------------------------------- BI workbooks

fn common_parent(paths: &[PathBuf]) -> PathBuf {
    let absolute: Vec<PathBuf> = paths.iter().map(|p| absolute(p)).collect();
    let mut common = absolute[0].clone();
    for path in &absolute[1..] {
        while !path.starts_with(&common) {
            if !common.pop() {
                break;
            }
        }
    }
    common
}

fn files_with(paths: &[PathBuf], suffixes: &[&str]) -> Result<Vec<PathBuf>, IngestError> {
    let mut files = Vec::new();
    for path in paths {
        if path.is_dir() {
            let mut found: Vec<PathBuf> = super::references::walk_files(path, false)
                .into_iter()
                .map(|(p, _)| p)
                .filter(|p| {
                    let name = p.to_string_lossy().to_lowercase();
                    suffixes.iter().any(|s| name.ends_with(s))
                })
                .collect();
            found.sort();
            files.extend(found);
        } else if path.is_file() {
            files.push(path.clone());
        } else {
            return Err(IngestError(format!(
                "{} was not found",
                kumosql_core::fs_paths::display_path(path)
            )));
        }
    }
    Ok(files)
}

/// The one location that stands for all the paths, and their files with one of the `suffixes`,
/// each labelled by its path below that location's folder.
fn labelled_files(
    paths: &[PathBuf],
    suffixes: &[&str],
) -> Result<(PathBuf, Vec<(String, PathBuf)>), IngestError> {
    let files = files_with(paths, suffixes)?;
    let location = if paths.len() == 1 {
        paths[0].clone()
    } else {
        common_parent(paths)
    };
    let base = if location.is_dir() {
        location.clone()
    } else {
        location.parent().map(Path::to_path_buf).unwrap_or_default()
    };
    let label = |file: &Path| relative_to(file, &base).unwrap_or_else(|| posix(&absolute(file)));
    let labelled = files.into_iter().map(|f| (label(&f), f)).collect();
    Ok((location, labelled))
}

/// Tableau workbooks (`.twb`, `.twbx`, or folders of them): the tables each data source reads,
/// recorded as edges and as `workbook_relation` references.
pub fn ingest_workbooks(index: &mut AssetIndex, paths: &[PathBuf]) -> Result<Summary, IngestError> {
    if paths.is_empty() {
        return Err(IngestError("no workbook given".into()));
    }
    let (location, files) = labelled_files(paths, crate::bi_workbook::SUFFIXES)?;
    let opts =
        options(json!({"paths": paths.iter().map(|p| absolute_text(Some(p))).collect::<Vec<_>>()}));
    let code = start(
        index,
        "workbook",
        &absolute_text(Some(&location)),
        opts,
        "",
        None,
    )?;
    let books = files
        .into_iter()
        .map(|(label, file)| (label, crate::bi_workbook::open_workbook(&file)));
    index_workbooks(code, books)
}

/// Index named Tableau workbooks from `(label, bytes)` pairs. The label's suffix selects
/// `.twb` or `.twbx`. Labels are provenance only, never files to open or patch.
/// Reusing `source_name` replaces the whole batch, including references and gaps.
pub fn ingest_workbooks_in_memory(
    index: &mut AssetIndex,
    books: impl IntoIterator<Item = (impl Into<String>, impl AsRef<[u8]>)>,
    source_name: &str,
) -> Result<Summary, IngestError> {
    let mut books = books.into_iter().peekable();
    if books.peek().is_none() {
        return Err(IngestError("no workbook given".into()));
    }
    let location = memory_location(source_name, "workbooks");
    let code = start(index, "workbook", &location, Map::new(), "", None)?;
    let books = books.map(|(label, bytes)| {
        let label = label.into();
        let book = crate::bi_workbook::read_workbook(bytes.as_ref(), &label);
        (label, book)
    });
    index_workbooks(code, books)
}

fn index_workbooks(
    mut code: Code<'_>,
    books: impl Iterator<Item = (String, Result<Workbook, WorkbookError>)>,
) -> Result<Summary, IngestError> {
    let mut count = 0;
    for (label, book) in books {
        count += 1;
        let view = match book {
            Ok(book) => book.view(),
            Err(e) => {
                code.gap(&format!("file:{label}"), "workbook", &clip200(&e.0));
                continue;
            }
        };
        let mut billing: HashMap<String, String> = HashMap::new();
        for datasource in &view.datasources {
            let projects: BTreeSet<String> = datasource
                .connections
                .iter()
                .map(|c| {
                    c.get("billing_project")
                        .filter(|v| !v.is_empty())
                        .or_else(|| c.get("project"))
                        .cloned()
                        .unwrap_or_default()
                })
                .filter(|p| !p.is_empty())
                .collect();
            let single = if projects.len() == 1 {
                projects.into_iter().next().unwrap_or_default()
            } else {
                String::new()
            };
            billing.insert(datasource.name.clone(), single);
        }
        for entry in crate::bi_workbook::tables_read(&view) {
            let actor = format!("{label}!{}", entry.datasource);
            for table in &entry.tables {
                let Some(name) = super::store::table_name(&table.table) else {
                    continue;
                };
                let custom = table.via == "custom_sql";
                let confidence = if custom || table.completed_from.is_some() {
                    "medium"
                } else {
                    "high"
                };
                let mut detail = Map::new();
                detail.insert("relation".into(), json!(table.relation));
                detail.insert("via".into(), json!(table.via));
                if let Some(from) = &table.completed_from {
                    detail.insert("completed_from".into(), json!(from));
                }
                let origin = if table.via == "table" {
                    "declared"
                } else {
                    "parsed"
                };
                let project = billing.get(&entry.name).cloned().unwrap_or_default();
                code.edge(
                    "reads", &name, "workbook", &actor, origin, confidence, &project, &label,
                    detail,
                )?;
                code.index.data.refs.push(RefRow {
                    asset: name.key.clone(),
                    source: code.source.clone(),
                    path: label.clone(),
                    line: 0,
                    col: 0,
                    end_col: 0,
                    offset: -1,
                    length: 0,
                    text: table.relation.clone(),
                    parts: Vec::new(),
                    kind: "workbook_relation".into(),
                    form: if name.partial {
                        "dataset.table"
                    } else {
                        "project.dataset.table"
                    }
                    .into(),
                    file_kind: "workbook".into(),
                    generated: false,
                    file_sha256: String::new(),
                    context: format!("data source {}", entry.datasource),
                    ambiguity: 1,
                });
            }
            for unparsed in &entry.unparsed {
                let reason = clip200(&format!(
                    "custom SQL {:?}: {}",
                    unparsed.relation, unparsed.reason
                ));
                code.gap(
                    &format!("file:{label}"),
                    &format!("data source {}", entry.datasource),
                    &reason,
                );
            }
        }
    }
    let extra = options(json!({"workbooks": count}));
    code.finish(None, false, "ok", extra)
}

// --------------------------------------------------------------------------------------- notebooks

/// Original cell index, SQL and optional magic project, without retaining outputs or other code.
fn sql_cells(json: &Map<String, Value>) -> Vec<(usize, String, String)> {
    json.get("cells")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .filter(|(_, cell)| cell.get("cell_type").and_then(Value::as_str) == Some("code"))
        .filter_map(|(number, cell)| {
            let source = match cell.get("source") {
                Some(Value::Array(parts)) => parts
                    .iter()
                    .map(|p| value_text(Some(p)))
                    .collect::<String>(),
                other => value_text(other),
            };
            magic_sql(&source).map(|(sql, project)| (number, sql, project))
        })
        .collect()
}

/// Procedures and table functions defined anywhere in the SQL one ingest reads, so a `CALL` in
/// one file or cell runs the body another file or cell defines (its reads and writes are the
/// body's) instead of being an unread statement.
struct Routines {
    procedures: indexmap::IndexMap<String, kumosql_sql::scripts::Procedure>,
    functions: indexmap::IndexMap<String, kumosql_sql::scripts::TableFunction>,
}

impl Routines {
    fn of<'t>(texts: impl Iterator<Item = &'t str> + Clone) -> Self {
        Routines {
            procedures: kumosql_sql::scripts::collect_procedures(texts.clone()),
            functions: kumosql_sql::scripts::collect_table_functions(texts),
        }
    }

    fn analyse(&self, sql: &str) -> kumosql_sql::ScriptAnalysis {
        kumosql_sql::scripts::analyse_script_with(sql, &self.procedures, &self.functions)
    }
}

fn magic_sql(source: &str) -> Option<(String, String)> {
    let mut lines = source.lines();
    let first = lines.next()?.trim();
    let rest = first
        .strip_prefix("%%bigquery")
        .or_else(|| first.strip_prefix("%%sql"))?;
    let words: Vec<&str> = rest.split_whitespace().collect();
    let project = words
        .iter()
        .position(|w| *w == "--project")
        .and_then(|at| words.get(at + 1))
        .map(|p| p.to_string())
        .unwrap_or_default();
    Some((lines.collect::<Vec<_>>().join("\n"), project))
}

/// Jupyter notebooks (`.ipynb`, or folders of them): the tables their SQL cells (`%%bigquery`,
/// `%%sql`) read and write. Their text is searched by `references()` too.
pub fn ingest_notebooks(
    index: &mut AssetIndex,
    paths: &[PathBuf],
    project: &str,
    dataset: &str,
) -> Result<Summary, IngestError> {
    if paths.is_empty() {
        return Err(IngestError("no notebook given".into()));
    }
    let (location, files) = labelled_files(paths, &[".ipynb"])?;
    let opts = options(
        json!({"paths": paths.iter().map(|p| absolute_text(Some(p))).collect::<Vec<_>>(),
                              "project": project, "dataset": dataset}),
    );
    let code = start(
        index,
        "notebooks",
        &absolute_text(Some(&location)),
        opts,
        project,
        None,
    )?;
    let notebooks = files
        .into_iter()
        .map(|(label, file)| (label, crate::notebook_text::read_notebook(&file)));
    index_notebooks(code, notebooks, project, dataset)
}

/// Index `(label, notebook JSON)` pairs without executing code or opening the labels as paths.
/// SQL cells share routine definitions across the batch. A magic's `--project` overrides
/// `project`. Reusing `source_name` replaces the whole batch, including gaps.
pub fn ingest_notebooks_in_memory(
    index: &mut AssetIndex,
    notebooks: impl IntoIterator<Item = (impl Into<String>, impl AsRef<str>)>,
    project: &str,
    dataset: &str,
    source_name: &str,
) -> Result<Summary, IngestError> {
    let mut notebooks = notebooks.into_iter().peekable();
    if notebooks.peek().is_none() {
        return Err(IngestError("no notebook given".into()));
    }
    let location = memory_location(source_name, "notebooks");
    let opts = options(json!({"project": project, "dataset": dataset}));
    let code = start(index, "notebooks", &location, opts, project, None)?;
    let notebooks = notebooks.map(|(label, text)| {
        let label = label.into();
        let notebook = crate::notebook_text::parse_notebook(text.as_ref(), &label);
        (label, notebook)
    });
    index_notebooks(code, notebooks, project, dataset)
}

fn index_notebooks(
    mut code: Code<'_>,
    notebooks: impl Iterator<Item = (String, Result<Notebook, NotebookError>)>,
    project: &str,
    dataset: &str,
) -> Result<Summary, IngestError> {
    let notebooks: Vec<_> = notebooks
        .map(|(label, notebook)| {
            let cells = match notebook {
                Ok(n) => sql_cells(&n.json),
                Err(e) => {
                    code.gap(&format!("file:{label}"), "notebook", &clip200(&e.0));
                    Vec::new()
                }
            };
            (label, cells)
        })
        .collect();
    let count = notebooks.len();
    let routines = Routines::of(
        notebooks
            .iter()
            .flat_map(|(_, cells)| cells.iter().map(|(_, sql, _)| sql.as_str())),
    );
    let mut cells = 0;
    for (label, sql_cells) in notebooks {
        for (number, sql, magic_project) in sql_cells {
            cells += 1;
            let cell_project = if magic_project.is_empty() {
                project.to_string()
            } else {
                magic_project
            };
            let actor = format!("{label}#cell{}", number + 1);
            let analysis = routines.analyse(&sql);
            let unknown = analysis
                .statements
                .iter()
                .filter(|s| {
                    s.disposition == kumosql_sql::scripts::Disposition::Unknown && !s.definition
                })
                .count();
            let confidence = if unknown > 0 { "low" } else { "medium" };
            if unknown > 0 {
                code.gap(
                    &format!("file:{label}"),
                    &format!("cell {}", number + 1),
                    "its SQL could not be read; the tables it uses may be missing",
                );
            }
            let mut detail = Map::new();
            detail.insert("cell".into(), json!(number + 1));
            for table in analysis.all_reads() {
                if let Some(name) = code.name_in(&sql_name(&table), &cell_project, dataset) {
                    code.edge(
                        "reads",
                        &name,
                        "notebook",
                        &actor,
                        "parsed",
                        confidence,
                        &cell_project,
                        &label,
                        detail.clone(),
                    )?;
                }
            }
            for write in &analysis.writes {
                if let Some(name) = code.name_in(&sql_name(&write.table), &cell_project, dataset) {
                    code.edge(
                        "writes",
                        &name,
                        "notebook",
                        &actor,
                        "parsed",
                        confidence,
                        &cell_project,
                        &label,
                        detail.clone(),
                    )?;
                }
            }
        }
    }
    let extra = options(json!({"notebooks": count, "sql_cells": cells}));
    code.finish(None, false, "ok", extra)
}

// ------------------------------------------------------------------------- boundary files and docs

/// A boundary file: producers outside the repository write, consumers read.
pub fn ingest_boundary(index: &mut AssetIndex, path: &Path) -> Result<Summary, IngestError> {
    let spec =
        kumosql_pipeline::read_boundary_file(path).map_err(|e| IngestError(e.to_string()))?;
    index_boundary(index, &spec, &absolute_text(Some(path)))
}

/// Index an already parsed boundary, using each SQL file's text directly. The spec's base
/// and SQL labels are never resolved on disk. Reuse the source name to replace its rows.
pub fn ingest_boundary_spec(
    index: &mut AssetIndex,
    spec: &kumosql_pipeline::boundary::BoundarySpec,
    source_name: &str,
) -> Result<Summary, IngestError> {
    index_boundary(index, spec, &memory_location(source_name, "boundary"))
}

fn index_boundary(
    index: &mut AssetIndex,
    spec: &kumosql_pipeline::boundary::BoundarySpec,
    location: &str,
) -> Result<Summary, IngestError> {
    let mut code = start(index, "boundary", location, Map::new(), "", None)?;
    for producer in &spec.producers {
        let Some(name) = super::store::table_name(&producer.table) else {
            continue;
        };
        let label = producer.label();
        let actor = if label.is_empty() {
            "producer".to_string()
        } else {
            label
        };
        let mut detail = Map::new();
        if !producer.url.is_empty() {
            detail.insert("url".into(), json!(producer.url));
        }
        code.edge(
            "writes", &name, "producer", &actor, "declared", "high", "", "", detail,
        )?;
        let first_sql = producer
            .sqls
            .first()
            .map(|s| s.path.clone())
            .unwrap_or_default();
        code.define(&name, "producer", &first_sql, &actor, "", "", &[])?;
        for sql in &producer.sqls {
            for table in kumosql_sql::analyse_script(&sql.text).all_reads() {
                if let Some(upstream) = super::store::table_name(&sql_name(&table)) {
                    code.edge(
                        "reads",
                        &upstream,
                        "producer",
                        &actor,
                        "parsed",
                        "medium",
                        "",
                        &sql.path,
                        Map::new(),
                    )?;
                }
            }
        }
        if producer.sqls.is_empty() {
            code.gap(
                &format!("table:{}", name.key),
                &format!("producer {actor}"),
                &producer.no_sql_reason(),
            );
        }
    }
    for consumer in &spec.consumers {
        if let Some(sql) = &consumer.sql {
            for table in kumosql_sql::analyse_script(&sql.text).all_reads() {
                if let Some(name) = super::store::table_name(&sql_name(&table)) {
                    let actor = format!("{} {}", consumer.kind, consumer.name);
                    code.edge(
                        "reads",
                        &name,
                        "consumer",
                        &actor,
                        "parsed",
                        "medium",
                        "",
                        &sql.path,
                        Map::new(),
                    )?;
                }
            }
        } else if !consumer.patterns.is_empty() {
            code.gap(
                "source",
                &format!("consumer {}", consumer.name),
                "its files are matched by pattern; the index reads only a consumer's sql",
            );
        }
    }
    let extra =
        options(json!({"producers": spec.producers.len(), "consumers": spec.consumers.len()}));
    code.finish(None, false, "ok", extra)
}

/// A folder of docs (Markdown, YAML, text, notebooks) searched by `references(name)`; it defines nothing.
pub fn ingest_docs(index: &mut AssetIndex, folder: &Path) -> Result<Summary, IngestError> {
    if !folder.exists() {
        return Err(IngestError(format!(
            "{} was not found",
            kumosql_core::fs_paths::display_path(folder)
        )));
    }
    let code = start(index, "docs", &posix(folder), Map::new(), "", None)?;
    code.finish(None, false, "ok", Map::new())
}

// ------------------------------------------------------------------------- references, after ingest

#[allow(clippy::too_many_arguments)]
fn record_walk_results(
    index: &mut AssetIndex,
    source_id: &str,
    walk: Walk,
    files: &mut usize,
    references: &mut usize,
    too_large: &mut Vec<String>,
    unreadable: &mut Vec<String>,
    truncated: &mut bool,
) {
    for f in &walk.files {
        let row = FileRow {
            source: source_id.to_string(),
            path: f.path.clone(),
            size: f.size,
            sha256: f.sha256.clone(),
            file_kind: f.kind.clone(),
            generated: f.generated,
            scanned: f.scanned,
        };
        index.data.files.insert(row.key(), row);
    }
    for r in &walk.references {
        index.data.refs.push(RefRow {
            asset: r.asset.clone(),
            source: source_id.to_string(),
            path: r.path.clone(),
            line: r.line,
            col: r.col,
            end_col: r.end_col,
            offset: r.offset as i64,
            length: r.length,
            text: r.text.clone(),
            parts: r.parts.clone(),
            kind: r.kind.clone(),
            form: r.form.clone(),
            file_kind: r.file_kind.clone(),
            generated: r.generated,
            file_sha256: r.file_sha256.clone(),
            context: r.context.clone(),
            ambiguity: r.ambiguity,
        });
    }
    *files += walk.files.len();
    *references += walk.references.len();
    too_large.extend(walk.too_large);
    unreadable.extend(walk.unreadable);
    *truncated |= walk.truncated;
}

fn record_scan_gaps(
    index: &mut AssetIndex,
    source_id: &str,
    too_large: &[String],
    unreadable: &[String],
    truncated: bool,
) -> Result<(), IngestError> {
    // The gaps of all the source's folders together: the first 20 files of each kind, then
    // one gap that counts the rest, so no file is left out without a word.
    for label in too_large.iter().take(20) {
        index.add_gap(
            source_id,
            &format!("file:{label}"),
            "references",
            "larger than 2 MB, not scanned",
        )?;
    }
    if too_large.len() > 20 {
        index.add_gap(
            source_id,
            "source:too_large",
            "references",
            &format!(
                "{} more file(s) larger than 2 MB were not scanned",
                too_large.len() - 20
            ),
        )?;
    }
    for label in unreadable.iter().take(20) {
        index.add_gap(
            source_id,
            &format!("file:{label}"),
            "references",
            "could not be read, not scanned",
        )?;
    }
    if unreadable.len() > 20 {
        index.add_gap(
            source_id,
            "source:unreadable",
            "references",
            &format!(
                "{} more file(s) could not be read and were not scanned",
                unreadable.len() - 20
            ),
        )?;
    }
    if truncated {
        index.add_gap(
            source_id,
            "source",
            "references",
            "the folder has more files or bytes than one scan reads; later files were not scanned",
        )?;
    }
    Ok(())
}

/// Scan the files of every code and docs source for every table the index now knows.
///
/// Run after each ingest, so a table one source adds is found in the files of every other. A
/// source whose folder is gone keeps its earlier references and gets a gap that says so.
pub fn rescan_references(index: &mut AssetIndex) -> Result<Summary, IngestError> {
    rescan_references_with(index, walk_and_scan)
}

/// Scan an in-memory `path -> text` map for every table the index now knows, with zero
/// filesystem I/O.
///
/// Replaces files and references previously recorded by an earlier
/// [`rescan_references_in_memory`] call while preserving disk-backed sources and their rows.
pub fn rescan_references_in_memory(
    index: &mut AssetIndex,
    files: &BTreeMap<String, String>,
) -> Result<Summary, IngestError> {
    index.writable()?;
    let targets = name_targets(index);
    let book = NameBook::new(targets.iter());
    let sid = source_id("files", "memory:files");
    let when = now_iso();
    index.upsert_source(&sid, "files", "memory:files", Map::new(), "", &when)?;
    index
        .data
        .gaps
        .retain(|_, g| !(g.source == sid && g.what == "references"));
    index.data.files.retain(|_, f| f.source != sid);
    index
        .data
        .refs
        .retain(|r| r.source != sid || r.kind == "workbook_relation");

    let mut budget = MAX_TOTAL_BYTES;
    let walk = scan_files_in_memory(files, &book, "", &mut budget);
    let (mut file_count, mut ref_count) = (0usize, 0usize);
    let mut too_large = Vec::new();
    let mut unreadable = Vec::new();
    let mut truncated = false;
    record_walk_results(
        index,
        &sid,
        walk,
        &mut file_count,
        &mut ref_count,
        &mut too_large,
        &mut unreadable,
        &mut truncated,
    );
    record_scan_gaps(index, &sid, &too_large, &unreadable, truncated)?;
    let status = if too_large.is_empty() && unreadable.is_empty() && !truncated {
        "ok"
    } else {
        "partial"
    };
    let summary = options(json!({"files": file_count, "references": ref_count}));
    index.finish_source(&sid, status, summary.clone())?;
    index.commit()?;
    Ok(summary)
}

/// [`rescan_references`] with the folder walk given, so a test can stand in for the file system.
fn rescan_references_with(
    index: &mut AssetIndex,
    mut walk_and_scan: impl FnMut(&Path, &NameBook, &str, &mut i64) -> Walk,
) -> Result<Summary, IngestError> {
    index.writable()?;
    let targets = name_targets(index);
    let book = NameBook::new(targets.iter());
    let (mut files, mut references) = (0usize, 0usize);
    let sources: Vec<super::store::SourceRow> = index.sources().into_iter().cloned().collect();
    for source in sources {
        let Some((roots, main)) = source_roots(&source) else {
            continue;
        };
        index
            .data
            .gaps
            .retain(|_, g| !(g.source == source.id && g.what == "references"));
        if let Some(missing) = roots.iter().find(|r| !r.exists()) {
            let reason = format!(
                "{} is gone; its earlier references are kept",
                posix(missing)
            );
            index.add_gap(&source.id, "source", "references", &reason)?;
            continue;
        }
        index.data.files.retain(|_, f| f.source != source.id);
        index
            .data
            .refs
            .retain(|r| r.source != source.id || r.kind == "workbook_relation");
        let mut budget = MAX_TOTAL_BYTES;
        let mut too_large: Vec<String> = Vec::new();
        let mut unreadable: Vec<String> = Vec::new();
        let mut truncated = false;
        for root in &roots {
            let prefix = if main
                .as_deref()
                .is_some_and(|m| crate::fsutil::path_key(m) == crate::fsutil::path_key(root))
            {
                String::new()
            } else {
                prefix_for(root, main.as_deref())
            };
            let walk = walk_and_scan(root, &book, &prefix, &mut budget);
            record_walk_results(
                index,
                &source.id,
                walk,
                &mut files,
                &mut references,
                &mut too_large,
                &mut unreadable,
                &mut truncated,
            );
        }
        record_scan_gaps(index, &source.id, &too_large, &unreadable, truncated)?;
    }
    index.commit()?;
    Ok(options(json!({"files": files, "references": references})))
}

fn option_paths(source: &super::store::SourceRow, key: &str) -> Vec<PathBuf> {
    source
        .options
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default()
}

/// The folders (or files) [`rescan_references`] searches for one recorded source, and the folder its
/// reference paths are relative to (`None`: they are absolute); `None` for a source with no text
/// files to search.
pub fn source_roots(source: &super::store::SourceRow) -> Option<(Vec<PathBuf>, Option<PathBuf>)> {
    if !matches!(
        source.kind.as_str(),
        "dataform" | "dbt" | "sql_jobs" | "docs" | "notebooks"
    ) {
        return None;
    }
    let scan = option_paths(source, "scan");
    let virtual_location = source.is_in_memory() || source.location.starts_with("coverage:");
    if virtual_location && scan.is_empty() {
        return None;
    }
    let location = PathBuf::from(&source.location);
    let mut roots: Vec<PathBuf> = Vec::new();
    if !virtual_location {
        let root = if source.kind == "docs" || source.kind == "notebooks" || location.is_dir() {
            location.clone()
        } else {
            location.parent().map(Path::to_path_buf).unwrap_or_default()
        };
        if !(source.kind == "dataform" && location.is_file()) {
            roots.push(root); // a compiled graph has no source folder to scan unless --scan names one
        }
    }
    roots.extend(scan);
    roots.retain(|r| !r.as_os_str().is_empty());
    let main = (!virtual_location && roots.first() == Some(&location) && location.is_dir())
        .then_some(location);
    Some((roots, main))
}

fn prefix_for(root: &Path, main: Option<&Path>) -> String {
    if let Some(main) = main {
        if let Some(relative) = relative_to(root, main) {
            if root.is_dir() {
                return format!("{}/", relative.trim_end_matches('/'));
            }
            return match relative.rsplit_once('/') {
                Some((folder, _)) => format!("{folder}/"),
                None => String::new(),
            };
        }
    }
    let base = if root.is_dir() {
        root.to_path_buf()
    } else {
        root.parent().map(Path::to_path_buf).unwrap_or_default()
    };
    format!("{}/", posix(&absolute(&base)).trim_end_matches('/'))
}

/// Every known table as a [`Target`]: its key parts, the model names a ref may use for it, and
/// its dbt source names.
pub fn name_targets(index: &AssetIndex) -> Vec<Target> {
    let mut names: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    let mut sources: BTreeMap<&str, BTreeSet<(String, String)>> = BTreeMap::new();
    for row in index.data.definitions.values() {
        if row.model.is_empty() {
            continue;
        }
        if row.kind == "dbt_source" && row.model.contains('.') {
            let (source, table) = row.model.split_once('.').expect("contains a dot");
            sources
                .entry(&row.asset)
                .or_default()
                .insert((source.to_lowercase(), table.to_lowercase()));
        } else if row.kind != "codeowners" && row.kind != "producer" {
            names
                .entry(&row.asset)
                .or_default()
                .insert(row.model.to_lowercase());
        }
    }
    index
        .data
        .assets
        .keys()
        .map(|key| Target {
            asset: key.clone(),
            parts: key.split('.').map(str::to_string).collect(),
            ref_names: names.get(key.as_str()).cloned().unwrap_or_default(),
            sources: sources.get(key.as_str()).cloned().unwrap_or_default(),
        })
        .collect()
}

// -------------------------------------------------------------------------------------------- refresh

/// The result of reading one source again.
pub type RefreshResult = Map<String, Value>;

fn option_text(source: &super::store::SourceRow, key: &str) -> String {
    value_text(source.options.get(key))
}

fn option_path(source: &super::store::SourceRow, key: &str) -> Option<PathBuf> {
    Some(option_text(source, key))
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn option_bool(source: &super::store::SourceRow, key: &str, default: bool) -> bool {
    source
        .options
        .get(key)
        .and_then(Value::as_bool)
        .unwrap_or(default)
}

/// Read file sources again, then rescan references. A source that cannot be read keeps
/// its rows and says why. In-memory batches are left in place until supplied again.
pub fn refresh(index: &mut AssetIndex) -> Result<Vec<RefreshResult>, IngestError> {
    index.writable()?;
    let mut results = Vec::new();
    let sources: Vec<super::store::SourceRow> = index.sources().into_iter().cloned().collect();
    for source in sources {
        if source.is_in_memory() {
            continue;
        }
        let location = PathBuf::from(&source.location);
        let scan = option_paths(&source, "scan");
        let outcome = match source.kind.as_str() {
            "dataform" => ingest_dataform(
                index,
                &location,
                option_path(&source, "source_schema").as_deref(),
                option_bool(&source, "git", true),
                &scan,
            ),
            "sql_jobs" => ingest_sql_jobs(
                index,
                &location,
                option_path(&source, "manifest").as_deref(),
                &option_text(&source, "project"),
                &option_text(&source, "dataset"),
                option_bool(&source, "git", true),
                &scan,
            ),
            "job_history" => {
                let covers: Vec<String> = source
                    .options
                    .get("covers")
                    .and_then(Value::as_array)
                    .map(|v| {
                        v.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let unavailable: BTreeMap<String, String> = source
                    .options
                    .get("unavailable")
                    .and_then(Value::as_object)
                    .map(|m| {
                        m.iter()
                            .map(|(k, v)| (k.clone(), value_text(Some(v))))
                            .collect()
                    })
                    .unwrap_or_default();
                let path =
                    (!source.location.starts_with("coverage:")).then_some(location.as_path());
                if path.is_some_and(|p| !p.exists()) {
                    Err(IngestError(format!(
                        "{} was not found",
                        kumosql_core::fs_paths::display_path(&location)
                    )))
                } else {
                    ingest_jobs(
                        index,
                        path,
                        &option_text(&source, "project"),
                        &covers,
                        &unavailable,
                    )
                }
            }
            "workbook" => {
                let mut paths = option_paths(&source, "paths");
                if paths.is_empty() {
                    paths.push(location.clone());
                }
                ingest_workbooks(index, &paths)
            }
            "notebooks" => {
                let mut paths = option_paths(&source, "paths");
                if paths.is_empty() {
                    paths.push(location.clone());
                }
                ingest_notebooks(
                    index,
                    &paths,
                    &option_text(&source, "project"),
                    &option_text(&source, "dataset"),
                )
            }
            "boundary" => ingest_boundary(index, &location),
            "docs" => ingest_docs(index, &location),
            _ => continue,
        };
        match outcome {
            Ok(summary) => {
                let mut result = Map::new();
                result.insert("source".into(), json!(source.id));
                result.insert("status".into(), json!("read"));
                for (k, v) in summary {
                    if v.is_number() || v.is_string() {
                        result.insert(k, v);
                    }
                }
                results.push(result);
            }
            Err(e) => {
                index.add_gap(&source.id, "source", "refresh", &clip200(&e.0))?;
                index.commit()?;
                let mut result = Map::new();
                result.insert("source".into(), json!(source.id));
                result.insert("status".into(), json!("kept (could not read it again)"));
                result.insert("reason".into(), json!(clip200(&e.0)));
                results.push(result);
            }
        }
    }
    rescan_references(index)?;
    Ok(results)
}

// ----------------------------------------------------------------------------- git and CODEOWNERS

fn git(root: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_ASKPASS", "")
        .env("SSH_ASKPASS", "")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn is_git(root: &Path) -> bool {
    git(root)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "true")
        .unwrap_or(false)
}

fn git_top(root: &Path) -> Option<PathBuf> {
    let output = git(root)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (output.status.success() && !text.is_empty()).then(|| PathBuf::from(text))
}

/// `{path: (date, short commit, author name)}`.
pub type LastChanged = BTreeMap<String, (String, String, String)>;

/// `{path: (date, short commit, author name)}` of the last commit that changed each file, and a
/// problem when git could not tell.
///
/// One `git log --name-only` walk from the newest commit, stopped as soon as every file is found;
/// paths are relative to `root`. Only the author's name is read, never an e-mail address. Local
/// only: git is never asked to fetch.
pub fn git_last_changed(root: &Path, paths: &[String]) -> (LastChanged, Option<String>) {
    if !is_git(root) {
        return (
            BTreeMap::new(),
            Some("the folder is not in a git repository (or git is not installed), so when each file last changed is unknown".into()),
        );
    }
    let wanted: HashMap<String, &String> = paths.iter().map(|p| (p.to_lowercase(), p)).collect();
    let mut found: BTreeMap<String, (String, String, String)> = BTreeMap::new();
    let child = git(root)
        .args([
            "-c",
            "core.quotepath=off",
            "log",
            "--no-renames",
            "--relative",
            "--format=%x1e%h%x1f%cI%x1f%an",
            "--name-only",
            "--",
            ".",
        ])
        .stdout(Stdio::piped())
        .spawn();
    let Ok(mut child) = child else {
        return (
            BTreeMap::new(),
            Some("git was not found on PATH, so when each file last changed is unknown".into()),
        );
    };
    let mut current: Option<(String, String, String)> = None;
    if let Some(stdout) = child.stdout.take() {
        for line in BufReader::new(stdout).split(b'\n') {
            let Ok(line) = line else {
                break;
            };
            let line = String::from_utf8_lossy(&line)
                .trim_end_matches(['\r', '\n'])
                .to_string();
            if let Some(header) = line.strip_prefix('\u{1e}') {
                let mut fields = header.split('\u{1f}').map(str::to_string);
                let commit = fields.next().unwrap_or_default();
                let date = fields.next().unwrap_or_default();
                let author = fields.next().unwrap_or_default();
                current = Some((date, commit, author));
                continue;
            }
            let Some(commit) = &current else {
                continue;
            };
            if line.is_empty() {
                continue;
            }
            if let Some(path) = wanted.get(&line.to_lowercase()) {
                if !found.contains_key(*path) {
                    found.insert((*path).clone(), commit.clone());
                    if found.len() == wanted.len() {
                        break;
                    }
                }
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    (found, None)
}

/// One CODEOWNERS rule: its line number, its pattern and its owners.
pub type CodeownersEntry = (usize, Regex, Vec<String>);

/// The CODEOWNERS file that governs `root` (searched in the project folder, then the repository's
/// top), parsed: its place, its base folder, and its rules.
pub fn read_codeowners(root: &Path) -> Option<(String, PathBuf, Vec<CodeownersEntry>)> {
    let mut bases = vec![root.to_path_buf()];
    if let Some(top) = git_top(root) {
        if crate::fsutil::path_key(&top) != crate::fsutil::path_key(root) {
            bases.push(top);
        }
    }
    for base in bases {
        for place in CODEOWNERS_PLACES {
            let file = base.join(place);
            if !file.is_file() {
                continue;
            }
            let text =
                String::from_utf8_lossy(&kumosql_core::fs_paths::read(&file).ok()?).into_owned();
            let mut entries = Vec::new();
            for (number, line) in text.lines().enumerate() {
                let text = line.split('#').next().unwrap_or("").trim();
                if text.is_empty() || text.starts_with('[') {
                    continue;
                }
                let mut words = text.split_whitespace();
                let pattern = words.next().unwrap_or("");
                let owners: Vec<String> = words.map(str::to_string).collect();
                if owners.is_empty() {
                    continue;
                }
                if let Some(regex) = codeowners_pattern(pattern) {
                    entries.push((number + 1, regex, owners));
                }
            }
            return Some((place.to_string(), base, entries));
        }
    }
    None
}

fn codeowners_pattern(pattern: &str) -> Option<Regex> {
    let anchored = pattern.starts_with('/') || pattern.trim_end_matches('/').contains('/');
    let body = pattern.trim_matches('/');
    let directory = pattern.ends_with('/');
    let mut regex = String::new();
    let chars: Vec<char> = body.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i..].starts_with(&['*', '*', '/']) {
            regex.push_str("(?:.*/)?");
            i += 3;
        } else if chars[i..].starts_with(&['*', '*']) {
            regex.push_str(".*");
            i += 2;
        } else if chars[i] == '*' {
            regex.push_str("[^/]*");
            i += 1;
        } else if chars[i] == '?' {
            regex.push_str("[^/]");
            i += 1;
        } else {
            regex.push_str(&regex::escape(&chars[i].to_string()));
            i += 1;
        }
    }
    let prefix = if anchored { "^" } else { "^(?:.*/)?" };
    let suffix = if directory { "/.*$" } else { "(?:/.*)?$" };
    Regex::new(&format!("{prefix}{regex}{suffix}")).ok()
}

/// The owners of `path` (relative to the CODEOWNERS base): the last matching line wins, as on
/// GitHub and GitLab.
pub fn codeowners_match(entries: &[CodeownersEntry], path: &str) -> Option<(usize, Vec<String>)> {
    let mut found = None;
    for (number, pattern, owners) in entries {
        if pattern.is_match(path) {
            found = Some((*number, owners.clone()));
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::answer::{render, DEFAULT_BYTES};
    use crate::asset_index::references::FileSeen;
    use crate::asset_index::Asker;

    #[test]
    fn rescan_records_unreadable_and_too_large_overflow_and_keeps_source_gaps_first() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        for (name, text) in [
            (
                "workflow_settings.yaml",
                "defaultProject: acme-core\ndefaultDataset: sales\n",
            ),
            (
                "definitions/stg_orders.sqlx",
                "config { type: \"table\" }\nSELECT 1 AS order_id\n",
            ),
        ] {
            let path = project.join(name);
            kumosql_core::fs_paths::create_dir_all(path.parent().unwrap()).unwrap();
            kumosql_core::fs_paths::write(path, text).unwrap();
        }
        let mut index = AssetIndex::open(dir.path().join("index.json"), None).unwrap();
        ingest_dataform(&mut index, &project, None, false, &[]).unwrap();

        let fake = Walk {
            files: vec![FileSeen {
                path: "definitions/stg_orders.sqlx".into(),
                size: 10,
                sha256: "abc".into(),
                kind: "sqlx".into(),
                generated: false,
                scanned: true,
            }],
            references: Vec::new(),
            too_large: (0..25).map(|i| format!("aaa_big_{i:02}.sql")).collect(),
            unreadable: vec!["aaa_secret.sql".into()],
            truncated: true,
        };
        rescan_references_with(&mut index, |_, _, _, _| fake.clone()).unwrap();

        let gaps: BTreeMap<(String, String), String> = index
            .gaps(&[])
            .into_iter()
            .map(|g| ((g.scope.clone(), g.what.clone()), g.reason.clone()))
            .collect();
        let gap = |scope: &str| gaps[&(scope.to_string(), "references".to_string())].clone();
        assert_eq!(gap("file:aaa_secret.sql"), "could not be read, not scanned");
        assert!(gap("source:too_large").contains("5 more file(s) larger than 2 MB"));
        assert!(gap("source").contains("more files or bytes"));
        assert!(gaps.contains_key(&("file:aaa_big_19.sql".into(), "references".into())));
        assert!(!gaps.contains_key(&("file:aaa_big_20.sql".into(), "references".into())));

        let answer = Asker::new(&index, "redact", None)
            .references("stg_orders", None, true, false, 0)
            .unwrap_or_else(|e| panic!("refused: {}", e.message));
        let out = render(&answer, DEFAULT_BYTES);
        let whats: Vec<&str> = out["unknown"]
            .as_array()
            .unwrap()
            .iter()
            .map(|u| u["what"].as_str().unwrap())
            .collect();
        assert_eq!(whats[0], "references in source", "{whats:?}");
        assert_eq!(whats[1], "references in source:too_large", "{whats:?}");
        assert!(whats.contains(&"more reference gaps"), "{whats:?}");
    }
}
