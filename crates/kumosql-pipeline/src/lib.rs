//! Whole-pipeline analysis for Dataform projects and folders of BigQuery SQL.
//!
//! A pure-Rust rebuild of KumoSQL's pipeline analysis on the `kumosql-sql` syntax tree:
//!
//! * [`types`]: targets, models, column references, lineage records, filters, diagnostics and the
//!   completeness rules that keep one unreadable asset from losing the report.
//! * [`loader`], [`templates`], [`js_project`], [`workflow_configs`], [`git_repo`]: Dataform
//!   projects (folders, uploads, compiled graphs, git objects), `${ref()}`/`${self()}`/
//!   `${when(incremental(), ...)}`, JavaScript actions, settings and schedules.
//! * [`pipeline`]: the loaded [`Pipeline`] and the questions asked of it (order, cycles, lineage,
//!   traces, dead columns, report). The analysis runs once, on first use.
//! * [`lineage`] and [`lineage_filters`]: column lineage of one query (CTEs, joins, stars, set
//!   operations, `UNNEST`, struct paths, scripts and `MERGE`) and the row filters on the way, within
//!   [`LineageLimits`].
//! * [`graph`]: declared, parsed and observed edges with confidence, cycles, depth and focus.
//! * [`impact`] and [`schema_change`]: the blast radius of a change, and schema changes run through
//!   the pipeline. `safe_to_delete` is always `"unknown"`.
//! * [`coverage`]: anonymized coverage, release gates and sampled impact accuracy.
//! * [`project_checks`]: repository problems found without the warehouse.
//! * [`boundary`], [`docs_keys`], [`malloy`], [`column_docs`]: what lives outside the repository:
//!   outside producers and consumers, keys stated in Markdown or Malloy, declared column facts and
//!   a lint of drafts against them.
//! * [`policy_tags`]: the BigQuery policy tags a project declares on columns and nested fields,
//!   and how two readings differ.
//! * [`lineage_logic`]: how each column is computed and at what grain (the `expression`,
//!   `aggregation_keys`, `partition_keys` and `steps` of every lineage record and trace hop).
//! * [`job_sql`] and [`view_definitions`]: scheduled-job SQL loaded beside a project, and views
//!   the project reads (a trace stops at an `opaque_view`; definitions are read only on opt-in,
//!   or given by the caller as [`view_definitions::SavedViews`]).
//! * [`writers`]: every loaded job statement that writes a table, each with its own lineage,
//!   run count and run times, and the known writers that could not be traced.
//! * [`lineage_status`] and [`lineage_table`]: why a column's lineage is incomplete, how each
//!   referenced table is produced, caller roots, and a whole warehouse column-lineage table built
//!   from job-history and schema exports, ready to write as JSON, JSON lines or CSV.
//! * [`procedures`]: stored procedures, defined in a script or supplied by the caller, that a
//!   script's `CALL`s are inlined from.
//! * [`sqlx_config`] (with [`js_tokens`]): a span-preserving reader and editor of `config {}`
//!   blocks that writes only when a plan is applied.
//! * [`malloy_check`] and [`definition_conflicts`]: Malloy keys, joins, columns and ratio measures
//!   against the evidence held, and one business term defined several ways.
//! * [`table_profile`]: the grain, column meanings and row filters used to compare definitions.
//! * [`ratios`]: the loaded project as the ratio check of `kumosql-types` sees it.
//! * [`schema_file`]: table schemas with nested records, read offline from a file.
//! * [`schema_types`]: the column types, NULL modes and partitioning of a schema file.
//! * [`actions`]: one record per Dataform action (table, file, tags, refs resolved or not,
//!   assertions) and what the loader could not read.
//! * [`malloy_model`]: every source of a folder of Malloy files with imports followed, inherited
//!   fields and joins, SQL sources' output columns, and field paths resolved through joins and
//!   records.
//! * [`transforms`]: whether each table only reshapes its inputs (copies, casts, pivots, unpivots,
//!   unnests and label lookups) or computes new values, column by column.
//! * [`udf_model`]: calls of scalar SQL user-defined functions traced through their bodies.
//!
//! Everything is offline and read-only, except [`sqlx_config::apply_plan`], which writes the
//! files a plan names, and [`view_definitions::attach`], which asks BigQuery only when told to.

pub use kumosql_core::fs_paths;
pub mod actions;
pub(crate) mod analysis;
pub mod analysis_cache;
mod assertion_scope;
pub mod boundary;
pub mod column_docs;
pub mod compiled_input;
pub mod conventions;
pub mod coverage;
pub mod cycles;
pub mod definition_conflicts;
pub mod docs_keys;
pub mod error;
pub mod fact_propagation;
pub mod generated_files;
pub mod git_repo;
pub mod git_snapshot;
pub mod graph;
pub mod impact;
pub mod includes_eval;
pub mod incremental_execution;
pub mod job_reads;
pub mod job_sql;
pub mod join_types;
pub mod js_project;
mod js_regex;
pub mod js_tokens;
pub mod known_lineage;
pub mod lineage;
pub mod lineage_filters;
mod lineage_input;
pub mod lineage_logic;
pub mod lineage_status;
pub mod lineage_table;
pub mod loader;
pub mod malloy;
pub mod malloy_check;
pub mod malloy_model;
mod masked;
mod outside_code;
pub mod pipeline;
pub mod policy_tags;
pub mod procedures;
pub mod project_checks;
pub mod project_discovery;
pub mod ratios;
pub mod schema_change;
pub mod schema_file;
pub mod schema_infer;
mod schema_names;
pub mod schema_types;
mod script_models;
pub mod session;
pub mod sqlutil;
pub mod sqlx_config;
pub mod table_profile;
pub mod targeted;
pub mod templates;
pub mod to_sqlx;
pub mod transforms;
pub mod types;
pub mod udf_model;
mod unread;
pub mod view_definitions;
pub mod warehouse_schema;
pub mod workflow_configs;
pub mod writers;

pub use actions::{
    action_records, action_records_sql, load_actions, ActionAssertions, ActionRecord, ActionRef,
    ActionUnknown, ActionsReport,
};
pub use boundary::{
    build_boundary, parse_boundary, parse_boundary_in_memory, read_boundary_file, Boundary,
    BoundarySpec, Consumer, Producer,
};
pub use column_docs::{
    apply_attributes, apply_markdown_docs, lint_query, ColumnBook, LintFinding, LintReport,
};
pub use coverage::{
    build_coverage, evaluate_gate, sample_impact_reports, score_verdicts, Coverage, Gate,
    Thresholds, Verdict,
};
pub use error::{PipelineError, Result};
pub use graph::{
    build_query_graph, edge_confidence, Confidence, GraphEdge, GraphNode, GraphOptions,
    GraphResult, ObservedRead,
};
pub use impact::{
    assess_change, assess_change_with, assess_change_with_reports, AffectedModel, ChangeImpact,
    ChangeKind, ImpactOptions, ObservedReader, Severity, UnknownReader, Via,
};
pub use incremental_execution::{ExecutionPath, ExecutionPathKind, IncrementalExecution};
pub use lineage::{trace_query_sql, LineageLimits};
pub use lineage_filters::{extract_model_filters, ModelFilters};
pub use lineage_status::{
    IncompleteKind, Incompleteness, RootSet, SourceEnd, TableProducer, TableStatus,
    TableStatusKind, TraceOptions,
};
pub use lineage_table::{
    build_lineage_table, read_lineage_table, ChainStep, EndKind, ExportFormat, HistoryWindow,
    LineageColumnRow, LineageEnd, LineageSummary, LineageTable, LineageTableInputs,
    LineageTableOptions, LineageTableRow, LineageTableSource, RowExpansion, RowFilter, RowGap,
    RowKind, RowView, TableFilter,
};
pub use loader::{
    load_compiled_graph, load_compiled_graph_value, load_from_bytes, load_from_files,
    load_sqlx_project, LoadOptions,
};
pub use malloy_model::{
    read_malloy_dir, read_malloy_files, resolve_fields, FieldResolution, FieldStatus,
    MalloyFieldRecord, MalloyJoinRecord, MalloyModel, MalloySourceRecord, MalloyUnknown,
    ResolveReport, ResolvedField,
};
pub use pipeline::{DeadColumnsGap, DraftTrace, Pipeline, PipelineSql, ReportOptions};
pub use procedures::{
    CallNotInlined, InlinedCall, ProcedureDefinition, ProcedureParam, ProcedureSet,
};
pub use project_checks::{findings as project_findings, Finding};
pub use schema_change::{
    assess_schema_change, diff_pipelines, PipelineDiff, SchemaChange, SchemaChangeReport,
};
pub use schema_file::{
    parse_ddl_schema, ColumnSource, DdlSchema, PathMiss, SchemaField, SchemaFile,
};
pub use session::{
    AffectedNode, BuildMode, BuildReport, DocumentId, DocumentInfo, NodeId, NodeKind,
    ProjectSession, ProjectSnapshot, RebuildReason, SessionError, SessionGraph, SessionLimits,
    SessionNode, SessionOptions, SessionStats,
};
pub use transforms::{
    transform_summary, transform_summary_sql, BreakingColumn, ColumnClass, ColumnTransform,
    RowCondition, RowFilters, SourceColumn, TableTransforms, TransformInputs, TransformsReport,
    UnknownTable,
};
pub use types::*;
pub use warehouse_schema::{ExpansionKind, SchemaExpansion, SchemaOrigin, WarehouseSchema};
pub use workflow_configs::{ProjectSettings, WorkflowConfig};
pub use writers::{
    RowScope, RowScopeKind, TableWriter, TableWriterReport, TableWriters, UntracedWriter,
    WriterGap, WriterLineage,
};
