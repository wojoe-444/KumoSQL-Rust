//! Convert saved OpenMetadata entity and lineage responses to report dependencies.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use serde::Deserialize;
use serde_json::Value;

use super::reports::{
    CatalogEntity, ColumnCoverage, ReportAsset, ReportColumn, ReportDependencies, ReportDependency,
    ReportProvenance,
};
use super::AssetIndexError;

/// Individual saved entity and lineage GET response objects, grouped by the caller.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OpenMetadataRecords {
    pub dashboards: Vec<Value>,
    pub data_models: Vec<Value>,
    pub pipelines: Vec<Value>,
    pub lineage: Vec<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entity {
    id: String,
    #[serde(rename = "type")]
    kind: Option<String>,
    name: Option<String>,
    display_name: Option<String>,
    fully_qualified_name: Option<String>,
    data_models: Option<Vec<Entity>>,
    #[serde(default)]
    deleted: bool,
}

impl Entity {
    fn kind(&self) -> &str {
        self.kind.as_deref().unwrap_or_default()
    }

    fn identity(&self) -> CatalogEntity {
        CatalogEntity {
            id: self.id.clone(),
            kind: self.kind().to_string(),
            qualified_name: self.fully_qualified_name.clone(),
        }
    }

    fn asset(&self) -> Option<ReportAsset> {
        let kind = match self.kind() {
            "dashboard" => "dashboard",
            "dashboardDataModel" => "data_model",
            "pipeline" => "pipeline",
            _ => return None,
        };
        Some(ReportAsset {
            id: self.id.clone(),
            kind: kind.into(),
            name: self
                .display_name
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or(self.name.as_deref().filter(|s| !s.trim().is_empty()))
                .or(self.fully_qualified_name.as_deref())
                .unwrap_or(&self.id)
                .to_string(),
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Lineage {
    entity: Entity,
    nodes: Option<Vec<Entity>>,
    upstream_edges: Option<Vec<Edge>>,
    downstream_edges: Option<Vec<Edge>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Edge {
    from_entity: String,
    to_entity: String,
    lineage_details: Option<Details>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Details {
    pipeline: Option<Entity>,
    columns_lineage: Option<Vec<ColumnMapping>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ColumnMapping {
    from_columns: Option<Vec<String>>,
}

fn decode<'a, T: Deserialize<'a>>(value: &'a Value, kind: &str) -> Result<T, AssetIndexError> {
    T::deserialize(value).map_err(|_| AssetIndexError(format!("invalid saved OpenMetadata {kind}")))
}

fn remember(
    entities: &mut BTreeMap<String, Entity>,
    mut entity: Entity,
    expected: Option<&str>,
) -> Result<(), AssetIndexError> {
    if entity.id.trim().is_empty() {
        return Err(AssetIndexError(
            "a saved OpenMetadata entity needs an id".into(),
        ));
    }
    if let Some(expected) = expected {
        if entity.kind.as_deref().is_some_and(|kind| kind != expected) {
            return Err(AssetIndexError(format!(
                "expected an OpenMetadata {expected} entity"
            )));
        }
        entity.kind = Some(expected.into());
    }
    if entity.kind().is_empty() {
        return Err(AssetIndexError(
            "a saved OpenMetadata reference needs a type".into(),
        ));
    }
    match entities.entry(entity.id.clone()) {
        std::collections::btree_map::Entry::Vacant(entry) => {
            entry.insert(entity);
        }
        std::collections::btree_map::Entry::Occupied(mut entry) => {
            let saved = entry.get_mut();
            if saved.kind != entity.kind
                || saved
                    .fully_qualified_name
                    .as_ref()
                    .zip(entity.fully_qualified_name.as_ref())
                    .is_some_and(|(a, b)| a != b)
            {
                return Err(AssetIndexError(format!(
                    "conflicting saved OpenMetadata identity for entity {}",
                    saved.id
                )));
            }
            saved.name = saved.name.take().or(entity.name);
            saved.display_name = saved.display_name.take().or(entity.display_name);
            saved.fully_qualified_name = saved
                .fully_qualified_name
                .take()
                .or(entity.fully_qualified_name);
            saved.deleted |= entity.deleted;
        }
    }
    Ok(())
}

fn entity<'a>(
    entities: &'a BTreeMap<String, Entity>,
    id: &str,
) -> Result<&'a Entity, AssetIndexError> {
    entities.get(id).ok_or_else(|| {
        AssetIndexError(format!(
            "OpenMetadata lineage references entity {id} without a saved identity"
        ))
    })
}

/// Convert saved records. `table_map` maps exact OpenMetadata table fully qualified names to
/// fully qualified warehouse names. An unmapped participating table is an error. All inputs are
/// local and any SQL in the saved responses is ignored.
pub fn import_openmetadata(
    records: &OpenMetadataRecords,
    table_map: &BTreeMap<String, String>,
    source: &str,
    captured_on: NaiveDate,
) -> Result<ReportDependencies, AssetIndexError> {
    let (found, unmapped) = import_mapped_openmetadata(records, table_map, source, captured_on)?;
    match unmapped.first() {
        None => Ok(found),
        Some(catalog) => Err(AssetIndexError(format!(
            "no warehouse table mapping for OpenMetadata table {catalog}"
        ))),
    }
}

/// [`import_openmetadata`] that leaves out the reads of tables without a mapping and returns
/// the catalog names of those tables, so a caller can ask for all of them at once.
pub fn import_mapped_openmetadata(
    records: &OpenMetadataRecords,
    table_map: &BTreeMap<String, String>,
    source: &str,
    captured_on: NaiveDate,
) -> Result<(ReportDependencies, BTreeSet<String>), AssetIndexError> {
    let mut unmapped = BTreeSet::new();
    let mut entities = BTreeMap::new();
    let mut model_dashboards = BTreeSet::new();
    for (kind, records) in [
        ("dashboard", &records.dashboards),
        ("dashboardDataModel", &records.data_models),
        ("pipeline", &records.pipelines),
    ] {
        for record in records {
            let mut root: Entity = decode(record, kind)?;
            if kind == "dashboard" {
                for model in root.data_models.take().into_iter().flatten() {
                    model_dashboards.insert((model.id.clone(), root.id.clone()));
                    remember(&mut entities, model, Some("dashboardDataModel"))?;
                }
            }
            remember(&mut entities, root, Some(kind))?;
        }
    }
    let mut edges = Vec::new();
    for record in &records.lineage {
        let graph: Lineage = decode(record, "lineage response")?;
        remember(&mut entities, graph.entity, None)?;
        for node in graph.nodes.into_iter().flatten() {
            remember(&mut entities, node, None)?;
        }
        for mut edge in graph
            .upstream_edges
            .into_iter()
            .flatten()
            .chain(graph.downstream_edges.into_iter().flatten())
        {
            let pipeline = edge
                .lineage_details
                .as_mut()
                .and_then(|d| d.pipeline.take());
            let pipeline_id = pipeline.as_ref().map(|entity| entity.id.clone());
            if let Some(pipeline) = pipeline {
                remember(&mut entities, pipeline, Some("pipeline"))?;
            }
            edges.push((edge, pipeline_id));
        }
    }

    let mut dependencies = Vec::new();
    let mut model_reads = BTreeMap::<_, BTreeSet<_>>::new();
    for (edge, pipeline_id) in &edges {
        let from = entity(&entities, &edge.from_entity)?;
        let to = entity(&entities, &edge.to_entity)?;
        if from.deleted || to.deleted {
            continue;
        }
        if from.kind() == "dashboardDataModel" && to.kind() == "dashboard" {
            model_dashboards.insert((from.id.clone(), to.id.clone()));
        }
        if from.kind() != "table" {
            continue;
        }
        let reader = if to.kind() == "table" {
            pipeline_id.as_ref().map(|id| &entities[id])
        } else if to.asset().is_some() {
            Some(to)
        } else {
            None
        };
        let Some(reader) = reader.filter(|entity| !entity.deleted) else {
            continue;
        };
        if reader.kind() == "dashboardDataModel" {
            model_reads
                .entry(reader.id.clone())
                .or_default()
                .insert(from.id.clone());
        }
        let prefix = from
            .fully_qualified_name
            .as_ref()
            .map(|name| format!("{name}."));
        let columns: Vec<_> = edge
            .lineage_details
            .iter()
            .flat_map(|detail| detail.columns_lineage.iter().flatten())
            .flat_map(|mapping| mapping.from_columns.iter().flatten())
            .filter_map(|name| name.strip_prefix(prefix.as_deref()?))
            .map(|name| ReportColumn {
                name: name.into(),
                role: None,
            })
            .collect();
        dependencies.extend(declaration(
            reader,
            from,
            to,
            columns,
            table_map,
            source,
            captured_on,
            &mut unmapped,
        )?);
    }
    for (model_id, dashboard_id) in model_dashboards {
        let model = entity(&entities, &model_id)?;
        let dashboard = entity(&entities, &dashboard_id)?;
        if model.deleted || dashboard.deleted {
            continue;
        }
        for table_id in model_reads.get(&model_id).into_iter().flatten() {
            // Lineage into the data model does not identify which model columns the dashboard uses.
            dependencies.extend(declaration(
                dashboard,
                &entities[table_id],
                model,
                Vec::new(),
                table_map,
                source,
                captured_on,
                &mut unmapped,
            )?);
        }
    }
    let found =
        ReportDependencies::new(dependencies).map_err(|e| AssetIndexError(e.to_string()))?;
    Ok((found, unmapped))
}

/// The read of `table` by `reader`, or `None` when the table has no mapping.
#[allow(clippy::too_many_arguments)]
fn declaration(
    reader: &Entity,
    table: &Entity,
    other: &Entity,
    columns: Vec<ReportColumn>,
    table_map: &BTreeMap<String, String>,
    source: &str,
    captured_on: NaiveDate,
    unmapped: &mut BTreeSet<String>,
) -> Result<Option<ReportDependency>, AssetIndexError> {
    let catalog = table.fully_qualified_name.as_ref().ok_or_else(|| {
        AssetIndexError(format!(
            "OpenMetadata table {} needs a saved fullyQualifiedName",
            table.id
        ))
    })?;
    let Some(warehouse) = table_map.get(catalog) else {
        unmapped.insert(catalog.clone());
        return Ok(None);
    };
    let coverage = if columns.is_empty() {
        ColumnCoverage::Unknown
    } else {
        ColumnCoverage::Partial
    };
    Ok(Some(ReportDependency {
        asset: reader.asset().expect("the reader is a supported entity"),
        table: warehouse.clone(),
        coverage,
        columns,
        provenance: ReportProvenance {
            source: source.to_string(),
            captured_on,
            catalog_entities: vec![reader.identity(), table.identity(), other.identity()],
        },
    }))
}
