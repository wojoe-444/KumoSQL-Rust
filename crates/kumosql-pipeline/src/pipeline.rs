//! The loaded pipeline and every question asked of it.
//!
//! A [`Pipeline`] is a set of models and declared sources. The first question asked runs the
//! analysis once (see [`crate::analysis`]): every model is read in dependency order so each model
//! sees the output columns of the models it reads. From that come the dependency graph, column
//! lineage with filters, consumption (every column a model reads anywhere) and dead columns.
//!
//! Everything is offline and read-only. What the analysis cannot see (an unparseable model, a
//! `SELECT *` over a table with no known columns) is a diagnostic, and results that depend on it
//! are withheld or marked unknown rather than guessed.

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, OnceLock};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::analysis::Analysis;
use crate::lineage::LineageLimits;
use crate::lineage_filters::ModelFilters;
use crate::schema_file::{extract_ddl_constraints, SchemaFile};
use crate::types::*;

/// A declared column fact that cannot be read without running code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnreadDoc {
    pub column: String,
    pub attribute: String,
    pub reason: String,
    pub file: String,
}

/// A pipeline loaded from inline SQL, a Dataform project or a folder of SQL.
///
/// The fields are public so a pipeline can be built by hand (tests, other loaders). The analysis
/// is computed on first use and kept; call [`Pipeline::invalidate`] after changing a field.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Pipeline {
    /// Models by key (`database.schema.name` without empty parts).
    pub models: BTreeMap<String, Model>,
    /// Declared sources by key.
    pub sources: BTreeMap<String, Target>,
    /// Declared columns of tables the project reads.
    pub source_schema: SourceSchema,
    /// What the loader could not read.
    pub diagnostics: Vec<PipelineDiagnostic>,
    pub default_project: String,
    pub default_dataset: String,
    pub default_assertion_dataset: String,
    pub default_location: String,
    /// The project's `vars` that are plain strings.
    pub vars: BTreeMap<String, String>,
    /// Declared column descriptions and attributes: table key -> column -> attribute -> text.
    pub column_docs: BTreeMap<String, ColumnDocs>,
    /// Where a declared fact came from when not a `.sqlx` config: table -> column -> attribute -> label.
    pub column_doc_sources: BTreeMap<String, BTreeMap<String, BTreeMap<String, String>>>,
    /// Column facts written but not readable without running code.
    pub column_doc_unread: BTreeMap<String, Vec<UnreadDoc>>,
    /// Unique keys declarations state for sources.
    pub source_unique_keys: BTreeMap<String, Vec<Vec<String>>>,
    /// The project-relative file of each declared source, by key (a declaration of a compiled
    /// graph without `fileName` has none).
    #[serde(default)]
    pub source_paths: BTreeMap<String, String>,
    /// Time limits for column tracing.
    pub limits: LineageLimits,
    /// BigQuery table types known for tables the project reads (`VIEW`, `MATERIALIZED_VIEW`,
    /// `TABLE`, ...), by table key; a view with no model is where a trace stops as `opaque_view`
    /// (see [`crate::view_definitions`]).
    #[serde(default)]
    pub table_types: BTreeMap<String, String>,
    /// Manually supplied column lineage (table key -> records).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub manual_lineage: BTreeMap<String, Vec<ColumnLineage>>,
    /// The tables whose [`Pipeline::manual_lineage`] is not their whole column list. Their other
    /// columns stay unknown (`not_stated`) unless their SQL or the schema lists them.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub partial_lineage: BTreeSet<String>,
    /// `CREATE [TEMP] FUNCTION` SQL the caller supplied: scalar SQL functions every model's
    /// lineage may resolve calls to (see [`crate::udf_model`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub function_definitions: Vec<String>,
    /// The loaded scheduled-job writers of each table, by table key ([`crate::job_sql::with_jobs`]):
    /// every writer is traced and the table's lineage is their union (see [`crate::writers`]).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub job_writers: BTreeMap<String, crate::writers::TableWriters>,
    /// The warehouse's live columns, from an `INFORMATION_SCHEMA.COLUMNS` export (see
    /// [`crate::warehouse_schema`]). Columns of tables no loaded model writes and the caller did
    /// not declare are looked up here, after loaded SQL and [`Self::source_schema`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warehouse_schema: Option<crate::warehouse_schema::WarehouseSchema>,
    /// Column lists `CREATE TABLE t (a INT64, ...)` statements in loaded scripts give tables (by
    /// table key, columns in order): a script's own definition of a table, which wins over
    /// [`Self::warehouse_schema`] when a `*` over the table is expanded.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub script_columns: BTreeMap<String, Vec<String>>,
    /// Keys of the actions (models and declarations) whose definition came from a compiled
    /// graph rather than raw SQLX or JavaScript (see [`Pipeline::input_resolution`]).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub compiled_keys: BTreeSet<String>,
    /// JavaScript files that define actions which could not be read without running them: what
    /// those actions read is not known.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unread_definitions: Vec<String>,
    /// Declared sources whose database, schema or name is computed, by source key (`""` when the
    /// name itself is), with why: which table a reader of one reads is not known.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unread_tables: BTreeMap<String, String>,
    /// A digest of every file a folder load read (paths and contents), else empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub input_digest: String,
    /// The same digest without the `.sqlx` and `.sql` files: what actions made by JavaScript
    /// come from, besides packages.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub support_digest: String,
    /// Some file `require`s something that is not among the files read (a package, a JSON
    /// file), so equal files do not show that a helper means the same.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reads_unlisted_files: bool,
    /// The files the generated-file marker matched, ordered by file (see
    /// [`crate::generated_files`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub generated_files: Vec<crate::generated_files::GeneratedFile>,
    /// Each definition a later file of the same table replaced, in the order they were replaced
    /// (file, key and text kept); the definition that stayed is in [`Pipeline::models`]. Not
    /// serialized: it holds the files' text.
    #[serde(skip)]
    pub replaced_definitions: Vec<Model>,
    /// The expression behind each placeholder the loader put in the SQL, by placeholder (see
    /// [`Pipeline::restore_masked`]). Unlike [`Model::masked_tokens`] it also covers operations
    /// and the incremental branch.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub masked_names: BTreeMap<String, String>,
    /// Restricts column tracing to one model's neighborhood (see [`crate::targeted`]); `None`
    /// traces every model.
    #[serde(skip)]
    pub(crate) trace_scope: Option<crate::targeted::TraceScope>,
    /// The cache of script readings and column traces the analysis uses, when the loader was
    /// given one ([`crate::loader::LoadOptions::cache`]). Never changes a result.
    #[serde(skip)]
    pub(crate) cache: Option<Arc<crate::analysis_cache::AnalysisCache>>,
    #[serde(skip)]
    pub(crate) analysis: OnceLock<Arc<Analysis>>,
    #[serde(skip)]
    pub(crate) resolver: OnceLock<Arc<TargetResolver>>,
    #[serde(skip)]
    pub(crate) cycle_report: OnceLock<Arc<crate::cycles::CycleReport>>,
    #[serde(skip)]
    pub(crate) schema_names: OnceLock<Arc<crate::schema_names::SchemaNames>>,
}

impl Clone for Pipeline {
    fn clone(&self) -> Self {
        Pipeline {
            models: self.models.clone(),
            sources: self.sources.clone(),
            source_schema: self.source_schema.clone(),
            diagnostics: self.diagnostics.clone(),
            default_project: self.default_project.clone(),
            default_dataset: self.default_dataset.clone(),
            default_assertion_dataset: self.default_assertion_dataset.clone(),
            default_location: self.default_location.clone(),
            vars: self.vars.clone(),
            column_docs: self.column_docs.clone(),
            column_doc_sources: self.column_doc_sources.clone(),
            column_doc_unread: self.column_doc_unread.clone(),
            source_unique_keys: self.source_unique_keys.clone(),
            source_paths: self.source_paths.clone(),
            limits: self.limits,
            table_types: self.table_types.clone(),
            manual_lineage: self.manual_lineage.clone(),
            partial_lineage: self.partial_lineage.clone(),
            function_definitions: self.function_definitions.clone(),
            job_writers: self.job_writers.clone(),
            warehouse_schema: self.warehouse_schema.clone(),
            script_columns: self.script_columns.clone(),
            compiled_keys: self.compiled_keys.clone(),
            unread_definitions: self.unread_definitions.clone(),
            unread_tables: self.unread_tables.clone(),
            input_digest: self.input_digest.clone(),
            support_digest: self.support_digest.clone(),
            reads_unlisted_files: self.reads_unlisted_files,
            generated_files: self.generated_files.clone(),
            replaced_definitions: self.replaced_definitions.clone(),
            masked_names: self.masked_names.clone(),
            trace_scope: self.trace_scope.clone(),
            cache: self.cache.clone(),
            analysis: self.analysis.clone(),
            resolver: self.resolver.clone(),
            cycle_report: self.cycle_report.clone(),
            schema_names: self.schema_names.clone(),
        }
    }
}

/// Why the unread columns of a table are not known (see [`Pipeline::dead_columns_checked`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeadColumnsGap {
    /// Nothing known reads the table: its readers, if any, are outside the project.
    NoReader,
    /// A model that reads it, or may read it, could not be analysed.
    UnreadReader,
    /// Its own columns are not all known.
    UnknownColumns,
    /// Its config names columns in a way that could not be read.
    UnreadConfig,
}

/// A draft query traced against the project (see [`Pipeline::trace_sql`]).
#[derive(Debug, Clone)]
pub struct DraftTrace {
    /// The parsed query. Boxed so the probe addresses stay valid while it is held.
    pub query: Box<kumosql_sql::ast::Query>,
    pub traced: crate::lineage::TracedQuery,
    pub probes: HashMap<usize, crate::lineage::Probe>,
}

impl DraftTrace {
    /// How a column reference node of [`DraftTrace::query`] resolved.
    pub fn probe(&self, expr: &kumosql_sql::ast::Expr) -> Option<&crate::lineage::Probe> {
        self.probes.get(&crate::lineage::expr_address(expr))
    }
}

/// Options of [`Pipeline::report`].
#[derive(Debug, Clone, Default)]
pub struct ReportOptions {
    /// Job-history reads that add observed edges.
    pub observed_reads: Vec<crate::graph::ObservedRead>,
    /// Reviewer verdicts for sampled accuracy (see [`crate::coverage::score_verdicts`]).
    pub verdicts: BTreeMap<String, crate::coverage::Verdict>,
    /// A release gate.
    pub thresholds: Option<crate::coverage::Thresholds>,
}

/// Input to [`Pipeline::from_sql`]. A string is a script or SQLX action, a pair names one input.
pub trait PipelineSql {
    /// Load this input without reading files.
    fn to_pipeline(&self) -> Pipeline;
}

impl PipelineSql for str {
    fn to_pipeline(&self) -> Pipeline {
        Pipeline::from_sql_with_schema(self, None)
    }
}

impl PipelineSql for String {
    fn to_pipeline(&self) -> Pipeline {
        self.as_str().to_pipeline()
    }
}

impl<T: PipelineSql + ?Sized> PipelineSql for &T {
    fn to_pipeline(&self) -> Pipeline {
        T::to_pipeline(*self)
    }
}

impl<N: AsRef<str>, S: AsRef<str>> PipelineSql for (N, S) {
    fn to_pipeline(&self) -> Pipeline {
        std::slice::from_ref(self).to_pipeline()
    }
}

impl<N: AsRef<str>, S: AsRef<str>> PipelineSql for [(N, S)] {
    fn to_pipeline(&self) -> Pipeline {
        crate::loader::load_named_sql(self)
    }
}

impl<N: AsRef<str>, S: AsRef<str>, const LEN: usize> PipelineSql for [(N, S); LEN] {
    fn to_pipeline(&self) -> Pipeline {
        self.as_slice().to_pipeline()
    }
}

impl<N: AsRef<str>, S: AsRef<str>> PipelineSql for Vec<(N, S)> {
    fn to_pipeline(&self) -> Pipeline {
        self.as_slice().to_pipeline()
    }
}

impl Pipeline {
    /// A pipeline of models and sources with no defaults.
    pub fn new(
        models: impl IntoIterator<Item = Model>,
        sources: impl IntoIterator<Item = Target>,
        source_schema: SourceSchema,
    ) -> Self {
        Self::from_parts(
            models.into_iter().map(|m| (m.key(), m)).collect(),
            sources.into_iter().map(|t| (t.key(), t)).collect(),
            source_schema,
        )
    }

    fn from_parts(
        models: BTreeMap<String, Model>,
        sources: BTreeMap<String, Target>,
        source_schema: SourceSchema,
    ) -> Self {
        let mut pipeline = Pipeline {
            models,
            sources,
            source_schema,
            limits: LineageLimits::from_env(),
            ..Pipeline::default()
        };
        crate::lineage_input::prepare_models(&mut pipeline);
        pipeline
    }

    /// Build a pipeline from `(name, sql)` pairs (`Target::from_key` + `ModelKind::Sql`) with no
    /// filenames or Dataform config required. SQLX bodies use the supplied name for `self()`.
    /// Any table in `source_schema` that is not a model is registered as a declared source.
    pub fn from_queries(
        queries: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
        source_schema: Option<SourceSchema>,
    ) -> Self {
        let models: BTreeMap<String, Model> = queries
            .into_iter()
            .map(|(name, sql)| {
                let target = Target::from_key(&name.into());
                let model = Model::new(target, ModelKind::Sql, sql);
                (model.key(), model)
            })
            .collect();
        let source_schema = source_schema.unwrap_or_default();
        let sources: BTreeMap<String, Target> = source_schema
            .keys()
            .filter(|k| !models.keys().any(|m| m.eq_ignore_ascii_case(k)))
            .map(|k| {
                let target = Target::from_key(k);
                (target.key(), target)
            })
            .collect();
        Self::from_parts(models, sources, source_schema)
    }

    /// Build a pipeline in memory from a SQL script, a SQLX action or named SQL and SQLX strings.
    ///
    /// A script keeps its DDL and view targets and names a lone query `query`.
    /// A single SQLX action also defaults to `query` unless its config sets a name.
    /// Pass one `(name, sql)` pair or an array, slice or vector of pairs. Each name is a
    /// table key (`t`, `d.t` or `p.d.t`). SQLX config fields override corresponding key parts.
    /// Pure table DDL supplies source columns under the names in the DDL.
    /// References resolve across the whole collection, regardless of input order.
    ///
    /// ```
    /// use kumosql_pipeline::Pipeline;
    /// let pipeline = Pipeline::from_sql([
    ///     ("stg.orders", "SELECT amount FROM raw.orders"),
    ///     ("totals", r#"SELECT SUM(amount) AS total FROM ${ref("orders")}"#),
    /// ]);
    /// assert!(pipeline.upstream()["totals"].contains("stg.orders"));
    /// ```
    pub fn from_sql(input: impl PipelineSql) -> Self {
        input.to_pipeline()
    }

    /// Like [`Self::from_sql`], merging an optional [`SchemaFile`] into `source_schema` and
    /// registering any missing tables as declared sources.
    ///
    /// A script's `CREATE TABLE ... AS` and `CREATE VIEW` statements become models, including
    /// those inside `BEGIN ... END` blocks. Each model keeps the `DECLARE` / `SET` statements
    /// before it and the temporary tables it reads. A `CALL` of a procedure the script defines,
    /// with simple arguments, is read as the procedure body (see [`crate::procedures`]); other
    /// statements become unnamed `query` models, so a statement that cannot be read leaves the
    /// models around it in place.
    pub fn from_sql_with_schema(sql: &str, schema: Option<&SchemaFile>) -> Self {
        Self::from_sql_with_procedures(sql, schema, &crate::procedures::ProcedureSet::new())
    }

    /// Like [`Self::from_sql_with_schema`], with stored procedures defined outside the script
    /// (procedures that live in BigQuery, supplied as their `CREATE PROCEDURE` text) that its
    /// `CALL`s are inlined from. A definition in the script itself wins.
    ///
    /// ```
    /// use kumosql_pipeline::{Pipeline, ProcedureSet};
    /// let procedures = ProcedureSet::from_sql([
    ///     "CREATE PROCEDURE ops.load(day DATE) BEGIN
    ///        CREATE OR REPLACE TABLE stg.orders AS SELECT id FROM raw.orders WHERE dt = day;
    ///      END",
    /// ]);
    /// let pipeline = Pipeline::from_sql_with_procedures(
    ///     "CALL ops.load(DATE '2024-01-01');
    ///      CREATE TABLE marts.orders AS SELECT id FROM stg.orders;",
    ///     None,
    ///     &procedures,
    /// );
    /// assert!(pipeline.upstream()["marts.orders"].contains("stg.orders"));
    /// ```
    pub fn from_sql_with_procedures(
        sql: &str,
        schema: Option<&SchemaFile>,
        procedures: &crate::procedures::ProcedureSet,
    ) -> Self {
        use crate::script_models::Entry as Read;
        if let Some(pipeline) = crate::lineage_input::standalone(sql, schema) {
            return pipeline;
        }
        enum Entry {
            Ddl(Box<kumosql_sql::ast::CreateTable>),
            Model(Box<Model>),
            Unnamed(String),
        }

        let mut entries: Vec<Entry> = Vec::new();
        let mut functions = Vec::new();
        let mut unnamed_count = 0usize;
        for read in crate::script_models::script_entries(sql, procedures) {
            match read {
                Read::Function(text) => functions.push(text),
                Read::Ddl(ct) => entries.push(Entry::Ddl(ct)),
                Read::Table(ct, sql_text) => {
                    let target = Target::from_key(&ct.name.dotted());
                    if !target.name.is_empty() {
                        let mut model = Model::new(target, ModelKind::Table, sql_text);
                        let (unique_keys, non_null) = extract_ddl_constraints(&ct);
                        model.unique_keys = unique_keys.clone();
                        model.assertion_unique_keys = unique_keys;
                        model.non_null = non_null;
                        entries.push(Entry::Model(Box::new(model)));
                    }
                }
                Read::View(materialized, name, sql_text) => {
                    let target = Target::from_key(&name);
                    if !target.name.is_empty() {
                        let kind = if materialized {
                            ModelKind::MaterializedView
                        } else {
                            ModelKind::View
                        };
                        entries.push(Entry::Model(Box::new(Model::new(target, kind, sql_text))));
                    }
                }
                Read::Unnamed(sql_text) => {
                    unnamed_count += 1;
                    entries.push(Entry::Unnamed(sql_text));
                }
            }
        }

        let mut models = BTreeMap::new();
        let mut sources: BTreeMap<String, Target> = BTreeMap::new();
        let mut source_schema = SourceSchema::new();
        let mut source_unique_keys = BTreeMap::new();
        let mut script_columns: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut unnamed_idx = 0usize;

        for entry in entries {
            match entry {
                Entry::Ddl(ct) => {
                    let target = Target::from_key(&ct.name.dotted());
                    let key = target.key();
                    if key.is_empty() {
                        continue;
                    }
                    let cols: IndexMap<String, String> = ct
                        .columns
                        .iter()
                        .map(|c| {
                            (
                                c.name.value.clone(),
                                kumosql_sql::printer::data_type_to_sql(&c.data_type),
                            )
                        })
                        .collect();
                    let (unique_keys, _) = extract_ddl_constraints(&ct);
                    sources.insert(key.clone(), target);
                    script_columns
                        .entry(key.clone())
                        .or_insert_with(|| cols.keys().cloned().collect());
                    source_schema.insert(key.clone(), cols);
                    if !unique_keys.is_empty() {
                        source_unique_keys.insert(key, unique_keys);
                    }
                }
                Entry::Model(model) => {
                    models.insert(model.key(), *model);
                }
                Entry::Unnamed(text) => {
                    unnamed_idx += 1;
                    let name = if unnamed_count == 1 {
                        "query".to_string()
                    } else {
                        format!("query_{unnamed_idx}")
                    };
                    let model = Model::new(Target::from_key(&name), ModelKind::Sql, text);
                    models.insert(model.key(), model);
                }
            }
        }
        sources.retain(|k, _| !models.keys().any(|m| m.eq_ignore_ascii_case(k)));

        let mut pipeline = Pipeline {
            models,
            sources,
            source_schema,
            source_unique_keys,
            function_definitions: functions,
            script_columns,
            limits: LineageLimits::from_env(),
            ..Pipeline::default()
        };
        if let Some(schema_file) = schema {
            pipeline.merge_source_schema(schema_file.to_source_schema());
        }
        pipeline
    }

    /// Overlay `CREATE TABLE` DDL onto this pipeline (populating `source_schema`, `sources`,
    /// `source_unique_keys`, and invalidating cached analysis).
    pub fn add_ddl(&mut self, ddl: &str) -> crate::error::Result<&mut Self> {
        let parsed = crate::schema_file::parse_ddl_schema(ddl)?;
        self.merge_source_schema(parsed.schema.to_source_schema());
        for (table, keys) in parsed.unique_keys {
            let target_key = self.resolve_existing_key(&table).unwrap_or(table);
            if let Some(model) = self.models.get_mut(&target_key) {
                for key in keys {
                    if !model.unique_keys.contains(&key) {
                        model.unique_keys.push(key.clone());
                    }
                    if !model.assertion_unique_keys.contains(&key) {
                        model.assertion_unique_keys.push(key);
                    }
                }
            } else {
                let entry = self.source_unique_keys.entry(target_key).or_default();
                for key in keys {
                    if !entry.contains(&key) {
                        entry.push(key);
                    }
                }
            }
        }
        for (table, cols) in parsed.not_null {
            if let Some(target_key) = self
                .models
                .keys()
                .find(|k| k.eq_ignore_ascii_case(&table))
                .cloned()
            {
                if let Some(model) = self.models.get_mut(&target_key) {
                    for col in cols {
                        if !model
                            .non_null
                            .iter()
                            .any(|existing| existing.eq_ignore_ascii_case(&col))
                        {
                            model.non_null.push(col);
                        }
                    }
                }
            }
        }
        self.invalidate();
        Ok(self)
    }

    /// Build a pipeline from manually supplied table edges (`downstream -> [upstream]`) and
    /// column-level lineage records without any SQL text.
    pub fn from_lineage(
        edges: impl IntoIterator<Item = (impl Into<String>, Vec<String>)>,
        column_lineage: BTreeMap<String, Vec<ColumnLineage>>,
        source_schema: Option<SourceSchema>,
    ) -> Self {
        let mut models: BTreeMap<String, Model> = BTreeMap::new();
        let mut upstream_candidates: BTreeSet<String> = BTreeSet::new();

        for (target_name, deps) in edges {
            let target_key = target_name.into();
            let mut model = Model::new(Target::from_key(&target_key), ModelKind::Table, "");
            model.dependencies = deps
                .iter()
                .map(|d| {
                    upstream_candidates.insert(d.clone());
                    Target::from_key(d)
                })
                .collect();
            models.insert(model.key(), model);
        }

        for (table, records) in &column_lineage {
            for r in records {
                for s in &r.sources {
                    if !s.table.eq_ignore_ascii_case(table) {
                        upstream_candidates.insert(s.table.clone());
                    }
                }
            }
            if !models.keys().any(|k| k.eq_ignore_ascii_case(table)) {
                let mut model = Model::new(Target::from_key(table), ModelKind::Table, "");
                let mut seen_deps: BTreeSet<String> = BTreeSet::new();
                for r in records {
                    for s in &r.sources {
                        if !s.table.eq_ignore_ascii_case(table) && seen_deps.insert(s.table.clone())
                        {
                            model.dependencies.push(Target::from_key(&s.table));
                        }
                    }
                }
                models.insert(model.key(), model);
            }
        }

        let source_schema = source_schema.unwrap_or_default();
        for key in source_schema.keys() {
            upstream_candidates.insert(key.clone());
        }

        let mut sources: BTreeMap<String, Target> = BTreeMap::new();
        for candidate in upstream_candidates {
            if !models.keys().any(|k| k.eq_ignore_ascii_case(&candidate))
                && !sources.keys().any(|k| k.eq_ignore_ascii_case(&candidate))
            {
                let target = Target::from_key(&candidate);
                sources.insert(target.key(), target);
            }
        }

        Pipeline {
            models,
            sources,
            source_schema,
            manual_lineage: column_lineage,
            limits: LineageLimits::from_env(),
            ..Pipeline::default()
        }
    }

    /// Builder helper to attach manually supplied column lineage for `table`.
    pub fn with_manual_lineage(
        mut self,
        table: impl Into<String>,
        records: Vec<ColumnLineage>,
    ) -> Self {
        self.add_manual_lineage(table, records);
        self
    }

    /// Add or replace manually supplied column lineage for `table` and invalidate cached
    /// analysis.
    ///
    /// If `table` is not yet a model in this pipeline, a stub model is registered (with
    /// dependencies inferred from `records`) so graph, resolution, impact, and schema-change
    /// queries can address it directly.
    pub fn add_manual_lineage(
        &mut self,
        table: impl Into<String>,
        records: Vec<ColumnLineage>,
    ) -> &mut Self {
        let raw_table = table.into();
        let target_key = self
            .resolve_existing_key(&raw_table)
            .unwrap_or_else(|| Target::from_key(&raw_table).key());
        if !target_key.is_empty() && !self.models.contains_key(&target_key) {
            self.sources
                .retain(|k, _| !k.eq_ignore_ascii_case(&target_key));
            let mut model = Model::new(Target::from_key(&target_key), ModelKind::Table, "");
            let mut seen_deps: BTreeSet<String> = BTreeSet::new();
            for rec in &records {
                for src in &rec.sources {
                    if !src.table.eq_ignore_ascii_case(&target_key)
                        && seen_deps.insert(src.table.to_lowercase())
                    {
                        model.dependencies.push(Target::from_key(&src.table));
                    }
                }
            }
            self.models.insert(target_key.clone(), model);
        }
        for rec in &records {
            for src in &rec.sources {
                if !src.table.is_empty() && self.resolve_existing_key(&src.table).is_none() {
                    let t = Target::from_key(&src.table);
                    if !t.key().is_empty() {
                        self.sources.insert(t.key(), t);
                    }
                }
            }
        }
        self.manual_lineage.insert(target_key, records);
        self.invalidate();
        self
    }

    /// Builder form of [`Self::add_function_definitions`].
    pub fn with_function_definitions(mut self, sql: impl Into<String>) -> Self {
        self.add_function_definitions(sql);
        self
    }

    /// Supply SQL function definitions (one or more `CREATE [TEMP] FUNCTION` or
    /// `CREATE TABLE FUNCTION` statements) that calls in any model may resolve to, for example
    /// persistent functions defined outside the project, and invalidate the cached analysis. Only
    /// the definitions are read: nothing runs. See [`crate::udf_model`].
    pub fn add_function_definitions(&mut self, sql: impl Into<String>) -> &mut Self {
        self.function_definitions.push(sql.into());
        self.invalidate();
        self
    }

    /// Builder form of [`Self::set_warehouse_schema`].
    ///
    /// ```
    /// use kumosql_pipeline::loader::parse_information_schema_columns_str;
    /// use kumosql_pipeline::{ColumnRef, Pipeline};
    /// let snapshot = parse_information_schema_columns_str(
    ///     r#"[{"table_catalog": "proj", "table_schema": "raw", "table_name": "orders",
    ///          "column_name": "amount", "ordinal_position": 1},
    ///         {"table_catalog": "proj", "table_schema": "raw", "table_name": "customers",
    ///          "column_name": "region", "ordinal_position": 1}]"#,
    ///     "columns.json",
    /// )
    /// .unwrap();
    /// let pipeline = Pipeline::from_sql(
    ///     "CREATE TABLE proj.mart.sales AS
    ///      SELECT amount, region FROM proj.raw.orders o CROSS JOIN proj.raw.customers c",
    /// )
    /// .with_warehouse_schema(snapshot);
    /// let amount = &pipeline.explain_lineage()[&ColumnRef::new("proj.mart.sales", "amount")];
    /// assert!(amount.sources.contains(&ColumnRef::new("proj.raw.orders", "amount")));
    /// ```
    pub fn with_warehouse_schema(
        mut self,
        schema: crate::warehouse_schema::WarehouseSchema,
    ) -> Self {
        self.set_warehouse_schema(Some(schema));
        self
    }

    /// Attach (or, with `None`, remove) the warehouse's live columns from an
    /// `INFORMATION_SCHEMA.COLUMNS` export, and invalidate the cached analysis. Lineage then
    /// resolves columns of tables no loaded model writes against it, expands a `*` over them, maps
    /// an `INSERT` without a column list by position, and reports a table it shows does not exist
    /// as `source_table_missing`. See [`crate::warehouse_schema`].
    pub fn set_warehouse_schema(
        &mut self,
        schema: Option<crate::warehouse_schema::WarehouseSchema>,
    ) -> &mut Self {
        self.warehouse_schema = schema;
        self.invalidate();
        self
    }

    /// Per model: each `*` its query expanded and each `INSERT` without a column list it mapped by
    /// position, with the column list used and where that list came from (loaded SQL, declared
    /// columns or the warehouse schema snapshot, with the snapshot's capture time). A snapshot
    /// shows the warehouse when it was exported, not necessarily when the job ran.
    pub fn schema_expansions(
        &self,
    ) -> &BTreeMap<String, Vec<crate::warehouse_schema::SchemaExpansion>> {
        &self.analysis().schema_expansions
    }

    /// Per model: the tables it reads that the warehouse schema snapshot shows do not exist (it
    /// covers their dataset and does not list them, and no loaded model writes them). Columns
    /// read from them are unknown with reason `source_table_missing`.
    pub fn missing_source_tables(&self) -> &BTreeMap<String, BTreeSet<String>> {
        &self.analysis().missing_tables
    }

    /// For one model, the scalar SQL functions its lineage modeled and the calls it left as
    /// written (each also an `udf_not_modeled` diagnostic). `None` when the model calls no known
    /// function.
    pub fn modeled_functions(&self, model: &str) -> Option<&kumosql_sql::udf::UdfExpansion> {
        self.analysis().udfs.get(model)
    }

    pub(crate) fn resolve_existing_key(&self, table: &str) -> Option<String> {
        if let Some(exact) = self
            .models
            .keys()
            .chain(self.sources.keys())
            .find(|k| k.eq_ignore_ascii_case(table))
        {
            return Some(exact.clone());
        }
        let parts = split_reference(table);
        if parts.is_empty() {
            return None;
        }
        let resolver = TargetResolver::new(self.models.keys().chain(self.sources.keys()).cloned());
        resolver.resolve(&parts)
    }

    pub(crate) fn merge_source_schema(&mut self, incoming: SourceSchema) {
        for (table, cols) in incoming {
            let target_key = self
                .resolve_existing_key(&table)
                .unwrap_or_else(|| table.clone());
            let is_model = self.models.contains_key(&target_key);
            if !is_model && !self.sources.contains_key(&target_key) {
                self.sources
                    .insert(target_key.clone(), Target::from_key(&target_key));
            }
            let entry = self.source_schema.entry(target_key).or_default();
            // BigQuery column names ignore case: a column already listed keeps its spelling
            // and a second spelling of it is not added.
            for (col, ty) in cols {
                if kumosql_core::names::find(entry.keys().map(String::as_str), &col).is_none() {
                    entry.insert(col, ty);
                }
            }
        }
    }

    /// How many actions (models and declarations) were resolved from a compiled graph and how
    /// many from raw SQLX, SQL or JavaScript.
    pub fn input_resolution(&self) -> InputResolution {
        let mut resolution = InputResolution::default();
        for (key, assertion) in self
            .models
            .iter()
            .map(|(k, m)| (k, m.kind == crate::types::ModelKind::Assertion))
            .chain(self.sources.keys().map(|k| (k, false)))
        {
            let (total, of_assertions) = if self.compiled_keys.contains(key) {
                (
                    &mut resolution.from_compiled_graph,
                    &mut resolution.assertions.from_compiled_graph,
                )
            } else {
                (
                    &mut resolution.from_sqlx,
                    &mut resolution.assertions.from_sqlx,
                )
            };
            *total += 1;
            if assertion {
                *of_assertions += 1;
            }
        }
        resolution
    }

    /// Forget the analysis (after changing models, sources or schema).
    pub fn invalidate(&mut self) {
        self.analysis = OnceLock::new();
        self.resolver = OnceLock::new();
        self.cycle_report = OnceLock::new();
        self.schema_names = OnceLock::new();
    }

    pub(crate) fn analysis(&self) -> &Analysis {
        self.analysis
            .get_or_init(|| Arc::new(crate::analysis::run(self)))
    }

    /// Whether the analysis has run.
    pub fn is_analysed(&self) -> bool {
        self.analysis.get().is_some()
    }

    fn resolver(&self) -> &TargetResolver {
        self.resolver.get_or_init(|| {
            Arc::new(TargetResolver::new(
                self.models.keys().chain(self.sources.keys()).cloned(),
            ))
        })
    }

    // ---------------------------------------------------------------- names

    /// The model or declared source a table reference names: the exact key, the key with the
    /// project defaults, or a unique match on trailing parts. `None` when it names none or several.
    pub fn resolve(&self, reference: &str) -> Option<String> {
        let trimmed = reference.trim();
        if trimmed.is_empty() {
            return None;
        }
        let resolver = self.resolver();
        // Fast path for clean dotted identifiers without quotes, decorators or project colons.
        if !trimmed.contains(['`', ':', '$', '@', ' ', '\t', '\n', '\r']) {
            if let Some(key) = resolver.exact(trimmed) {
                return Some(key);
            }
            if !trimmed.contains("..") && !trimmed.starts_with('.') && !trimmed.ends_with('.') {
                let dot_count = trimmed.bytes().filter(|&b| b == b'.').count();
                let with_defaults = match dot_count {
                    0 if !self.default_dataset.is_empty() => {
                        if self.default_project.is_empty() {
                            Some(format!("{}.{trimmed}", self.default_dataset))
                        } else {
                            Some(format!(
                                "{}.{}.{trimmed}",
                                self.default_project, self.default_dataset
                            ))
                        }
                    }
                    1 if !self.default_project.is_empty() => {
                        Some(format!("{}.{trimmed}", self.default_project))
                    }
                    _ => None,
                };
                if let Some(key) = with_defaults.and_then(|k| resolver.exact(&k)) {
                    return Some(key);
                }
                if dot_count == 0 {
                    return resolver.resolve(&[trimmed]);
                }
                let parts: Vec<&str> = trimmed.split('.').collect();
                return resolver.resolve(&parts);
            }
        }
        let parts = split_reference(reference);
        if parts.is_empty() {
            return None;
        }
        let full = parts.join(".");
        if let Some(key) = resolver.exact(&full) {
            return Some(key);
        }
        let with_defaults: Option<String> = match parts.len() {
            1 if !self.default_dataset.is_empty() => Some(if self.default_project.is_empty() {
                format!("{}.{}", self.default_dataset, parts[0])
            } else {
                format!(
                    "{}.{}.{}",
                    self.default_project, self.default_dataset, parts[0]
                )
            }),
            2 if !self.default_project.is_empty() => {
                Some(format!("{}.{full}", self.default_project))
            }
            _ => None,
        };
        if let Some(key) = with_defaults.and_then(|k| resolver.exact(&k)) {
            return Some(key);
        }
        resolver.resolve(&parts)
    }

    /// Exact resolution for observed (job history) references: no defaults and no suffix match,
    /// except that a key without a project matches the default project.
    pub fn resolve_observed(&self, reference: &str) -> Option<String> {
        let parts = split_reference(reference);
        if parts.is_empty() {
            return None;
        }
        let resolver = self.resolver();
        if let Some(key) = resolver.exact(&parts.join(".")) {
            return Some(key);
        }
        if parts.len() == 3 && parts[0].eq_ignore_ascii_case(&self.default_project) {
            return resolver.exact(&parts[1..].join("."));
        }
        None
    }

    /// Whether a reference matches several known tables.
    pub fn is_ambiguous(&self, reference: &str) -> bool {
        let parts = split_reference(reference);
        self.resolver().is_ambiguous(&parts)
    }

    /// Known table keys matching an unresolved ambiguous reference, sorted (empty otherwise).
    pub fn ambiguous_candidates(&self, reference: &str) -> Vec<String> {
        if self.resolve(reference).is_some() {
            return Vec::new();
        }
        let parts = split_reference(reference);
        let list = self.resolver().candidates(&parts);
        if list.len() > 1 {
            list
        } else {
            Vec::new()
        }
    }

    /// Keys of known tables a wildcard reference (`d.events_*`) matches.
    pub fn wildcard_members(&self, reference: &str) -> Vec<String> {
        let parts = split_reference(reference);
        let Some(last) = parts.last() else {
            return Vec::new();
        };
        if !last.contains('*') || parts[..parts.len() - 1].iter().any(|p| p.contains('*')) {
            return Vec::new();
        }
        let prefix = last.split('*').next().unwrap_or("").to_lowercase();
        let qualifiers: Vec<String> = parts[..parts.len() - 1]
            .iter()
            .map(|p| p.to_lowercase())
            .collect();
        let mut out: Vec<String> = self
            .models
            .keys()
            .chain(self.sources.keys())
            .filter(|key| {
                let kp: Vec<String> = key.to_lowercase().split('.').map(str::to_string).collect();
                let (kq, kn) = kp.split_at(kp.len() - 1);
                let (short, long) = if qualifiers.len() <= kq.len() {
                    (&qualifiers[..], kq)
                } else {
                    (kq, &qualifiers[..])
                };
                long.ends_with(short)
                    && kn[0].starts_with(&prefix)
                    && kumosql_core::glob_match(&last.to_lowercase(), &kn[0])
            })
            .cloned()
            .collect();
        out.sort();
        out.dedup();
        out
    }

    // ---------------------------------------------------------------- graph

    /// Each model's parents (models and sources it reads or declares).
    pub fn upstream(&self) -> &BTreeMap<String, BTreeSet<String>> {
        &self.analysis().upstream
    }

    /// Each node's readers.
    pub fn downstream(&self) -> BTreeMap<String, BTreeSet<String>> {
        let mut out: BTreeMap<String, BTreeSet<String>> = self
            .models
            .keys()
            .map(|k| (k.clone(), BTreeSet::new()))
            .collect();
        for (key, parents) in self.upstream() {
            for parent in parents {
                out.entry(parent.clone()).or_default().insert(key.clone());
            }
        }
        out
    }

    /// Models in dependency order; the members of a cycle come together, by name, after what they
    /// read (see [`Self::cyclic_models`]); models that only read a cycle follow it.
    pub fn topological_order(&self) -> &[String] {
        &self.analysis().order
    }

    /// Every dependency cycle with its edges in order, where each edge comes from (file and line)
    /// and its class; true cycles apart from benign patterns (see [`crate::cycles`]).
    pub fn cycle_report(&self) -> crate::cycles::CycleReport {
        self.cycle_report
            .get_or_init(|| {
                let a = self.analysis();
                Arc::new(crate::cycles::build(self, &a.upstream, &a.statement_reads))
            })
            .as_ref()
            .clone()
    }

    /// Models on a dependency cycle.
    pub fn cyclic_models(&self) -> Vec<String> {
        let found: BTreeSet<String> = self
            .analysis()
            .diagnostics
            .iter()
            .filter(|d| d.code == "cycle")
            .map(|d| d.model.clone())
            .collect();
        found.into_iter().collect()
    }

    /// Every table each model's statements read, including explicit reads of its own target.
    pub fn table_reads(&self) -> BTreeMap<String, BTreeSet<String>> {
        let a = self.analysis();
        let mut reads: BTreeMap<String, BTreeSet<String>> = a
            .upstream
            .iter()
            .filter(|(k, parents)| a.parsed.contains(*k) || !parents.is_empty())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (key, tables) in a.external_reads.iter().chain(a.statement_reads.iter()) {
            reads
                .entry(key.clone())
                .or_default()
                .extend(tables.iter().cloned());
        }
        reads
    }

    /// Explicit table targets of SQL statements (operations, pre/post operations, scripts).
    pub fn table_writes(&self) -> BTreeMap<String, BTreeSet<String>> {
        self.analysis().statement_writes.clone()
    }

    // ---------------------------------------------------------------- columns

    /// A model's output column names (`*` last when some are unknown).
    pub fn output_columns(&self, model: &str) -> Vec<String> {
        self.analysis()
            .outputs
            .get(model)
            .cloned()
            .unwrap_or_default()
    }

    /// Borrow a model's output column names without cloning.
    pub(crate) fn output_columns_ref(&self, model: &str) -> &[String] {
        self.analysis()
            .outputs
            .get(model)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// A model's own parsed query (its final statement, temporary tables spliced in as CTEs,
    /// `INSERT`/`MERGE` turned into the values they write). `None` when it could not be read.
    pub fn model_query(&self, model: &str) -> Option<&kumosql_sql::ast::Query> {
        self.analysis().queries.get(model)
    }

    /// Every model whose query was read, with that query (see [`Self::model_query`]).
    pub fn parsed_queries(&self) -> &BTreeMap<String, kumosql_sql::ast::Query> {
        &self.analysis().queries
    }

    /// Why a column with no lineage record is unknown (`unexpanded_star`, `unknown_column`,
    /// `unparsed_model`, `source_table_missing`), or `None` when it is a column of a source table.
    pub fn untraced_reason(&self, column: &ColumnRef) -> Option<String> {
        self.analysis().untraced_reason(column, &self.models)
    }

    /// Direct lineage: each model output column to the columns it is built from.
    pub fn column_lineage(&self) -> &BTreeMap<ColumnRef, BTreeSet<ColumnRef>> {
        &self.analysis().lineage
    }

    /// One-hop lineage of every output column, unknown ones included with their reason.
    pub fn explain_lineage(&self) -> &BTreeMap<ColumnRef, ColumnLineage> {
        &self.analysis().records
    }

    /// The filters of a model's query (`None`: could not be worked out or not traced).
    pub fn model_filters(&self, model: &str) -> Option<&ModelFilters> {
        self.analysis().filters.get(model).and_then(Option::as_ref)
    }

    /// Every column each model reads anywhere (select, filters, joins, grouping).
    pub fn consumed_columns(&self) -> &BTreeMap<String, BTreeSet<ColumnRef>> {
        &self.analysis().consumed
    }

    /// The models whose target before the project's naming settings (`datasetSuffix`,
    /// `namePrefix`, ...) matches every one of the name `parts` written.
    pub fn models_written_as<S: AsRef<str>>(&self, parts: &[S]) -> BTreeSet<String> {
        let Some(skipped) = 3usize.checked_sub(parts.len()) else {
            return BTreeSet::new();
        };
        let written = |model: &Model| {
            model.target_origin.as_ref().is_some_and(|origin| {
                let logical = &origin.logical;
                let have = [&logical.database, &logical.schema, &logical.name];
                parts
                    .iter()
                    .zip(&have[skipped..])
                    .all(|(p, h)| !h.is_empty() && p.as_ref().eq_ignore_ascii_case(h))
            })
        };
        let found = self.models.iter().filter(|(_, model)| written(model));
        found.map(|(key, _)| key.clone()).collect()
    }

    /// Trace a column back to source columns, reporting what is unknown on the way.
    ///
    /// `unknown` lists every column on the path whose inputs could not be determined (a failed or
    /// unparsed model, an unexpanded `SELECT *`, an ambiguous reference, a view whose definition is
    /// not loaded: `opaque_view`), so a result with unknowns is a lower bound. `hops` says how each
    /// model column on the way is computed and at what grain.
    ///
    /// Ends are not classified (`ends` is empty). [`Pipeline::trace_column_with`] stops at the
    /// caller's roots and classifies every end.
    pub fn trace_column(&self, column: &ColumnRef) -> ColumnTrace {
        self.trace_column_inner(column, None)
    }

    /// The trace of [`Self::trace_column`]. With `ends`, a column of a root table (other than the
    /// asked column) ends the walk, and every column the trace ends on is classified.
    pub(crate) fn trace_column_inner(
        &self,
        column: &ColumnRef,
        ends: Option<&crate::lineage_status::EndClassifier<'_>>,
    ) -> ColumnTrace {
        self.trace_column_mode(column, ends, true)
    }

    fn trace_column_mode(
        &self,
        column: &ColumnRef,
        ends: Option<&crate::lineage_status::EndClassifier<'_>>,
        collect_details: bool,
    ) -> ColumnTrace {
        let a = self.analysis();
        let mut root_ends: BTreeSet<ColumnRef> = BTreeSet::new();
        let mut seen: BTreeSet<ColumnRef> = BTreeSet::new();
        let mut sources = BTreeSet::new();
        let mut unknown: BTreeMap<ColumnRef, String> = BTreeMap::new();
        let mut filters: Vec<(String, ColumnFilter)> = Vec::new();
        let mut seen_filters: std::collections::HashSet<(String, ColumnFilter)> =
            std::collections::HashSet::new();
        let mut filters_unknown = BTreeSet::new();
        let mut hops: Vec<TraceHop> = Vec::new();
        let mut pending: VecDeque<ColumnRef> = VecDeque::from([column.clone()]);
        while let Some(item) = pending.pop_front() {
            if !seen.insert(item.clone()) {
                continue;
            }
            if item != *column && ends.is_some_and(|e| e.is_root(&item.table)) {
                // a caller root: the trace ends here, whatever builds the table
                root_ends.insert(item.clone());
                if collect_details {
                    sources.insert(item);
                }
                continue;
            }
            let (record, hop) = one_hop_cow(&a.records, &item);
            let model = self.models.get(&item.table);
            let Some(record) = record else {
                let mut reason = a.untraced_reason(&item, &self.models);
                if reason.is_none()
                    && model.is_none()
                    && crate::view_definitions::is_opaque_view(self, &item.table)
                {
                    // a view whose definition is not loaded: its columns come from tables not seen
                    reason = Some("opaque_view".to_string());
                }
                match reason {
                    Some(reason) => {
                        if collect_details || model.is_some_and(|m| m.job_id.is_some()) {
                            let mut stop = TraceHop::unknown(item.clone(), reason.clone());
                            stop.job_id = model.and_then(|m| m.job_id.clone());
                            stop.step = model.and_then(|m| m.job_step);
                            stop.statements =
                                model.map(|m| m.job_statements.clone()).unwrap_or_default();
                            stop.lifecycle = model.map(|m| m.lifecycle).unwrap_or_default();
                            hops.push(stop);
                        }
                        unknown.insert(item, reason);
                    }
                    None => {
                        if collect_details || ends.is_some() {
                            sources.insert(item);
                        }
                    }
                }
                continue;
            };
            let is_unknown = record.status == LineageStatus::Unknown;
            if is_unknown {
                unknown.insert(
                    item.clone(),
                    record.reason.clone().unwrap_or_else(|| "unknown".into()),
                );
            }
            match &record.filters {
                None => {
                    filters_unknown.insert(item.table.clone());
                }
                Some(found) if collect_details => {
                    for f in found {
                        let entry = (item.table.clone(), f.clone());
                        if seen_filters.insert(entry.clone()) {
                            filters.push(entry);
                        }
                    }
                }
                Some(_) => {}
            }
            let untraced_writer = self.writers_untraced(&item.table);
            if !is_unknown && untraced_writer {
                unknown.insert(item.clone(), "job_writer_untraced".into());
            } else if !is_unknown && a.body_columns.contains(&record.column) {
                unknown.insert(item.clone(), "udf_reads_tables".into());
            }
            if collect_details
                || record.filters.is_none()
                || ((is_unknown || untraced_writer) && model.is_some_and(|m| m.job_id.is_some()))
            {
                let branches = writer_branches(self, a, &item);
                if branches.is_empty() {
                    hops.push(trace_hop(&item, record, hop.as_ref(), model));
                } else {
                    // a table with several job writers: one hop per writer that writes the column
                    for (writer, own, own_sources) in branches {
                        let mut branch = trace_hop(&item, &own, &own_sources, None);
                        branch.job_id = Some(writer.job_id.clone());
                        branch.step = Some(writer.step);
                        hops.push(branch);
                    }
                }
            }
            pending.extend(hop.iter().cloned());
        }
        seen.remove(column);
        sources.remove(column);
        let ends = match ends {
            Some(classify) => sources
                .iter()
                .map(|s| {
                    let end = if root_ends.contains(s) {
                        crate::lineage_status::SourceEnd::Root
                    } else {
                        classify.end(&s.table)
                    };
                    (s.clone(), end)
                })
                .collect(),
            None => Vec::new(),
        };
        ColumnTrace {
            column: column.clone(),
            upstream: if collect_details {
                seen
            } else {
                BTreeSet::new()
            },
            sources,
            unknown: unknown.into_iter().collect(),
            filters,
            filters_unknown: filters_unknown.into_iter().collect(),
            hops,
            ends,
        }
    }

    /// Every known writer of a table loaded from scheduled jobs ([`crate::job_sql::with_jobs`]),
    /// each traced writer with its own column lineage, run count and run times, and the known
    /// writers that could not be traced, with the reason. `table` is a table key or a reference
    /// that resolves to one. `None` when no loaded job writes the table.
    ///
    /// `writers_total` counts every known writer (the project's own model too, when it builds
    /// the table and was kept); `writers_traced` those whose lineage is part of the table's. A
    /// writer whose statement was read but whose lineage could not be traced is listed in
    /// `untraced` with [`crate::WriterGap::NotTraced`].
    pub fn table_writers(&self, table: &str) -> Option<crate::writers::TableWriterReport> {
        let key = if self.job_writers.contains_key(table) {
            table.to_string()
        } else {
            self.resolve(table)
                .filter(|k| self.job_writers.contains_key(k))?
        };
        Some(self.writer_report(&key))
    }

    /// [`Pipeline::table_writers`] of every table a loaded job writes, by table key.
    pub fn all_table_writers(&self) -> Vec<crate::writers::TableWriterReport> {
        self.job_writers
            .keys()
            .map(|key| self.writer_report(key))
            .collect()
    }

    /// JSON rows, one per loaded job writer and column it writes, each with the writer's job id,
    /// step, statement kind, run count, run times and end time, and the table's writer counts
    /// (see [`crate::writers::TableWriterReport::rows`]).
    pub fn writer_lineage_report(&self) -> Vec<Value> {
        self.all_table_writers()
            .iter()
            .flat_map(|report| report.rows())
            .collect()
    }

    fn writer_report(&self, key: &str) -> crate::writers::TableWriterReport {
        use crate::writers::{TableWriterReport, UntracedWriter, WriterGap, WriterLineage};
        let found = &self.job_writers[key];
        let a = self.analysis();
        let scope_of = |index: usize| {
            a.writer_scope
                .get(key)
                .and_then(|m| m.get(&index))
                .cloned()
                .unwrap_or_default()
        };
        // writers that only remove rows scope every writer's rows
        let everywhere: Vec<ColumnFilter> = found
            .writers
            .iter()
            .enumerate()
            .filter(|(_, w)| !w.writes_values())
            .flat_map(|(i, _)| scope_of(i))
            .collect();
        let order = a.outputs.get(key).cloned().unwrap_or_default();
        let position = |name: &str| {
            order
                .iter()
                .position(|o| o.eq_ignore_ascii_case(name))
                .unwrap_or(usize::MAX)
        };
        let mut writers = Vec::new();
        let mut untraced = found.untraced.clone();
        for (index, writer) in found.writers.iter().enumerate() {
            if !writer.writes_values() {
                writers.push(WriterLineage {
                    writer: writer.clone(),
                    columns: Vec::new(),
                    row_scope: scope_of(index),
                });
                continue;
            }
            match a
                .writer_records
                .get(key)
                .and_then(|m| m.get(&index))
                .filter(|r| !r.is_empty())
            {
                Some(records) => {
                    let mut columns: Vec<ColumnLineage> = records.values().cloned().collect();
                    columns.sort_by(|x, y| {
                        (position(&x.column.column), &x.column.column)
                            .cmp(&(position(&y.column.column), &y.column.column))
                    });
                    let mut row_scope = scope_of(index);
                    row_scope.extend(everywhere.iter().cloned());
                    writers.push(WriterLineage {
                        writer: writer.clone(),
                        columns,
                        row_scope,
                    });
                }
                None => untraced.push(UntracedWriter::from_writer(
                    writer,
                    WriterGap::NotTraced,
                    "its statement was read, but its column lineage could not be traced (see the table's diagnostics)",
                )),
            }
        }
        let traced = writers.len() + usize::from(found.kept_model.is_some());
        TableWriterReport {
            table: key.to_string(),
            writers_total: traced + untraced.len(),
            writers_traced: traced,
            writers,
            untraced,
            kept_model: found.kept_model.clone(),
        }
    }

    /// Whether a table built from loaded jobs has a known writer whose lineage is missing (the
    /// project's own model kept over job writers is not a gap).
    pub(crate) fn writers_untraced(&self, table: &str) -> bool {
        let Some(found) = self.job_writers.get(table) else {
            return false;
        };
        if found.kept_model.is_some() {
            return false;
        }
        if !found.untraced.is_empty() {
            return true;
        }
        let a = self.analysis();
        found.writers.iter().enumerate().any(|(index, w)| {
            w.writes_values()
                && a.writer_records
                    .get(table)
                    .and_then(|m| m.get(&index))
                    .is_none_or(|r| r.is_empty())
        })
    }

    /// JSON-ready lineage rows, one per output column.
    ///
    /// `complete` says whether the column's upstream trace ([`Self::trace_column`]) is complete.
    /// `kinds` and `reasons` list the kinds ([`crate::IncompleteKind`] codes) and raw reasons of its gaps
    /// ([`ColumnTrace::incompleteness`]), unknown filters included; each is sorted, and empty when
    /// there is no gap. [`Self::lineage_report_with`] traces with the caller's roots.
    pub fn lineage_report(&self) -> Vec<Value> {
        let a = self.analysis();
        // Precompute `writers_untraced` per model key once.
        let mut untraced_tables: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for key in self.job_writers.keys() {
            if self.writers_untraced(key) {
                untraced_tables.insert(key.as_str());
            }
        }
        // Memoized DFS gap summary per column: exact same `complete`, `kinds`, `reasons` as
        // `trace_column_mode(r, None, false)` + `kinds_and_reasons(&traced.incompleteness())`.
        #[derive(Clone)]
        struct GapSummary {
            complete: bool,
            kinds: std::rc::Rc<Vec<String>>,
            reasons: std::rc::Rc<Vec<String>>,
            filters_unknown: bool,
            unknown_reasons: std::rc::Rc<Vec<String>>,
            has_cycle: bool,
        }
        fn collect_gaps(
            pipeline: &Pipeline,
            a: &Analysis,
            untraced_tables: &std::collections::HashSet<&str>,
            col: &ColumnRef,
            memo: &mut HashMap<ColumnRef, GapSummary>,
            visiting: &mut std::collections::HashSet<ColumnRef>,
        ) -> GapSummary {
            if let Some(hit) = memo.get(col) {
                return hit.clone();
            }
            if !visiting.insert(col.clone()) {
                return GapSummary {
                    complete: true,
                    kinds: std::rc::Rc::new(Vec::new()),
                    reasons: std::rc::Rc::new(Vec::new()),
                    filters_unknown: false,
                    unknown_reasons: std::rc::Rc::new(Vec::new()),
                    has_cycle: true,
                };
            }
            let (record, hop) = one_hop_cow(&a.records, col);
            let summary = if let Some(record) = record {
                let is_unknown = record.status == LineageStatus::Unknown;
                let mut unknown_reasons: Vec<String> = Vec::new();
                if is_unknown {
                    unknown_reasons.push(record.reason.clone().unwrap_or_else(|| "unknown".into()));
                } else if untraced_tables.contains(col.table.as_str()) {
                    unknown_reasons.push("job_writer_untraced".into());
                } else if a.body_columns.contains(&record.column) {
                    unknown_reasons.push("udf_reads_tables".into());
                }
                let mut filters_unknown = !is_unknown && record.filters.is_none();
                let mut has_cycle = false;
                if hop.len() == 1 && unknown_reasons.is_empty() && !filters_unknown {
                    let dep = hop.iter().next().expect("one");
                    let child = collect_gaps(pipeline, a, untraced_tables, dep, memo, visiting);
                    visiting.remove(col);
                    if !child.has_cycle {
                        memo.insert(col.clone(), child.clone());
                    }
                    return child;
                }
                for dep in hop.iter() {
                    let child = collect_gaps(pipeline, a, untraced_tables, dep, memo, visiting);
                    has_cycle |= child.has_cycle;
                    filters_unknown |= child.filters_unknown;
                    for r in child.unknown_reasons.iter() {
                        if !unknown_reasons.contains(r) {
                            unknown_reasons.push(r.clone());
                        }
                    }
                }
                let complete = unknown_reasons.is_empty();
                let (kinds, reasons) = if unknown_reasons.is_empty() && !filters_unknown {
                    (Vec::new(), Vec::new())
                } else {
                    let mut ks: BTreeSet<String> = BTreeSet::new();
                    let mut rs: BTreeSet<String> = BTreeSet::new();
                    for r in &unknown_reasons {
                        ks.insert(
                            crate::lineage_status::IncompleteKind::from_reason(r)
                                .code()
                                .to_string(),
                        );
                        rs.insert(r.clone());
                    }
                    if filters_unknown {
                        ks.insert(
                            crate::lineage_status::IncompleteKind::FiltersUnknown
                                .code()
                                .to_string(),
                        );
                        rs.insert("filters_unknown".to_string());
                    }
                    (ks.into_iter().collect(), rs.into_iter().collect())
                };
                GapSummary {
                    complete,
                    kinds: std::rc::Rc::new(kinds),
                    reasons: std::rc::Rc::new(reasons),
                    filters_unknown,
                    unknown_reasons: std::rc::Rc::new(unknown_reasons),
                    has_cycle,
                }
            } else {
                let mut reason = a.untraced_reason(col, &pipeline.models);
                if reason.is_none()
                    && !pipeline.models.contains_key(&col.table)
                    && crate::view_definitions::is_opaque_view(pipeline, &col.table)
                {
                    reason = Some("opaque_view".to_string());
                }
                match reason {
                    Some(r) => {
                        let k = crate::lineage_status::IncompleteKind::from_reason(&r)
                            .code()
                            .to_string();
                        GapSummary {
                            complete: false,
                            kinds: std::rc::Rc::new(vec![k]),
                            reasons: std::rc::Rc::new(vec![r.clone()]),
                            filters_unknown: false,
                            unknown_reasons: std::rc::Rc::new(vec![r]),
                            has_cycle: false,
                        }
                    }
                    None => GapSummary {
                        complete: true,
                        kinds: std::rc::Rc::new(Vec::new()),
                        reasons: std::rc::Rc::new(Vec::new()),
                        filters_unknown: false,
                        unknown_reasons: std::rc::Rc::new(Vec::new()),
                        has_cycle: false,
                    },
                }
            };
            visiting.remove(col);
            if !summary.has_cycle {
                memo.insert(col.clone(), summary.clone());
            }
            summary
        }

        let mut memo: HashMap<ColumnRef, GapSummary> = HashMap::with_capacity(a.records.len());
        let mut visiting: std::collections::HashSet<ColumnRef> = std::collections::HashSet::new();
        let mut out = Vec::with_capacity(a.records.len());
        for (r, record) in &a.records {
            let summary = collect_gaps(self, a, &untraced_tables, r, &mut memo, &mut visiting);
            let (complete, kinds, reasons) = if summary.has_cycle {
                let traced = self.trace_column_mode(r, None, false);
                let (k, rs) = crate::lineage_status::kinds_and_reasons(&traced.incompleteness());
                (traced.complete(), k, rs)
            } else {
                (
                    summary.complete,
                    (*summary.kinds).clone(),
                    (*summary.reasons).clone(),
                )
            };
            let mut row = serde_json::Map::with_capacity(12);
            row.insert("node".into(), Value::String(r.table.clone()));
            row.insert("column".into(), Value::String(r.column.clone()));
            row.insert(
                "sources".into(),
                Value::Array(record.sources.iter().map(ColumnRef::to_row).collect()),
            );
            row.insert(
                "transform".into(),
                Value::String(record.transform.as_str().to_string()),
            );
            row.insert(
                "status".into(),
                Value::String(
                    match record.status {
                        LineageStatus::Traced => "traced",
                        LineageStatus::Constant => "constant",
                        LineageStatus::Unknown => "unknown",
                    }
                    .to_string(),
                ),
            );
            row.insert("complete".into(), Value::Bool(complete));
            row.insert(
                "kinds".into(),
                Value::Array(kinds.into_iter().map(Value::String).collect()),
            );
            row.insert(
                "reasons".into(),
                Value::Array(reasons.into_iter().map(Value::String).collect()),
            );
            if let Some(reason) = &record.reason {
                row.insert("reason".into(), Value::String(reason.clone()));
            }
            match &record.filters {
                None => {
                    row.insert("filters_unknown".into(), Value::Bool(true));
                }
                Some(found) => {
                    row.insert(
                        "filters".into(),
                        Value::Array(found.iter().map(ColumnFilter::to_json).collect()),
                    );
                }
            }
            if let Some(expression) = &record.expression {
                row.insert("expression".into(), Value::String(expression.clone()));
            }
            if let Some(keys) = &record.aggregation_keys {
                row.insert("aggregation_keys".into(), json!(keys));
            }
            if let Some(keys) = &record.partition_keys {
                row.insert("partition_keys".into(), json!(keys));
            }
            if !record.steps.is_empty() {
                row.insert(
                    "steps".into(),
                    Value::Array(record.steps.iter().map(LogicStep::to_json).collect()),
                );
            }
            if let Some(model) = self.models.get(&r.table).filter(|m| m.job_id.is_some()) {
                row.insert("job_id".into(), json!(model.job_id));
                row.insert("step".into(), json!(model.job_step));
                if !model.job_statements.is_empty() {
                    row.insert("statements".into(), json!(model.job_statements));
                }
                if model.lifecycle.is_gone() {
                    row.insert("lifecycle".into(), json!(model.lifecycle));
                }
            }
            out.push(Value::Object(row));
        }
        out
    }

    /// The rows of [`Self::lineage_report`], each column traced by `trace`.
    pub(crate) fn lineage_rows(&self, trace: impl Fn(&ColumnRef) -> ColumnTrace) -> Vec<Value> {
        self.lineage_rows_where(|_| true, trace)
    }

    /// The rows of [`Self::lineage_rows`] for the columns `keep` accepts; the rest are not traced.
    pub(crate) fn lineage_rows_where(
        &self,
        keep: impl Fn(&ColumnRef) -> bool,
        trace: impl Fn(&ColumnRef) -> ColumnTrace,
    ) -> Vec<Value> {
        let a = self.analysis();
        a.records
            .iter()
            .filter(|(r, _)| keep(r))
            .map(|(r, record)| {
                let traced = trace(r);
                let (kinds, reasons) =
                    crate::lineage_status::kinds_and_reasons(&traced.incompleteness());
                let mut row = json!({
                    "node": r.table,
                    "column": r.column,
                    "sources": record.sources.iter().map(ColumnRef::to_row).collect::<Vec<_>>(),
                    "transform": record.transform,
                    "status": record.status,
                    "complete": traced.complete(),
                    "kinds": kinds,
                    "reasons": reasons,
                });
                let roots = traced.roots_reached();
                if !roots.is_empty() {
                    row["roots_reached"] = json!(roots);
                }
                if let Some(reason) = &record.reason {
                    row["reason"] = json!(reason);
                }
                match &record.filters {
                    None => row["filters_unknown"] = json!(true),
                    Some(found) => {
                        row["filters"] =
                            Value::Array(found.iter().map(ColumnFilter::to_json).collect())
                    }
                }
                if let Some(expression) = &record.expression {
                    row["expression"] = json!(expression);
                }
                if let Some(keys) = &record.aggregation_keys {
                    row["aggregation_keys"] = json!(keys);
                }
                if let Some(keys) = &record.partition_keys {
                    row["partition_keys"] = json!(keys);
                }
                if !record.steps.is_empty() {
                    row["steps"] =
                        Value::Array(record.steps.iter().map(LogicStep::to_json).collect());
                }
                if let Some(model) = self.models.get(&r.table).filter(|m| m.job_id.is_some()) {
                    row["job_id"] = json!(model.job_id);
                    row["step"] = json!(model.job_step);
                    if !model.job_statements.is_empty() {
                        row["statements"] = json!(model.job_statements);
                    }
                    if model.lifecycle.is_gone() {
                        row["lifecycle"] = json!(model.lifecycle);
                    }
                }
                row
            })
            .collect()
    }

    /// Every column, across models and sources, that feeds `column`.
    pub fn upstream_columns(&self, column: &ColumnRef) -> BTreeSet<ColumnRef> {
        let a = self.analysis();
        let mut seen = BTreeSet::new();
        let mut pending: VecDeque<ColumnRef> = one_hop(&a.records, column).1.into_iter().collect();
        while let Some(item) = pending.pop_front() {
            if seen.insert(item.clone()) {
                pending.extend(one_hop(&a.records, &item).1);
            }
        }
        seen
    }

    /// Every model column whose value is computed from `column` (value lineage only).
    pub fn downstream_columns(&self, column: &ColumnRef) -> BTreeSet<ColumnRef> {
        let a = self.analysis();
        let index = reverse_index(&a.reverse);
        let mut seen = BTreeSet::new();
        let mut pending: VecDeque<ColumnRef> = reverse_hops(column, &a.reverse, &index, &a.records)
            .into_iter()
            .collect();
        while let Some(item) = pending.pop_front() {
            if seen.insert(item.clone()) {
                pending.extend(reverse_hops(&item, &a.reverse, &index, &a.records));
            }
        }
        seen
    }

    /// Output columns of one intermediate model that no downstream model reads.
    ///
    /// Uses the same rules as [`Self::dead_columns`] without scanning unrelated models.
    pub fn dead_columns_of(&self, key: &str) -> Vec<String> {
        let a = self.analysis();
        if a.blind {
            return Vec::new();
        }
        let downstream = self.downstream();
        let cyclic: BTreeSet<String> = self.cyclic_models().into_iter().collect();
        self.dead_columns_entry(key, a, &downstream, &cyclic, None)
            .unwrap_or_default()
    }

    fn dead_columns_entry(
        &self,
        key: &str,
        a: &Analysis,
        downstream: &BTreeMap<String, BTreeSet<String>>,
        cyclic: &BTreeSet<String>,
        outside: Option<&Option<BTreeSet<String>>>,
    ) -> std::result::Result<Vec<String>, DeadColumnsGap> {
        let readers = downstream.get(key).cloned().unwrap_or_default();
        let model = self.models.get(key);
        if (readers.is_empty() && outside.is_none())
            || model.is_some_and(|m| m.kind == ModelKind::Assertion)
        {
            return Err(DeadColumnsGap::NoReader);
        }
        if a.blind
            || outside.is_some_and(Option::is_none)
            || a.opaque_readers_of.contains(key)
            || readers
                .iter()
                .any(|r| !a.consumed.contains_key(r) || cyclic.contains(r))
        {
            return Err(DeadColumnsGap::UnreadReader);
        }
        let outputs = a
            .outputs
            .get(key)
            .filter(|outputs| !outputs.is_empty() && !outputs.iter().any(|o| o == "*"))
            .ok_or(DeadColumnsGap::UnknownColumns)?;
        if model.is_some_and(|m| !m.config_reads_unread.is_empty()) {
            return Err(DeadColumnsGap::UnreadConfig);
        }
        let mut used: BTreeSet<String> = readers
            .iter()
            .flat_map(|r| a.consumed.get(r).into_iter().flatten())
            .filter(|c| c.table == key)
            .map(|c| c.column.to_lowercase())
            .collect();
        if let Some(m) = model {
            used.extend(m.config_reads.iter().map(|w| w.to_lowercase()));
        }
        used.extend(outside.into_iter().flatten().flatten().cloned());
        Ok(outputs
            .iter()
            .filter(|c| !used.contains(&c.to_lowercase()))
            .cloned()
            .collect())
    }

    /// Output columns of intermediate models that no downstream model reads.
    ///
    /// Terminal models and assertions are never reported. A model is skipped when any reader could
    /// not be analysed, sits on a cycle, or when its config reads columns it cannot read. Columns its
    /// own config names (built-in assertions, partitioning, clustering, keys) count as used.
    pub fn dead_columns(&self) -> BTreeMap<String, Vec<String>> {
        if self.analysis().blind {
            return BTreeMap::new();
        }
        self.dead_columns_checked(&BTreeMap::new())
            .into_iter()
            .filter_map(|(key, dead)| dead.ok().map(|dead| (key, dead)))
            .filter(|(_, dead)| !dead.is_empty())
            .collect()
    }

    /// [`Self::dead_columns`] for every model: its unread columns (none is an answer too), or why
    /// they are not known. `outside` has the tables that queries outside the pipeline read: the
    /// columns they read in lower case, or `None` when one of the queries could not be read. A
    /// terminal model with such a reader is checked too.
    pub fn dead_columns_checked(
        &self,
        outside: &BTreeMap<String, Option<BTreeSet<String>>>,
    ) -> BTreeMap<String, std::result::Result<Vec<String>, DeadColumnsGap>> {
        let a = self.analysis();
        let downstream = self.downstream();
        let cyclic: BTreeSet<String> = self.cyclic_models().into_iter().collect();
        a.order
            .iter()
            .map(|key| {
                let dead = self.dead_columns_entry(key, a, &downstream, &cyclic, outside.get(key));
                (key.clone(), dead)
            })
            .collect()
    }

    /// The columns each SQL text reads from the project's tables, or `None` for a text that could
    /// not be read whole: one that does not parse, a statement whose reads are not a query (such
    /// as `CALL` or `MERGE`), a `*` over a table with unknown columns, or a name that matches no
    /// column.
    pub fn columns_read<'t>(
        &self,
        texts: impl IntoIterator<Item = &'t str>,
    ) -> Vec<Option<BTreeSet<ColumnRef>>> {
        let schema = crate::analysis::known_schema(self);
        let catalog = crate::analysis::SchemaCatalog {
            pipeline: self,
            schema: &schema,
        };
        use kumosql_sql::ast::Statement;
        let read = |text: &str| {
            let mut columns = BTreeSet::new();
            for statement in kumosql_sql::parse_statements(text).ok()? {
                if matches!(
                    statement,
                    Statement::Call { .. } | Statement::ExecuteImmediate { .. } | Statement::Raw(_)
                ) {
                    return None;
                }
                if statement.referenced_tables().is_empty() {
                    continue;
                }
                let deadline = LineageLimits::duration(self.limits.per_model_secs)
                    .map(|d| std::time::Instant::now() + d);
                let query = statement.query()?;
                let (traced, _) =
                    crate::lineage::trace_query_with_probes(query, &catalog, deadline).ok()?;
                if traced.opaque.is_some()
                    || !traced.star_tables.is_empty()
                    || !traced.unresolved.is_empty()
                {
                    return None;
                }
                columns.extend(traced.consumed);
            }
            Some(columns)
        };
        texts.into_iter().map(read).collect()
    }

    // ---------------------------------------------------------------- diagnostics

    /// Trace a draft SQL or SQLX query (one statement) against the project's known columns.
    /// Incremental actions use the incremental branch. Nothing is stored in the pipeline.
    pub fn trace_sql(&self, sql: &str) -> crate::error::Result<DraftTrace> {
        let input = crate::lineage_input::query_sql(sql, Some(self))?;
        let query = Box::new(kumosql_sql::parse_query(&input).map_err(|e| {
            crate::error::PipelineError::Invalid(format!("the query does not parse: {e}"))
        })?);
        let schema = crate::analysis::known_schema(self);
        let catalog = crate::analysis::SchemaCatalog {
            pipeline: self,
            schema: &schema,
        };
        let deadline = LineageLimits::duration(self.limits.per_model_secs)
            .map(|d| std::time::Instant::now() + d);
        let (traced, probes) = crate::lineage::trace_query_with_probes(&query, &catalog, deadline)
            .map_err(|_| {
                crate::error::PipelineError::Invalid(
                    "tracing the query took longer than the time limit".into(),
                )
            })?;
        Ok(DraftTrace {
            query,
            traced,
            probes,
        })
    }

    /// Loader diagnostics followed by analysis diagnostics.
    pub fn all_diagnostics(&self) -> Vec<PipelineDiagnostic> {
        let mut out = self.diagnostics.clone();
        out.extend(self.analysis().diagnostics.iter().cloned());
        out
    }

    /// What the analysis could not see and which views that affects.
    pub fn completeness(&self) -> CompletenessReport {
        let entries: Vec<DiagnosticEntry> = self
            .all_diagnostics()
            .iter()
            .map(diagnostic_entry)
            .collect();
        build_completeness(&entries, &[])
    }

    /// Statements seen in query models, and how many were analysed.
    pub fn statement_counts(&self) -> (usize, usize) {
        let a = self.analysis();
        (a.statements_total, a.statements_matched)
    }

    /// The same per model.
    pub fn statement_counts_by_model(&self) -> &BTreeMap<String, (usize, usize)> {
        &self.analysis().statements_by_model
    }

    /// A JSON-serialisable summary of the whole analysis: order, cycles, reads, writes, dead
    /// columns, lineage, diagnostics, the graph, completeness and coverage.
    pub fn report(&self, options: &ReportOptions) -> Value {
        let diagnostics: Vec<DiagnosticEntry> = self
            .all_diagnostics()
            .iter()
            .map(diagnostic_entry)
            .collect();
        let graph =
            crate::graph::build_query_graph(self, &options.observed_reads, &Default::default());
        let observed_gaps = graph.observed_gaps();
        let completeness = build_completeness(&diagnostics, &observed_gaps);
        let lineage_rows = self.lineage_report();
        let cyclic = self.cyclic_models();
        let graph_json = graph.to_json();
        let mut report = json!({
            "models": self.models.len(),
            "sources": self.sources.keys().collect::<Vec<_>>(),
            "order": self.topological_order(),
            "order_complete": cyclic.is_empty(),
            "cyclic_models": cyclic,
            "upstream": self.upstream(),
            "table_reads": self.table_reads(),
            "table_writes": self.table_writes(),
            "dead_columns": self.dead_columns(),
            "column_lineage": lineage_rows,
            "diagnostics": diagnostics,
            "diagnostic_summary": summarize(&diagnostics),
            "graph": graph_json,
            "completeness": completeness,
        });
        let coverage = crate::coverage::build_coverage(
            &report,
            self.statement_counts(),
            &options.verdicts,
            None,
            options.thresholds.as_ref(),
            false,
        );
        report["coverage"] = serde_json::to_value(coverage).unwrap_or(Value::Null);
        // where a model came from when not the project: a scheduled job's step
        // (crate::job_sql) or a view definition read from BigQuery (crate::view_definitions)
        let provenance: serde_json::Map<String, Value> = self
            .models
            .iter()
            .filter_map(|(key, model)| {
                let mut row = serde_json::Map::new();
                if let Some(job) = &model.job_id {
                    row.insert("job_id".into(), json!(job));
                    row.insert("step".into(), json!(model.job_step));
                    if !model.job_statements.is_empty() {
                        row.insert("statements".into(), json!(model.job_statements));
                    }
                    if model.lifecycle.is_gone() {
                        row.insert("lifecycle".into(), json!(model.lifecycle));
                    }
                }
                if !model.fetched_from.is_empty() {
                    row.insert("fetched_from".into(), json!(model.fetched_from));
                    if !model.fetched_at.is_empty() {
                        row.insert("fetched_at".into(), json!(model.fetched_at));
                    }
                }
                (!row.is_empty()).then(|| (key.clone(), Value::Object(row)))
            })
            .collect();
        if !provenance.is_empty() {
            report["node_provenance"] = Value::Object(provenance);
        }
        report
    }
}

// ------------------------------------------------------------------------ resolver

/// Resolve full, dataset-qualified or bare names to known keys, case-insensitively.
#[derive(Debug, Clone, Default)]
pub(crate) struct TargetResolver {
    exact: HashMap<String, Vec<String>>,
    by_suffix: HashMap<String, BTreeSet<String>>,
}

impl TargetResolver {
    pub(crate) fn new(keys: impl Iterator<Item = String>) -> Self {
        let mut resolver = TargetResolver::default();
        for key in keys {
            let lower = key.to_lowercase();
            let parts: Vec<&str> = lower.split('.').collect();
            // a script-local table (crate::job_sql::script_table_key) is never its bare name alone
            let local = parts.len() >= 2
                && parts[parts.len() - 2].starts_with(crate::job_sql::SCRIPT_DATASET_PREFIX);
            resolver
                .exact
                .entry(lower.clone())
                .or_default()
                .push(key.clone());
            for start in 0..parts.len() {
                if local && start + 1 == parts.len() {
                    continue;
                }
                resolver
                    .by_suffix
                    .entry(parts[start..].join("."))
                    .or_default()
                    .insert(key.clone());
            }
        }
        resolver
    }

    pub(crate) fn exact(&self, name: &str) -> Option<String> {
        let hit = if name.bytes().any(|b| b.is_ascii_uppercase()) || !name.is_ascii() {
            self.exact.get(&name.to_lowercase())
        } else {
            self.exact.get(name)
        };
        match hit {
            Some(keys) if keys.len() == 1 => Some(keys[0].clone()),
            _ => None,
        }
    }

    fn matches<S: Borrow<str>>(&self, parts: &[S], start: usize) -> Vec<&String> {
        let suffix = if start + 1 == parts.len() {
            let part: &str = parts[start].borrow();
            if part.bytes().any(|b| b.is_ascii_uppercase()) || !part.is_ascii() {
                std::borrow::Cow::Owned(part.to_lowercase())
            } else {
                std::borrow::Cow::Borrowed(part)
            }
        } else {
            std::borrow::Cow::Owned(parts[start..].join(".").to_lowercase())
        };
        let Some(found) = self.by_suffix.get(suffix.as_ref()) else {
            return Vec::new();
        };
        found
            .iter()
            .filter(|key| start == 0 || key.split('.').count() <= parts.len() - start)
            .collect()
    }

    /// Most specific spelling first, then dropping leading qualifiers. A dropped qualifier only
    /// matches a key with no more qualifiers than are left: `raw.orders` is not `p.staging.orders`.
    pub(crate) fn resolve<S: Borrow<str>>(&self, parts: &[S]) -> Option<String> {
        for start in 0..parts.len() {
            let found = self.matches(parts, start);
            if found.len() == 1 {
                return Some(found[0].clone());
            }
            if !found.is_empty() {
                return None;
            }
        }
        None
    }

    pub(crate) fn is_ambiguous(&self, parts: &[String]) -> bool {
        for start in 0..parts.len() {
            let found = self.matches(parts, start);
            if !found.is_empty() {
                return found.len() > 1;
            }
        }
        false
    }

    pub(crate) fn candidates(&self, parts: &[String]) -> Vec<String> {
        for start in 0..parts.len() {
            let found = self.matches(parts, start);
            if !found.is_empty() {
                let mut list: Vec<String> = found.into_iter().cloned().collect();
                list.sort();
                return list;
            }
        }
        Vec::new()
    }
}

/// A table reference split into its parts: backticks removed, `project:dataset.table` read, a
/// partition or snapshot decorator (`$20260101`, `@123`) dropped.
pub fn split_reference(reference: &str) -> Vec<String> {
    let text = reference.trim().replace('`', "");
    let text = text.replacen(':', ".", 1);
    let mut parts: Vec<String> = text
        .split('.')
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();
    if let Some(last) = parts.last_mut() {
        if let Some(cut) = last.find(['$', '@']) {
            if cut > 0 {
                last.truncate(cut);
            }
        }
    }
    parts
}

/// The decorator of a reference (`$20260101`), if any.
pub fn reference_decorator(reference: &str) -> Option<String> {
    let text = reference.trim().replace('`', "");
    let last = text.rsplit('.').next()?;
    let cut = last.find(['$', '@'])?;
    (cut > 0).then(|| last[cut..].to_string())
}

// ------------------------------------------------------------------------ hops

/// A column that is exactly one source column, unchanged: a field of it is the same field of the source.
pub(crate) fn narrows(record: Option<&ColumnLineage>) -> bool {
    record.is_some_and(|r| {
        r.status == LineageStatus::Traced
            && matches!(r.transform, Transform::Passthrough | Transform::Rename)
            && r.sources.len() == 1
            && r.sources.iter().next().is_some_and(|s| s.path.is_empty())
    })
}

/// Borrowing variant of [`one_hop`] that avoids cloning `record.sources` on direct hits.
pub(crate) fn one_hop_cow<'a>(
    records: &'a BTreeMap<ColumnRef, ColumnLineage>,
    r: &ColumnRef,
) -> (
    Option<&'a ColumnLineage>,
    std::borrow::Cow<'a, BTreeSet<ColumnRef>>,
) {
    if let Some(record) = records.get(r) {
        return (Some(record), std::borrow::Cow::Borrowed(&record.sources));
    }
    if r.path.is_empty() {
        return (None, std::borrow::Cow::Owned(BTreeSet::new()));
    }
    let Some(record) = records.get(&r.root()) else {
        return (None, std::borrow::Cow::Owned(BTreeSet::new()));
    };
    if narrows(Some(record)) {
        let source = record.sources.iter().next().expect("one source");
        let narrowed =
            ColumnRef::with_path(source.table.clone(), source.column.clone(), r.path.clone());
        return (
            Some(record),
            std::borrow::Cow::Owned([narrowed].into_iter().collect()),
        );
    }
    (Some(record), std::borrow::Cow::Borrowed(&record.sources))
}

/// The record of `r` and the columns it is built from, one hop back. A struct field of a model
/// column takes its root column's record, narrowed when that column is a plain copy.
pub(crate) fn one_hop<'a>(
    records: &'a BTreeMap<ColumnRef, ColumnLineage>,
    r: &ColumnRef,
) -> (Option<&'a ColumnLineage>, BTreeSet<ColumnRef>) {
    let (record, sources) = one_hop_cow(records, r);
    (record, sources.into_owned())
}

pub(crate) type ReverseIndex = HashMap<(String, String), Vec<ColumnRef>>;

/// Keys of a reverse lineage map by table and lower-cased root column.
pub(crate) fn reverse_index(edges: &BTreeMap<ColumnRef, BTreeSet<ColumnRef>>) -> ReverseIndex {
    let mut index: ReverseIndex = HashMap::new();
    for r in edges.keys() {
        index
            .entry((r.table.clone(), r.column.to_lowercase()))
            .or_default()
            .push(r.clone());
    }
    index
}

/// The model columns built from `r`, one hop on: those whose source is the same field, one
/// inside it or around it. A plain copy keeps the field path of `r`.
pub(crate) fn reverse_hops(
    r: &ColumnRef,
    edges: &BTreeMap<ColumnRef, BTreeSet<ColumnRef>>,
    index: &ReverseIndex,
    records: &BTreeMap<ColumnRef, ColumnLineage>,
) -> BTreeSet<ColumnRef> {
    let mut out = BTreeSet::new();
    for key in index
        .get(&(r.table.clone(), r.column.to_lowercase()))
        .into_iter()
        .flatten()
    {
        if !key.overlaps(r) {
            continue;
        }
        for dest in &edges[key] {
            let copy = key.path.is_empty() && !r.path.is_empty() && narrows(records.get(dest));
            if copy {
                out.insert(ColumnRef::with_path(
                    dest.table.clone(),
                    dest.column.clone(),
                    r.path.clone(),
                ));
            } else {
                out.insert(dest.clone());
            }
        }
    }
    out
}

/// The writers of `column`'s table, when several loaded job writers write it: each writer that
/// writes the column, with its own record and its sources one hop back. Empty for a table with
/// one writer (its hop is the table's record).
fn writer_branches<'p>(
    pipeline: &'p Pipeline,
    a: &Analysis,
    column: &ColumnRef,
) -> Vec<(
    &'p crate::writers::TableWriter,
    ColumnLineage,
    BTreeSet<ColumnRef>,
)> {
    let Some(found) = pipeline.job_writers.get(&column.table) else {
        return Vec::new();
    };
    if found.writers.iter().filter(|w| w.writes_values()).count() < 2 {
        return Vec::new();
    }
    let Some(by_writer) = a.writer_records.get(&column.table) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (index, records) in by_writer {
        let Some(writer) = found.writers.get(*index) else {
            continue;
        };
        let Some((name, record)) = records.get_key_value(&column.column).or_else(|| {
            records
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(&column.column))
        }) else {
            continue;
        };
        let own: BTreeMap<ColumnRef, ColumnLineage> = BTreeMap::from([(
            ColumnRef::new(column.table.clone(), name.clone()),
            record.clone(),
        )]);
        let probe = ColumnRef::with_path(column.table.clone(), name.clone(), column.path.clone());
        let (_, sources) = one_hop(&own, &probe);
        out.push((writer, record.clone(), sources));
    }
    out
}

/// One step of a trace: how `column` is computed in its model (`record`), from `sources` one hop
/// back. A model read from a scheduled job ([`crate::job_sql`]) names the job and its step.
fn trace_hop(
    column: &ColumnRef,
    record: &ColumnLineage,
    sources: &BTreeSet<ColumnRef>,
    model: Option<&Model>,
) -> TraceHop {
    TraceHop {
        column: column.clone(),
        model: column.table.clone(),
        transform: record.transform,
        status: record.status,
        sources: sources.iter().cloned().collect(),
        expression: record.expression.clone(),
        filters: record.filters.clone().unwrap_or_default(),
        filters_unknown: record.filters.is_none(),
        aggregation_keys: record.aggregation_keys.clone(),
        partition_keys: record.partition_keys.clone(),
        steps: record.steps.clone(),
        reason: record.reason.clone(),
        job_id: model.and_then(|m| m.job_id.clone()),
        step: model.and_then(|m| m.job_step),
        statements: model.map(|m| m.job_statements.clone()).unwrap_or_default(),
        lifecycle: model.map(|m| m.lifecycle).unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_references() {
        assert_eq!(split_reference("`p.d.t`"), ["p", "d", "t"]);
        assert_eq!(split_reference("p:d.t$20260101"), ["p", "d", "t"]);
        assert_eq!(
            reference_decorator("p.d.t$20260101").as_deref(),
            Some("$20260101")
        );
        assert_eq!(reference_decorator("p.d.t"), None);
    }

    #[test]
    fn resolver_prefers_specific_and_refuses_ambiguity() {
        let r = TargetResolver::new(
            ["p.staging.orders", "p.raw.orders", "p.raw.users"]
                .iter()
                .map(|s| s.to_string()),
        );
        let parts = |s: &str| split_reference(s);
        assert_eq!(
            r.resolve(&parts("raw.orders")).as_deref(),
            Some("p.raw.orders")
        );
        assert_eq!(r.resolve(&parts("users")).as_deref(), Some("p.raw.users"));
        assert_eq!(r.resolve(&parts("orders")), None);
        assert!(r.is_ambiguous(&parts("orders")));
        assert_eq!(
            r.resolve(&parts("other.p.raw.orders")).as_deref(),
            Some("p.raw.orders")
        );
        let short = TargetResolver::new(["ds.orders"].iter().map(|s| s.to_string()));
        assert_eq!(
            short.resolve(&parts("proj.ds.orders")).as_deref(),
            Some("ds.orders")
        );
        assert_eq!(short.resolve(&parts("x.y.orders")), None);
    }

    #[test]
    fn pipeline_resolution_uses_defaults_and_wildcards() {
        let mut p = Pipeline::new(
            [Model::new(
                Target::new("p", "d", "events_2026"),
                ModelKind::Table,
                "SELECT 1 AS x",
            )],
            [
                Target::new("p", "d", "events_2025"),
                Target::new("p", "e", "other"),
            ],
            SourceSchema::new(),
        );
        p.default_project = "p".into();
        p.default_dataset = "d".into();
        assert_eq!(p.resolve("events_2025").as_deref(), Some("p.d.events_2025"));
        assert_eq!(
            p.resolve("`d.events_2026`").as_deref(),
            Some("p.d.events_2026")
        );
        assert_eq!(
            p.wildcard_members("d.events_*"),
            ["p.d.events_2025", "p.d.events_2026"]
        );
        assert_eq!(
            p.resolve_observed("p.d.events_2025").as_deref(),
            Some("p.d.events_2025")
        );
        assert_eq!(p.resolve_observed("events_2025"), None);
    }
}
