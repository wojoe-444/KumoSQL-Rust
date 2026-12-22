//! An in-memory Dataform project kept open across edits: [`ProjectSession`].
//!
//! An editor holds named SQL and SQLX documents (the inputs of [`Pipeline::from_sql`]) and an
//! optional source schema, changes them one at a time, and asks for the graph, diagnostics, column
//! lineage, column impact and affected models after each change. The session never reads or writes
//! files, starts no process and opens no connection: documents live in memory owned by the
//! session, and every result is computed on the caller's machine.
//!
//! # Incremental analysis
//!
//! Edits only record the new input and bump the revision. The next question rebuilds the
//! [`ProjectSnapshot`]:
//!
//! 1. the documents are loaded again (templates, SQLX configs, `${ref()}`, duplicate and DDL
//!    handling are cheap and project-wide, so they always run in full);
//! 2. the models are split into **independent parts**: two models share a part when either one
//!    names a table whose last name part the other one has or mentions (directly, through a
//!    wildcard such as `events_*`, or by sharing a declared source). Name resolution, ambiguity,
//!    declared columns and script writes only ever connect models inside one part, so each part
//!    can be analysed on its own;
//! 3. each part has a fingerprint of its models and of the project-wide context (sources, schema,
//!    defaults, variables, column documentation, limits). A part whose fingerprint was analysed
//!    by the previous build is **reused**; every other part is analysed again;
//! 4. the parts' analyses are merged into the snapshot's [`Pipeline`], which answers every question
//!    as a clean rebuild of the same inputs would.
//!
//! The reuse unit is a part, not a model: an edit re-analyses the edited model, its dependents,
//! and whatever else shares its part (its upstream models too), while unrelated parts are reused.
//! A **full rebuild** analyses every model and is reported with its reason ([`RebuildReason`]):
//! the first build, a change of the project-wide context (for example a schema change), a
//! project with stored procedures, table functions or persistent SQL functions (they are resolved
//! across the whole project, so the project is one part), or a session created with incremental
//! reuse turned off.
//!
//! Analysis diagnostics of a snapshot are sorted by model, code and message, because parts are
//! analysed separately; their content is the same as a clean rebuild's. A part whose column
//! tracing hit a time limit ([`LineageLimits`]) is never cached, and the time budget applies per
//! part: with tracing limits configured, a slow project can trace more columns here than in one
//! clean run.
//!
//! # Results are never stale
//!
//! [`ProjectSession::snapshot`] takes `&mut self` and returns a borrowed snapshot. The borrow
//! checker stops a caller from editing while holding it, so every answer belongs to the current
//! revision. Invalid input (an unparseable model, a broken SQLX config, a duplicate table, a cycle)
//! becomes a diagnostic of the new snapshot rather than leaving the previous result in place.
//!
//! # Memory, limits and invalidation
//!
//! * The session owns a copy of every document, the source schema, the current snapshot, and one
//!   cached analysis per part of the current snapshot. Analyses of parts that no longer exist are
//!   dropped at the next build, so the cache never outgrows the current project.
//! * [`SessionLimits`] caps the number of documents, the size of one document and the total size.
//!   An edit that would exceed a limit is refused and leaves the session unchanged.
//! * [`ProjectSession::clear_cache`] drops every cached analysis (the next build is a full one).
//!   Dropping the session frees everything.
//!
//! # Identities
//!
//! A [`DocumentId`] is assigned when a document is added and kept by every update; it is never
//! reused after the document is removed. A [`NodeId`] names a model or source in the graph and is
//! kept for as long as a table with that key exists in consecutive snapshots; a key that
//! disappears and comes back gets a new id.
//!
//! # Privacy
//!
//! Session errors name documents and limits, never document text. Analysis diagnostics are the
//! ones [`Pipeline::all_diagnostics`] gives (they describe what could not be read and may name
//! tables and columns).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::sync::Arc;

use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::analysis::Analysis;
use crate::impact::{assess_change, ChangeImpact, ChangeKind};
use crate::lineage::LineageLimits;
use crate::loader::LoadOptions;
use crate::pipeline::{split_reference, Pipeline};
use crate::schema_file::SchemaFile;
use crate::types::{ColumnLineage, ColumnRef, ColumnTrace, PipelineDiagnostic, SourceSchema};

/// A document's identity inside one session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DocumentId(pub u64);

/// A graph node's (model or source) identity inside one session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct NodeId(pub u64);

impl fmt::Display for DocumentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "doc#{}", self.0)
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "node#{}", self.0)
    }
}

/// Size limits of a session. An edit that would exceed one is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLimits {
    /// Most documents held at once.
    pub max_documents: usize,
    /// Largest document, in bytes.
    pub max_document_bytes: usize,
    /// Largest total of all documents, in bytes.
    pub max_total_bytes: usize,
}

impl Default for SessionLimits {
    fn default() -> Self {
        SessionLimits {
            max_documents: 10_000,
            max_document_bytes: 4 * 1024 * 1024,
            max_total_bytes: 256 * 1024 * 1024,
        }
    }
}

/// Options of [`ProjectSession::with_options`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SessionOptions {
    pub limits: SessionLimits,
    /// Column tracing limits (default: [`LineageLimits::from_env`], as [`Pipeline::from_sql`]).
    pub lineage_limits: Option<LineageLimits>,
    /// Reuse analyses of unchanged parts (default `true`). `false` analyses the whole project at
    /// every build, as a clean rebuild does.
    pub incremental: bool,
}

impl Default for SessionOptions {
    fn default() -> Self {
        SessionOptions {
            limits: SessionLimits::default(),
            lineage_limits: None,
            incremental: true,
        }
    }
}

/// Why an edit or question was refused. Messages never contain document text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SessionError {
    #[error("a document named {0:?} already exists")]
    DocumentExists(String),
    #[error("no document named {0:?}")]
    UnknownDocument(String),
    #[error("a document name must be a non-empty table key without control characters")]
    InvalidName,
    #[error("{limit} limit exceeded: {actual} > {max}")]
    LimitExceeded {
        limit: &'static str,
        max: usize,
        actual: usize,
    },
    #[error("the schema could not be read: {0}")]
    Schema(String),
    #[error("no table {0:?} in the project")]
    UnknownTable(String),
    #[error("impact could not be assessed: {0}")]
    Impact(String),
}

/// What a document is, as the loader read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentInfo {
    pub id: DocumentId,
    pub name: String,
    /// Bumped by every update of this document.
    pub version: u64,
    pub bytes: usize,
}

/// Why a build analysed every model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RebuildReason {
    /// Nothing was cached: the first build, or the first after [`ProjectSession::clear_cache`].
    NoCache,
    /// The session was created with `incremental: false`.
    IncrementalDisabled,
    /// A model defines or calls a stored procedure or table function, or defines a persistent
    /// scalar function (`CREATE FUNCTION ds.f`); those are resolved across the whole project, so
    /// the project cannot be split.
    ProceduresOrTableFunctions,
    /// Something every part depends on changed: the source schema, declared sources, project
    /// defaults, variables, column documentation or tracing limits.
    SharedContextChanged,
}

impl fmt::Display for RebuildReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            RebuildReason::NoCache => "no cached analysis",
            RebuildReason::IncrementalDisabled => "incremental reuse is turned off",
            RebuildReason::ProceduresOrTableFunctions => {
                "the project defines or calls stored procedures, table functions or persistent SQL functions"
            }
            RebuildReason::SharedContextChanged => {
                "the schema, sources, defaults or other project-wide input changed"
            }
        })
    }
}

/// How a build went.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum BuildMode {
    /// Some parts were reused.
    Incremental,
    /// Every model was analysed, for this reason.
    Full { reason: RebuildReason },
}

/// What one build analysed and reused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildReport {
    /// The session revision the build belongs to.
    pub revision: u64,
    pub mode: BuildMode,
    /// Independent parts of the project.
    pub parts: usize,
    pub parts_analysed: usize,
    pub parts_reused: usize,
    /// Models analysed by this build.
    pub analysed_models: Vec<String>,
    /// Models whose analysis was reused.
    pub reused_models: Vec<String>,
    /// Parts not cached because column tracing hit a time limit.
    pub parts_not_cached: usize,
}

/// Counters over the life of a session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStats {
    pub builds: u64,
    pub full_rebuilds: u64,
    pub parts_analysed: u64,
    pub parts_reused: u64,
    pub models_analysed: u64,
    pub models_reused: u64,
}

/// What a graph node is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    Model,
    Source,
}

/// One node of [`ProjectSnapshot::graph`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionNode {
    pub id: NodeId,
    pub key: String,
    pub kind: NodeKind,
    /// The document that defines the model (or the source's DDL), when there is one.
    pub document: Option<DocumentId>,
    /// On a dependency cycle.
    pub cyclic: bool,
}

/// The table graph of a snapshot: nodes by key, and `parent -> child` edges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGraph {
    pub nodes: Vec<SessionNode>,
    pub edges: Vec<(NodeId, NodeId)>,
    /// Models in dependency order (cycles last).
    pub order: Vec<NodeId>,
}

/// A model downstream of a table (see [`ProjectSnapshot::affected_models`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AffectedNode {
    pub id: NodeId,
    pub key: String,
    /// 1 for direct readers.
    pub distance: usize,
}

/// The project as of one revision. Every question asked of it answers for that revision.
#[derive(Debug, Clone)]
pub struct ProjectSnapshot {
    revision: u64,
    pipeline: Pipeline,
    node_ids: BTreeMap<String, NodeId>,
    documents: BTreeMap<String, DocumentId>,
    report: BuildReport,
}

impl ProjectSnapshot {
    /// The session revision this snapshot answers for.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The loaded and analysed pipeline, for every other [`Pipeline`] question.
    pub fn pipeline(&self) -> &Pipeline {
        &self.pipeline
    }

    /// What the build of this snapshot analysed and reused.
    pub fn build_report(&self) -> &BuildReport {
        &self.report
    }

    /// The stable id of a model or source key.
    pub fn node_id(&self, key: &str) -> Option<NodeId> {
        self.node_ids.get(key).copied()
    }

    /// The key a node id names in this snapshot.
    pub fn node_key(&self, id: NodeId) -> Option<&str> {
        self.node_ids
            .iter()
            .find(|(_, v)| **v == id)
            .map(|(k, _)| k.as_str())
    }

    /// The document that defined a model.
    pub fn document_of(&self, model: &str) -> Option<DocumentId> {
        self.documents.get(model).copied()
    }

    /// The model or source a table reference names (see [`Pipeline::resolve`]).
    pub fn resolve(&self, reference: &str) -> Option<String> {
        self.pipeline.resolve(reference)
    }

    /// Models and sources with stable ids, dependency edges and order.
    pub fn graph(&self) -> SessionGraph {
        let cyclic: BTreeSet<String> = self.pipeline.cyclic_models().into_iter().collect();
        let nodes = self
            .node_ids
            .iter()
            .map(|(key, id)| SessionNode {
                id: *id,
                key: key.clone(),
                kind: if self.pipeline.models.contains_key(key) {
                    NodeKind::Model
                } else {
                    NodeKind::Source
                },
                document: self.documents.get(key).copied(),
                cyclic: cyclic.contains(key),
            })
            .collect();
        let mut edges = Vec::new();
        for (child, parents) in self.pipeline.upstream() {
            for parent in parents {
                if let (Some(p), Some(c)) = (self.node_ids.get(parent), self.node_ids.get(child)) {
                    edges.push((*p, *c));
                }
            }
        }
        edges.sort();
        let order = self
            .pipeline
            .topological_order()
            .iter()
            .filter_map(|k| self.node_ids.get(k).copied())
            .collect();
        SessionGraph {
            nodes,
            edges,
            order,
        }
    }

    /// Loader and analysis diagnostics.
    pub fn diagnostics(&self) -> Vec<PipelineDiagnostic> {
        self.pipeline.all_diagnostics()
    }

    /// A model's output columns.
    pub fn output_columns(&self, model: &str) -> Vec<String> {
        self.pipeline.output_columns(model)
    }

    /// How one column is computed: its lineage record.
    pub fn column_lineage(&self, column: &ColumnRef) -> Option<&ColumnLineage> {
        self.pipeline.explain_lineage().get(column)
    }

    /// A column traced to the columns it comes from (see [`Pipeline::trace_column`]).
    pub fn trace_column(&self, column: &ColumnRef) -> ColumnTrace {
        self.pipeline.trace_column(column)
    }

    /// A column traced like [`Self::trace_column`], stopping at the caller's roots and saying how
    /// every end ends (see [`Pipeline::trace_column_with`]).
    pub fn trace_column_with(
        &self,
        column: &ColumnRef,
        options: &crate::lineage_status::TraceOptions,
    ) -> ColumnTrace {
        self.pipeline.trace_column_with(column, options)
    }

    /// Every column computed from this one, downstream.
    pub fn column_impact(&self, column: &ColumnRef) -> BTreeSet<ColumnRef> {
        self.pipeline.downstream_columns(column)
    }

    /// The blast radius of a change to a table or column (see [`assess_change`]).
    pub fn impact(
        &self,
        kind: ChangeKind,
        table: &str,
        column: Option<&str>,
    ) -> Result<ChangeImpact, SessionError> {
        assess_change(&self.pipeline, kind, table, column, &[])
            .map_err(|e| SessionError::Impact(e.to_string()))
    }

    /// Models that read a table directly or through other models, nearest first.
    pub fn affected_models(&self, table: &str) -> Result<Vec<AffectedNode>, SessionError> {
        let start = self
            .pipeline
            .resolve(table)
            .ok_or_else(|| SessionError::UnknownTable(table.to_string()))?;
        let downstream = self.pipeline.downstream();
        let mut distance: BTreeMap<String, usize> = BTreeMap::new();
        let mut queue = std::collections::VecDeque::from([(start.clone(), 0usize)]);
        while let Some((key, d)) = queue.pop_front() {
            for child in downstream.get(&key).into_iter().flatten() {
                if *child != start && !distance.contains_key(child) {
                    distance.insert(child.clone(), d + 1);
                    queue.push_back((child.clone(), d + 1));
                }
            }
        }
        let mut out: Vec<AffectedNode> = distance
            .into_iter()
            .filter_map(|(key, distance)| {
                Some(AffectedNode {
                    id: *self.node_ids.get(&key)?,
                    key,
                    distance,
                })
            })
            .collect();
        out.sort_by(|a, b| (a.distance, &a.key).cmp(&(b.distance, &b.key)));
        Ok(out)
    }
}

#[derive(Debug, Clone)]
struct Document {
    id: DocumentId,
    text: String,
    version: u64,
}

#[derive(Debug, Clone)]
struct CachedPart {
    analysis: Arc<Analysis>,
}

/// An in-memory Dataform project kept open across edits (see the [module docs](self)).
///
/// ```
/// use kumosql_pipeline::session::ProjectSession;
///
/// let mut session = ProjectSession::new();
/// session.add("raw.orders", "CREATE TABLE raw.orders (id INT64, amount NUMERIC)").unwrap();
/// session.add("stg.orders", "SELECT id, amount FROM raw.orders").unwrap();
/// session.add("totals", r#"SELECT SUM(amount) AS total FROM ${ref("stg", "orders")}"#).unwrap();
///
/// let snapshot = session.snapshot();
/// assert!(snapshot.pipeline().upstream()["totals"].contains("stg.orders"));
///
/// session.update("totals", "SELECT COUNT(*) AS n FROM stg.orders").unwrap();
/// assert_eq!(session.snapshot().output_columns("totals"), vec!["n"]);
/// ```
#[derive(Debug, Clone, Default)]
pub struct ProjectSession {
    options: SessionOptions,
    documents: IndexMap<String, Document>,
    total_bytes: usize,
    schema: Option<SourceSchema>,
    revision: u64,
    next_document_id: u64,
    next_node_id: u64,
    cache: HashMap<[u8; 32], CachedPart>,
    last_context: Option<[u8; 32]>,
    snapshot: Option<ProjectSnapshot>,
    stats: SessionStats,
}

impl ProjectSession {
    /// An empty session with default options.
    pub fn new() -> Self {
        Self::with_options(SessionOptions::default())
    }

    /// An empty session.
    pub fn with_options(options: SessionOptions) -> Self {
        ProjectSession {
            options,
            ..ProjectSession::default()
        }
    }

    pub fn options(&self) -> &SessionOptions {
        &self.options
    }

    /// Bumped by every change of input.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Counters over the life of the session.
    pub fn stats(&self) -> SessionStats {
        self.stats
    }

    /// The documents, in the order they were added.
    pub fn documents(&self) -> Vec<DocumentInfo> {
        self.documents
            .iter()
            .map(|(name, doc)| DocumentInfo {
                id: doc.id,
                name: name.clone(),
                version: doc.version,
                bytes: doc.text.len(),
            })
            .collect()
    }

    /// A document's id.
    pub fn document_id(&self, name: &str) -> Option<DocumentId> {
        self.documents.get(name).map(|d| d.id)
    }

    /// A document's text.
    pub fn document_text(&self, name: &str) -> Option<&str> {
        self.documents.get(name).map(|d| d.text.as_str())
    }

    /// Add a named SQL or SQLX document (named as in [`Pipeline::from_sql`]: a table key such as
    /// `t`, `d.t` or `p.d.t`; a SQLX config may name the table differently).
    pub fn add(
        &mut self,
        name: impl Into<String>,
        text: impl Into<String>,
    ) -> Result<DocumentId, SessionError> {
        let name = name.into();
        let text = text.into();
        check_name(&name)?;
        if self.documents.contains_key(&name) {
            return Err(SessionError::DocumentExists(name));
        }
        let limits = self.options.limits;
        check_limit(
            "document count",
            limits.max_documents,
            self.documents.len() + 1,
        )?;
        check_limit("document size", limits.max_document_bytes, text.len())?;
        check_limit(
            "total size",
            limits.max_total_bytes,
            self.total_bytes + text.len(),
        )?;
        let id = DocumentId(self.next_document_id);
        self.next_document_id += 1;
        self.total_bytes += text.len();
        self.documents.insert(
            name,
            Document {
                id,
                text,
                version: 1,
            },
        );
        self.touch();
        Ok(id)
    }

    /// Replace a document's text. The document keeps its id and position. Replacing a text with
    /// the same text changes nothing.
    pub fn update(
        &mut self,
        name: &str,
        text: impl Into<String>,
    ) -> Result<DocumentId, SessionError> {
        let text = text.into();
        let limits = self.options.limits;
        let Some(doc) = self.documents.get(name) else {
            return Err(SessionError::UnknownDocument(name.to_string()));
        };
        if doc.text == text {
            return Ok(doc.id);
        }
        check_limit("document size", limits.max_document_bytes, text.len())?;
        let total = self.total_bytes - doc.text.len() + text.len();
        check_limit("total size", limits.max_total_bytes, total)?;
        self.total_bytes = total;
        let doc = self.documents.get_mut(name).expect("checked above");
        doc.text = text;
        doc.version += 1;
        let id = doc.id;
        self.touch();
        Ok(id)
    }

    /// Add the document, or replace its text when it exists.
    pub fn upsert(
        &mut self,
        name: impl Into<String>,
        text: impl Into<String>,
    ) -> Result<DocumentId, SessionError> {
        let name = name.into();
        if self.documents.contains_key(&name) {
            self.update(&name, text)
        } else {
            self.add(name, text)
        }
    }

    /// Remove a document. Its id is not reused.
    pub fn remove(&mut self, name: &str) -> Result<DocumentId, SessionError> {
        let doc = self
            .documents
            .shift_remove(name)
            .ok_or_else(|| SessionError::UnknownDocument(name.to_string()))?;
        self.total_bytes -= doc.text.len();
        self.touch();
        Ok(doc.id)
    }

    /// Set the declared columns of tables the project reads (as [`LoadOptions::source_schema`]:
    /// a table here replaces the columns DDL documents give it). `None` clears it.
    pub fn set_schema(&mut self, schema: Option<SourceSchema>) {
        if self.schema != schema {
            self.schema = schema;
            self.touch();
        }
    }

    /// [`Self::set_schema`] from a [`SchemaFile`].
    pub fn set_schema_file(&mut self, schema: &SchemaFile) {
        self.set_schema(Some(schema.to_source_schema()));
    }

    /// [`Self::set_schema`] from `CREATE TABLE` DDL.
    pub fn set_schema_ddl(&mut self, ddl: &str) -> Result<(), SessionError> {
        check_limit(
            "document size",
            self.options.limits.max_document_bytes,
            ddl.len(),
        )?;
        let parsed = crate::schema_file::parse_ddl_schema(ddl)
            .map_err(|e| SessionError::Schema(e.to_string()))?;
        self.set_schema(Some(parsed.schema.to_source_schema()));
        Ok(())
    }

    /// The source schema set on the session.
    pub fn schema(&self) -> Option<&SourceSchema> {
        self.schema.as_ref()
    }

    /// Drop every cached analysis. The next build analyses every model.
    pub fn clear_cache(&mut self) {
        self.cache.clear();
        self.last_context = None;
        self.snapshot = None;
    }

    /// The current snapshot, built first if an edit happened since the last one.
    pub fn snapshot(&mut self) -> &ProjectSnapshot {
        if self
            .snapshot
            .as_ref()
            .is_none_or(|s| s.revision != self.revision)
        {
            let snapshot = self.build();
            self.snapshot = Some(snapshot);
        }
        self.snapshot.as_ref().expect("built above")
    }

    /// A pipeline of the current inputs built from scratch, sharing nothing with the session's
    /// cache: the reference an incremental snapshot must agree with. Its analysis runs on first use.
    pub fn clean_pipeline(&self) -> Pipeline {
        self.load().0
    }

    fn touch(&mut self) {
        self.revision += 1;
    }

    fn load(&self) -> (Pipeline, BTreeMap<String, usize>) {
        let inputs: Vec<(&str, &str)> = self
            .documents
            .iter()
            .map(|(name, doc)| (name.as_str(), doc.text.as_str()))
            .collect();
        let options = LoadOptions {
            source_schema: self.schema.clone(),
            compiled_targets: None,
            limits: self.options.lineage_limits,
            warehouse_schema: None,
            compiled_graph: None,
            generated_marker: None,
            generated_header_lines: None,
            cache: None,
        };
        crate::loader::load_named_sql_with(&inputs, &options)
    }

    fn build(&mut self) -> ProjectSnapshot {
        let (mut pipeline, origins) = self.load();
        let names: Vec<&String> = self.documents.keys().collect();
        let mut documents: BTreeMap<String, DocumentId> = BTreeMap::new();
        for (key, index) in &origins {
            if let Some(doc) = names.get(*index).and_then(|n| self.documents.get(*n)) {
                documents.insert(key.clone(), doc.id);
            }
        }

        // Everything but the models: the shared context every part is analysed against.
        let models = std::mem::take(&mut pipeline.models);
        let loader_diagnostics = std::mem::take(&mut pipeline.diagnostics);
        let context = fingerprint(&[&serde_json::to_vec(&pipeline).unwrap_or_default()]);
        let base = pipeline.clone();
        pipeline.models = models;
        pipeline.diagnostics = loader_diagnostics;

        let (parts, forced) = if self.options.incremental {
            partition(&pipeline)
        } else {
            (
                vec![pipeline.models.keys().cloned().collect()],
                Some(RebuildReason::IncrementalDisabled),
            )
        };

        let mut new_cache: HashMap<[u8; 32], CachedPart> = HashMap::new();
        let mut analyses: Vec<Arc<Analysis>> = Vec::new();
        let mut report = BuildReport {
            revision: self.revision,
            mode: BuildMode::Incremental,
            parts: parts.len(),
            parts_analysed: 0,
            parts_reused: 0,
            analysed_models: Vec::new(),
            reused_models: Vec::new(),
            parts_not_cached: 0,
        };
        for part in parts {
            let mut chunks: Vec<Vec<u8>> = vec![context.to_vec()];
            for key in &part {
                chunks.push(key.as_bytes().to_vec());
                chunks.push(serde_json::to_vec(&pipeline.models[key]).unwrap_or_default());
            }
            let refs: Vec<&[u8]> = chunks.iter().map(Vec::as_slice).collect();
            let fp = fingerprint(&refs);
            let reusable = forced != Some(RebuildReason::IncrementalDisabled);
            if let Some(hit) = self.cache.get(&fp).filter(|_| reusable) {
                report.parts_reused += 1;
                report.reused_models.extend(part.iter().cloned());
                analyses.push(hit.analysis.clone());
                new_cache.insert(fp, hit.clone());
                continue;
            }
            let mut sub = base.clone();
            sub.models = part
                .iter()
                .map(|k| (k.clone(), pipeline.models[k].clone()))
                .collect();
            sub.invalidate();
            let analysis = Arc::new(crate::analysis::run(&sub));
            report.parts_analysed += 1;
            report.analysed_models.extend(part.iter().cloned());
            if !reusable {
                // Incremental reuse is off: nothing is cached.
            } else if analysis.skipped.is_empty() {
                new_cache.insert(
                    fp,
                    CachedPart {
                        analysis: analysis.clone(),
                    },
                );
            } else {
                report.parts_not_cached += 1;
            }
            analyses.push(analysis);
        }
        report.analysed_models.sort();
        report.reused_models.sort();
        // A full rebuild needs a project-wide cause. Edits that happen to touch every part are
        // still incremental: each part was checked and none could be reused.
        let cause = match (forced, self.last_context) {
            (Some(reason), _) => Some(reason),
            (None, None) => Some(RebuildReason::NoCache),
            (None, Some(previous)) if previous != context => {
                Some(RebuildReason::SharedContextChanged)
            }
            _ => None,
        };
        if let Some(reason) = cause.filter(|_| report.parts_reused == 0) {
            report.mode = BuildMode::Full { reason };
        }
        if matches!(report.mode, BuildMode::Full { .. }) {
            self.stats.full_rebuilds += 1;
        }
        self.stats.builds += 1;
        self.stats.parts_analysed += report.parts_analysed as u64;
        self.stats.parts_reused += report.parts_reused as u64;
        self.stats.models_analysed += report.analysed_models.len() as u64;
        self.stats.models_reused += report.reused_models.len() as u64;
        self.cache = new_cache;
        self.last_context = Some(context);

        pipeline.invalidate();
        let merged = crate::analysis::merge(&analyses);
        let _ = pipeline.analysis.set(Arc::new(merged));

        // Stable node ids: keep the id of every key the previous snapshot had.
        let previous = self
            .snapshot
            .as_ref()
            .map(|s| &s.node_ids)
            .cloned()
            .unwrap_or_default();
        let mut keys: BTreeSet<String> = pipeline.models.keys().cloned().collect();
        keys.extend(pipeline.sources.keys().cloned());
        for (child, parents) in pipeline.upstream() {
            keys.insert(child.clone());
            keys.extend(parents.iter().cloned());
        }
        let mut node_ids = BTreeMap::new();
        for key in keys {
            let id = match previous.get(&key) {
                Some(id) => *id,
                None => {
                    let id = NodeId(self.next_node_id);
                    self.next_node_id += 1;
                    id
                }
            };
            node_ids.insert(key, id);
        }

        ProjectSnapshot {
            revision: self.revision,
            pipeline,
            node_ids,
            documents,
            report,
        }
    }
}

fn check_name(name: &str) -> Result<(), SessionError> {
    if name.trim().is_empty() || name.chars().any(char::is_control) {
        return Err(SessionError::InvalidName);
    }
    Ok(())
}

fn check_limit(limit: &'static str, max: usize, actual: usize) -> Result<(), SessionError> {
    if actual > max {
        return Err(SessionError::LimitExceeded { limit, max, actual });
    }
    Ok(())
}

fn fingerprint(chunks: &[&[u8]]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for chunk in chunks {
        hasher.update((chunk.len() as u64).to_le_bytes());
        hasher.update(chunk);
    }
    hasher.finalize().into()
}

/// Every string a model holds (SQL, scripts, configuration, dependencies), lowercased.
fn model_strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) => out.push(s.to_lowercase()),
        Value::Array(items) => items.iter().for_each(|v| model_strings(v, out)),
        Value::Object(map) => map.values().for_each(|v| model_strings(v, out)),
        _ => {}
    }
}

/// The last part of a table key, lowercased, as references must spell it.
fn last_part(key: &str) -> String {
    split_reference(key)
        .last()
        .cloned()
        .unwrap_or_default()
        .to_lowercase()
}

/// Split the models into parts no reference crosses. Two models share a part when one of them
/// mentions a table name (last part of a model, source or schema key) that the other has or
/// mentions. Returns one part of every model when the project must be analysed whole.
fn partition(pipeline: &Pipeline) -> (Vec<Vec<String>>, Option<RebuildReason>) {
    let keys: Vec<&String> = pipeline.models.keys().collect();
    if keys.is_empty() {
        return (Vec::new(), None);
    }
    let procedure_word = Regex::new(r"(?i)\bprocedure\b").expect("valid regex");
    // Table functions, and persistent scalar functions (any model's calls may resolve to them).
    let function_word = Regex::new(
        r"(?i)\btable\s+function\b|\bcreate\s+(?:or\s+replace\s+)?(?:aggregate\s+)?function\b",
    )
    .expect("valid regex");
    // A supplied definition that reads tables connects its callers to them.
    let table_word = Regex::new(r"(?i)\bfrom\b").expect("valid regex");
    let whole = pipeline.models.values().any(|m| {
        std::iter::once(&m.sql)
            .chain(m.scripts())
            .chain(m.incremental_query.iter())
            .any(|t| procedure_word.is_match(t) || function_word.is_match(t))
    }) || pipeline
        .function_definitions
        .iter()
        .any(|t| table_word.is_match(t));
    if whole {
        return (
            vec![keys.into_iter().cloned().collect()],
            Some(RebuildReason::ProceduresOrTableFunctions),
        );
    }

    // Name nodes come after the model nodes in the union-find.
    let mut names: BTreeMap<String, usize> = BTreeMap::new();
    for key in pipeline
        .models
        .keys()
        .chain(pipeline.sources.keys())
        .chain(pipeline.source_schema.keys())
        .chain(pipeline.table_types.keys())
    {
        let part = last_part(key);
        let next = keys.len() + names.len();
        names.entry(part).or_insert(next);
    }
    let word = Regex::new(r"\w+").expect("valid regex");
    let plain = Regex::new(r"^\w+$").expect("valid regex");
    let prefix_wildcard = Regex::new(r"(\w+)\*").expect("valid regex");
    // `ds.*` or `*` as the whole table name inside backticks: every table may match.
    let bare_wildcard = Regex::new(r"(?:\.|`)\*[\w*]*`").expect("valid regex");
    let irregular: Vec<(&String, usize)> = names
        .iter()
        .filter(|(n, _)| !plain.is_match(n))
        .map(|(n, i)| (n, *i))
        .collect();

    let mut uf = UnionFind::new(keys.len() + names.len());
    for (index, key) in keys.iter().enumerate() {
        let model = &pipeline.models[*key];
        if let Some(own) = names.get(&last_part(key)) {
            uf.union(index, *own);
        }
        let mut strings = Vec::new();
        model_strings(
            &serde_json::to_value(model).unwrap_or(Value::Null),
            &mut strings,
        );
        // the other job writers of the table are traced with it: what they read joins the part
        if let Some(writers) = pipeline.job_writers.get(*key) {
            for writer in &writers.writers {
                strings.push(writer.sql.clone());
                strings.extend(writer.row_scope.iter().map(|s| s.probe.clone()));
            }
        }
        for text in &strings {
            for m in word.find_iter(text) {
                if let Some(node) = names.get(m.as_str()) {
                    uf.union(index, *node);
                }
            }
            for cap in prefix_wildcard.captures_iter(text) {
                let prefix = &cap[1];
                for (name, node) in names.range(prefix.to_string()..) {
                    if !name.starts_with(prefix) {
                        break;
                    }
                    uf.union(index, *node);
                }
            }
            if bare_wildcard.is_match(text) {
                for node in names.values() {
                    uf.union(index, *node);
                }
            }
            for (name, node) in &irregular {
                if text.contains(name.as_str()) {
                    uf.union(index, *node);
                }
            }
        }
    }
    let mut groups: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for (index, key) in keys.iter().enumerate() {
        groups
            .entry(uf.find(index))
            .or_default()
            .push((*key).clone());
    }
    (groups.into_values().collect(), None)
}

struct UnionFind {
    parent: Vec<usize>,
}

impl UnionFind {
    fn new(n: usize) -> Self {
        UnionFind {
            parent: (0..n).collect(),
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            self.parent[x] = self.parent[self.parent[x]];
            x = self.parent[x];
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) {
        let (ra, rb) = (self.find(a), self.find(b));
        if ra != rb {
            self.parent[ra.max(rb)] = ra.min(rb);
        }
    }
}
