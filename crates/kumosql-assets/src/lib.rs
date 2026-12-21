//! Data assets outside the warehouse, for KumoSQL-Rust: BI workbooks, notebooks, and a local index
//! of who reads and writes each table.
//!
//! * [`bi_workbook`]: Tableau workbooks (`.twb`, `.twbx`) as a compact, deterministic view (data
//!   sources, connections, custom SQL and the tables it reads, calculated fields in captions,
//!   filters, sheets, dashboards, problems), one-call questions ([`bi_workbook::find_field`],
//!   [`bi_workbook::find_table`]), the lineage hook ([`bi_workbook::tables_read`]) and patches
//!   ([`bi_workbook::patch`]) that edit the original text in place and are verified by parsing
//!   the result again and diffing it element by element and on the view.
//! * [`notebook_text`]: a Jupyter notebook as a bounded text timeline of cells, outputs and errors.
//! * [`asset_index`]: a local-first index of data assets (one atomic JSON file): ingest Dataform
//!   projects, compiled graphs, scheduled-job SQL, job history, workbooks, boundary files and docs;
//!   ask `writers`, `readers`, `freshness`, `owner`, `where_defined` and `references`; and rename
//!   tables everywhere ([`asset_index::rename`]) with a plan, an apply and a check.
//! * [`semantic_catalog`]: thin, reference-only governance catalogs (`kumosql/catalog/v1`) in
//!   YAML or JSON, with deterministic directory merging, validation, and source cross-checks.
//! * [`openmetadata_export`]: deterministic OpenMetadata JSON export from a validated
//!   [`SemanticCatalog`], with round-trip support for [`asset_index::openmetadata::import_openmetadata`].
//! * [`openmetadata_import`]: local OpenMetadata entity documents (JSON or YAML) into a
//!   `kumosql/catalog/v1` [`SemanticCatalog`]; reads only the files given, never the network.
//!
//! Everything is pure Rust, offline and read-only unless a write is asked for explicitly.

pub mod answer;
pub mod asset_index;
pub mod bi_metrics;
pub mod bi_workbook;
pub mod fsutil;
pub mod json;
pub mod notebook_text;
pub mod openmetadata_export;
pub mod openmetadata_import;
pub mod semantic_catalog;

pub use asset_index::{
    ingest_boundary_spec, ingest_job_records, ingest_notebooks_in_memory, ingest_queries,
    ingest_sql, ingest_workbooks_in_memory, rescan_references_in_memory, scan_files_in_memory,
    AssetIndex,
};
pub use openmetadata_export::{deterministic_entity_id, export_openmetadata, OpenMetadataExport};
pub use openmetadata_import::{
    import_openmetadata_documents, import_openmetadata_paths, parse_openmetadata_text,
    OpenMetadataDocument, OpenMetadataImport,
};
pub use semantic_catalog::{
    load_catalog_dir, load_catalog_file, parse_catalog_json, parse_catalog_yaml, CatalogDashboard,
    CatalogDataProduct, CatalogDomain, CatalogError, CatalogFinding, CatalogFindingKind,
    CatalogMetric, CatalogMetricGroup, CatalogPipeline, CatalogTable, CatalogTier,
    ColumnDescription, Extensions, GlossaryTerm, MeasureDescription, MetricExpression,
    SemanticCatalog, SEMANTIC_CATALOG_SCHEMA,
};
