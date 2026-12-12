//! A local-first index of data assets: who writes and reads each table, how fresh it is, who owns
//! it, where a column is defined and where a name is used, in one JSON file refreshed on demand.
//!
//! * Sources ([`ingest`]): Dataform projects and compiled graphs, folders of scheduled-job SQL,
//!   warehouse job history (query text hash, destination, referenced tables, project, principal),
//!   BI workbook data sources, notebooks' SQL cells, boundary files and docs folders. Each edge
//!   records its origin (`declared`, `parsed` or `observed`), when it was first and last seen, and
//!   a confidence. When each model's file last changed comes from one `git log` walk (date, commit,
//!   author name).
//! * Questions ([`answers`]), each about 2 KB and each listing what it could not see:
//!   `writers(table)`, `readers(table, since)` with project and principal, `freshness(table)`,
//!   `owner(table)`, `where_defined(column)` and `references(name)`. Identities can be shown,
//!   redacted or hidden ([`principals`]).
//! * The reference records ([`references`]) carry exact offsets for a rename, which [`rename`]
//!   plans, applies and checks.
//!
//! ```no_run
//! use kumosql_assets::asset_index::{ingest, AssetIndex, Asker};
//! use std::path::Path;
//! let mut index = AssetIndex::open("assets.json", None).unwrap();
//! ingest::ingest_dataform(&mut index, Path::new("my-project"), None, true, &[]).unwrap();
//! ingest::rescan_references(&mut index).unwrap();
//! let answer = Asker::new(&index, "show", None).readers("sales.orders", Some("90d"), true, true, 0).unwrap();
//! println!("{}", kumosql_assets::answer::render(&answer, 2000));
//! ```

pub mod answers;
pub mod ingest;
pub mod openmetadata;
pub mod principals;
pub mod references;
pub mod rename;
pub mod reports;
pub mod store;

pub use answers::{parse_since, Asker};
pub use ingest::{
    ingest_boundary_spec, ingest_job_records, ingest_notebooks_in_memory, ingest_queries,
    ingest_sql, ingest_workbooks_in_memory, rescan_references_in_memory, IngestError,
};
pub use references::scan_files_in_memory;
pub use rename::{CheckOptions, PlanOptions, RenameError};
pub use store::{table_name, table_name_with, AssetIndex, AssetIndexError, NameOptions, TableName};

use std::path::PathBuf;

/// Where the index lives unless a caller names a file: `asset-index/assets.json` in the KumoSQL
/// data folder.
pub fn default_index_path() -> PathBuf {
    kumosql_core::paths::data_dir()
        .join("asset-index")
        .join("assets.json")
}

/// The sources of an index and the gaps found reading them, as one JSON document (the `sources`
/// command).
pub fn sources_report(index: &AssetIndex) -> serde_json::Value {
    let sources: Vec<serde_json::Value> = index
        .sources()
        .into_iter()
        .map(|s| {
            serde_json::json!({"id": s.id, "kind": s.kind, "location": s.location, "project": s.project,
                               "first_ingested": s.first_ingested, "last_ingested": s.last_ingested,
                               "status": s.status, "summary": s.summary})
        })
        .collect();
    let gaps: Vec<serde_json::Value> = index
        .gaps(&[])
        .into_iter()
        .map(|g| serde_json::json!({"source": g.source, "scope": g.scope, "what": g.what, "reason": g.reason}))
        .collect();
    serde_json::json!({
        "index": index.path.as_ref().map(|p| crate::fsutil::posix(p)),
        "schema_version": index.meta().schema_version,
        "principal_storage": index.meta().principal_storage,
        "tables": index.data.assets.len(),
        "edges": index.data.edges.len(),
        "jobs": index.data.jobs.len(),
        "references": index.data.refs.len(),
        "sources": sources,
        "gaps": gaps,
    })
}
