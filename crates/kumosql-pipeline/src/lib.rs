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
//!
//! Everything is offline and read-only.

pub(crate) mod analysis;
pub mod boundary;
pub mod column_docs;
pub mod coverage;
pub mod docs_keys;
pub mod error;
pub mod git_repo;
pub mod graph;
pub mod impact;
pub mod js_project;
pub mod lineage;
pub mod lineage_filters;
pub mod loader;
pub mod malloy;
pub mod pipeline;
pub mod project_checks;
pub mod schema_change;
pub mod templates;
pub mod types;
pub mod workflow_configs;

pub use boundary::{
    build_boundary, parse_boundary, read_boundary_file, Boundary, BoundarySpec, Consumer, Producer,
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
    assess_change, assess_change_with, AffectedModel, ChangeImpact, ChangeKind, ImpactOptions,
    ObservedReader, Severity, UnknownReader, Via,
};
pub use lineage::LineageLimits;
pub use lineage_filters::{extract_model_filters, ModelFilters};
pub use loader::{
    load_compiled_graph, load_compiled_graph_value, load_from_bytes, load_from_files,
    load_sqlx_project, LoadOptions,
};
pub use pipeline::{DraftTrace, Pipeline, ReportOptions};
pub use project_checks::{findings as project_findings, Finding};
pub use schema_change::{
    assess_schema_change, diff_pipelines, PipelineDiff, SchemaChange, SchemaChangeReport,
};
pub use types::*;
pub use workflow_configs::{ProjectSettings, WorkflowConfig};
