//! Persist structured report declarations as declared reads in the asset index.

use std::collections::BTreeMap;

use serde_json::{json, Map};

pub use kumosql_pipeline::boundary::reports::{
    CatalogEntity, ColumnCoverage, ColumnRole, ReportAsset, ReportColumn, ReportDependencies,
    ReportDependency, ReportEffect, ReportImpact, ReportProvenance,
};

use super::store::{table_name, AssetIndex, AssetIndexError, EdgeRow};

const SOURCE_KIND: &str = "report_dependencies";
const DETAIL_KEY: &str = "report_dependencies";

impl AssetIndex {
    /// Replace one report snapshot. Distinct snapshots can contribute evidence about the same
    /// asset and table. Reimporting a snapshot neither duplicates its reads nor preserves removed
    /// declarations. A file-backed index commits atomically using its existing write safeguards.
    pub fn import_report_dependencies(
        &mut self,
        snapshot_id: &str,
        reports: &ReportDependencies,
    ) -> Result<(), AssetIndexError> {
        self.writable()?;
        if snapshot_id.trim().is_empty() || snapshot_id.chars().any(char::is_control) {
            return Err(AssetIndexError("a report snapshot needs an id".into()));
        }
        let source = format!("{SOURCE_KIND}:{snapshot_id}");
        if self
            .data
            .sources
            .get(&source)
            .is_some_and(|row| row.kind != SOURCE_KIND)
        {
            return Err(AssetIndexError(
                "the report snapshot id is already in use".into(),
            ));
        }

        let mut next = self.clone();
        next.clear_code_rows(&source)?;
        let when = chrono::Utc::now().to_rfc3339();
        next.upsert_source(&source, SOURCE_KIND, "", Map::new(), "", &when)?;
        let mut groups = BTreeMap::<_, Vec<&ReportDependency>>::new();
        for read in reports.declarations() {
            let table = table_name(&read.table)
                .ok_or_else(|| AssetIndexError("a report table cannot be indexed".into()))?;
            let key = next.add_asset(&table)?;
            groups
                .entry((key, &read.asset.kind, &read.asset.id))
                .or_default()
                .push(read);
        }
        for ((table, kind, actor), reads) in groups {
            let mut dates = reads.iter().map(|r| r.provenance.captured_on);
            let first_date = dates.next().expect("a group has a declaration");
            let (first, last) = dates.fold((first_date, first_date), |(first, last), date| {
                (first.min(date), last.max(date))
            });
            let details = serde_json::to_value(&reads)
                .map_err(|_| AssetIndexError("report declarations could not be encoded".into()))?;
            next.add_edge(EdgeRow {
                relation: "reads".into(),
                asset: table,
                actor_kind: kind.clone(),
                actor: actor.clone(),
                origin: "declared".into(),
                source: source.clone(),
                first_seen: first.to_string(),
                last_seen: last.to_string(),
                confidence: "medium".into(),
                count: 1,
                detail: Map::from_iter([(DETAIL_KEY.into(), details)]),
                ..EdgeRow::default()
            })?;
        }
        next.finish_source(
            &source,
            "ok",
            Map::from_iter([("declarations".into(), json!(reports.declarations().len()))]),
        )?;
        next.commit()?;
        *self = next;
        Ok(())
    }

    /// Recover the evidence from indexed report snapshots for pipeline change-impact analysis.
    pub fn report_dependencies(&self) -> Result<ReportDependencies, AssetIndexError> {
        let mut declarations = Vec::new();
        for edge in self.data.edges.values().filter(|edge| {
            self.data
                .sources
                .get(&edge.source)
                .is_some_and(|row| row.kind == SOURCE_KIND)
        }) {
            let rows = edge.detail.get(DETAIL_KEY).ok_or_else(|| {
                AssetIndexError("an indexed report read has no declarations".into())
            })?;
            let rows: Vec<ReportDependency> =
                serde_json::from_value(rows.clone()).map_err(|_| {
                    AssetIndexError("an indexed report read has invalid declarations".into())
                })?;
            declarations.extend(rows);
        }
        ReportDependencies::new(declarations).map_err(|e| AssetIndexError(e.to_string()))
    }
}
