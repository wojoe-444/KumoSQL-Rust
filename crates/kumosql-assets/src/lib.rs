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
//!
//! Everything is pure Rust, offline and read-only unless a write is asked for explicitly.

pub mod answer;
pub mod asset_index;
pub mod bi_metrics;
pub mod bi_workbook;
pub mod fsutil;
pub mod json;
pub mod notebook_text;

pub use asset_index::{
    ingest_boundary_spec, ingest_job_records, ingest_notebooks_in_memory, ingest_queries,
    ingest_sql, ingest_workbooks_in_memory, rescan_references_in_memory, scan_files_in_memory,
    AssetIndex,
};
