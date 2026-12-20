//! The loaded project as the library checks see it.
//!
//! The checks of `kumosql-types`, `kumosql-pipeline` and `kumosql-assets` read a project through
//! small traits and hooks so they do not depend on the analysis crate. This module fills them from
//! one [`Project`], each computed once per loaded project:
//!
//! * [`ProjectProfiles`]: the table profiles for the definition conflicts
//!   ([`kumosql_pipeline::definition_conflicts::Profiles`]);
//! * [`ratio_context`]: the pipeline with its table profiles and stated grains for the ratio check
//!   ([`kumosql_types::ratio_check::RatioContext`]);
//! * [`partitioning`]: how a table is partitioned, from the schema snapshot, the model's Dataform
//!   config and the saved BigQuery table metadata ([`kumosql_types::partition_pruning::combine`]);
//! * [`definition_report`]: the definition conflicts of the project and its `--malloy` folders;
//! * [`project_assets`]: an asset index built in memory from the project's code;
//! * [`saved_catalog`]: the saved BigQuery catalog of the data folder, read without a network.
//!
//! Nothing here writes a file or reaches a network.

use std::collections::BTreeMap;
use std::sync::Arc;

use kumosql_analysis::table_profile::{profile_query, Grain, TableProfile};
use kumosql_assets::asset_index::{ingest, AssetIndex};
use kumosql_pipeline::definition_conflicts::{
    self, AttributeProfile, MalloyFolders, Profiles, Report, TableProfileFacts,
};
use kumosql_pipeline::ratios::{PipelineRatios, ProfileHooks};
use kumosql_sql::ast::Query;
use kumosql_types::partition_pruning::{self, Partitioning};
use kumosql_types::ratio_check::TableRead;
use serde_json::Value;

use crate::project::{Inputs, Project};

/// The saved BigQuery catalog in the data folder, for reading only: its transport answers
/// nothing, so no call ever leaves the machine.
pub fn saved_catalog(inputs: &Inputs) -> kumosql_bq::Catalog {
    let dir = inputs.data_dir();
    kumosql_bq::Catalog::new(
        Arc::new(kumosql_bq::MockTransport::default()),
        Arc::new(String::new()),
        kumosql_bq::StateStore::at(dir.join("state.json")),
        kumosql_bq::CatalogOptions::default()
            .with_cache_path(dir.join(kumosql_bq::catalog::CACHE_FILE_NAME)),
    )
}

/// What one row of a table is, in words (`customer_id, day`, `single row`), when known.
pub fn grain_text(grain: &Grain) -> Option<String> {
    grain.known().then(|| {
        if grain.keys.is_empty() {
            "single row".to_string()
        } else {
            grain.keys.join(", ")
        }
    })
}

fn known_meaning(a: &kumosql_analysis::table_profile::AttributeMeaning) -> Option<String> {
    (a.status == "known").then(|| a.meaning.clone()).flatten()
}

fn facts_of(profile: &TableProfile) -> TableProfileFacts {
    TableProfileFacts {
        attributes: profile
            .attributes
            .iter()
            .map(|a| AttributeProfile {
                column: a.column.clone(),
                meaning: known_meaning(a),
                reason: a.reason.clone(),
                transform: a.transform.clone().unwrap_or_default(),
            })
            .collect(),
        filters: profile.row_scope.filters.clone(),
        grain: grain_text(&profile.grain),
    }
}

/// The project's table profiles as the definition conflicts read them.
pub struct ProjectProfiles<'p>(pub &'p Project);

impl Profiles for ProjectProfiles<'_> {
    fn model(&self, key: &str) -> Option<TableProfileFacts> {
        self.0.profile_of(key).as_ref().map(facts_of)
    }

    fn queries(&self, queries: &BTreeMap<String, String>) -> BTreeMap<String, TableProfileFacts> {
        let declared = self.0.declared_grain();
        queries
            .iter()
            .map(|(key, sql)| {
                (
                    key.clone(),
                    facts_of(&profile_query(&self.0.pipeline, sql, declared)),
                )
            })
            .collect()
    }
}

fn table_read(label: String, profile: &TableProfile) -> TableRead {
    TableRead {
        label,
        meanings: profile
            .attributes
            .iter()
            .map(|a| (a.column.clone(), known_meaning(a)))
            .collect(),
        grain: profile.grain.known().then(|| profile.grain.keys.clone()),
    }
}

/// The pipeline as the ratio check sees it, with the table profiles (column meanings, derived
/// grains) and the stated grains of sources.
pub fn ratio_context(p: &Project) -> PipelineRatios<'_> {
    let hooks = ProfileHooks {
        profile: Some(Box::new(move |key: &str| {
            p.profiles()
                .get(key)
                .map(|profile| table_read(kumosql_types::ratio_check::short(key), profile))
        })),
        profile_query: Some(Box::new(move |query: &Query| {
            let sql = kumosql_sql::printer::query_to_sql(query);
            let profile = profile_query(&p.pipeline, &sql, p.declared_grain());
            Some(table_read("a query".into(), &profile))
        })),
        source_grain: Some(Box::new(move |key: &str| {
            p.grain_claim(key)
                .map(|claim| claim.keys.clone())
                .or_else(|| {
                    p.pipeline
                        .source_unique_keys
                        .get(key)
                        .and_then(|keys| keys.first().cloned())
                })
        })),
    };
    PipelineRatios::with_hooks(&p.pipeline, hooks)
}

/// The partitioning the saved BigQuery table metadata gives each table, by lower-case full name.
fn saved_partitionings(p: &Project) -> Arc<BTreeMap<String, kumosql_bq::TablePartitioning>> {
    p.memo("saved_partitionings", || {
        if !p.load_saved_profiles_and_equivalences {
            return BTreeMap::new();
        }
        let mut found = BTreeMap::new();
        for (project, dataset, table, data) in saved_catalog(&p.inputs).saved_tables() {
            if let Some(layout) = kumosql_bq::partitioning_of(&data) {
                found.insert(
                    format!("{project}.{dataset}.{table}").to_lowercase(),
                    layout,
                );
            }
        }
        found
    })
}

/// How table `key` is partitioned, as far as the schema snapshot, the model's Dataform config
/// (`partitionBy`, `requirePartitionFilter`) and the saved table metadata say; `None` when none of
/// them does, or when they disagree. Never guessed.
pub fn partitioning(p: &Project, key: &str) -> Option<Partitioning> {
    let (snapshot, says) = match p.snapshot_columns(key) {
        Some(rows) => {
            let rows: Vec<(String, String, Option<bool>, Option<bool>)> = rows
                .iter()
                .map(|r| {
                    (
                        r.column.clone(),
                        r.data_type.clone(),
                        r.is_partitioning,
                        r.require_partition_filter,
                    )
                })
                .collect();
            partition_pruning::snapshot_partitioning(&rows)
        }
        None => (None, false),
    };
    let config = kumosql_pipeline::project_checks::config_partitioning(&p.pipeline, key);
    let saved = saved_partitionings(p);
    let catalog = [p.physical_name(key), key.to_string()]
        .iter()
        .find_map(|name| saved.get(&name.to_lowercase()))
        .and_then(|layout| partition_pruning::catalog_partitioning(Some(layout)));
    partition_pruning::combine(snapshot, says, config, catalog)
}

/// How a table outside the project (`name` as a query spells it) is partitioned, from the saved
/// BigQuery table metadata alone; `None` when it is not saved.
pub fn saved_partitioning(p: &Project, name: &str) -> Option<Partitioning> {
    let saved = saved_partitionings(p);
    let folded = name.replace('`', "").to_lowercase();
    let mut names = vec![folded.clone()];
    if folded.split('.').count() == 2 && !p.pipeline.default_project.is_empty() {
        names.push(format!(
            "{}.{folded}",
            p.pipeline.default_project.to_lowercase()
        ));
    }
    names
        .iter()
        .find_map(|n| saved.get(n))
        .and_then(|layout| partition_pruning::catalog_partitioning(Some(layout)))
}

/// The sources of the `--malloy` folders and what could not be read, read once.
pub fn malloy_sources(p: &Project) -> Arc<MalloyFolders> {
    p.memo("malloy_sources", || {
        let folders: Vec<&std::path::Path> =
            p.settings.malloy.iter().map(|f| f.as_path()).collect();
        if folders.is_empty() {
            return (Vec::new(), Vec::new());
        }
        definition_conflicts::read_malloy_folders(&folders)
    })
}

/// The saved crosswalk entries of the data folder, as JSON.
pub fn saved_equivalences(p: &Project) -> Arc<Vec<Value>> {
    p.memo("saved_equivalences", || {
        if !p.load_saved_profiles_and_equivalences {
            return Vec::new();
        }
        kumosql_analysis::equivalences::load_all(&p.inputs.data_dir())
            .iter()
            .map(|e| e.to_json())
            .collect()
    })
}

/// Definitions of a project and `(what, reason)` for what could not be read.
pub type Definitions = (Vec<definition_conflicts::Definition>, Vec<(String, String)>);

/// Every definition of the project and its Malloy fields, and what could not be read.
pub fn definitions(p: &Project) -> Arc<Definitions> {
    p.memo("definition_conflicts_definitions", || {
        let profiles = ProjectProfiles(p);
        let mut found = definition_conflicts::model_definitions(&p.pipeline, &profiles);
        let malloy = malloy_sources(p);
        found.extend(definition_conflicts::malloy_definitions(
            &p.pipeline,
            &malloy.0,
            &profiles,
        ));
        (found, malloy.1.clone())
    })
}

/// The definition conflicts concerning the given output columns of one model, without profiling
/// models that do not output any of those column names.
pub fn definition_report_for(p: &Project, columns: &[String]) -> Report {
    let terms: std::collections::BTreeSet<String> = columns
        .iter()
        .filter_map(|c| {
            let term = definition_conflicts::term_of(c, false);
            (!definition_conflicts::is_key_like(c) && !definition_conflicts::is_key_like(&term))
                .then_some(term)
        })
        .collect();
    if terms.is_empty() {
        return Report::default();
    }
    crate::failure::guarded(|| {
        let profiles = ProjectProfiles(p);
        let mut found = definition_conflicts::model_definitions_for(&p.pipeline, &profiles, &terms);
        let unknown = if p.settings.malloy.is_empty() {
            Vec::new()
        } else {
            let malloy = malloy_sources(p);
            found.extend(definition_conflicts::malloy_definitions(
                &p.pipeline,
                &malloy.0,
                &profiles,
            ));
            malloy.1.clone()
        };
        let options = definition_conflicts::Options {
            equivalences: saved_equivalences(p).to_vec(),
            only: Some(terms.into_iter().collect()),
            ..Default::default()
        };
        definition_conflicts::find_conflicts(found, &options, unknown)
    })
    .unwrap_or_else(|place| Report {
        unknown: vec![(
            "definition conflicts".into(),
            format!("the check stopped (panic at {place})"),
        )],
        ..Report::default()
    })
}

/// The definition conflicts of the loaded project, computed once. Never panics: a failure is one
/// unknown with the place it was raised at.
pub fn definition_report(p: &Project) -> Arc<Report> {
    p.memo("definition_conflicts", || {
        crate::failure::guarded(|| {
            let (found, unknown) = &*definitions(p);
            let options = definition_conflicts::Options {
                equivalences: saved_equivalences(p).to_vec(),
                ..Default::default()
            };
            definition_conflicts::find_conflicts(found.clone(), &options, unknown.clone())
        })
        .unwrap_or_else(|place| Report {
            unknown: vec![(
                "definition conflicts".into(),
                format!("the check stopped (panic at {place})"),
            )],
            ..Report::default()
        })
    })
}

/// An asset index built in memory from the loaded project (its code only: no job history), with
/// the references in its files and docs folders; or why it could not be built.
pub fn project_assets(p: &Project) -> Arc<Result<AssetIndex, String>> {
    p.memo("asset_index", || {
        let mut index = AssetIndex::in_memory();
        ingest::ingest_pipeline(
            &mut index,
            &p.pipeline,
            "dataform",
            p.root(),
            serde_json::Map::new(),
            true,
            &p.settings.docs,
            None,
        )
        .map_err(|e| e.to_string())?;
        if let Some(path) = &p.inputs.boundary {
            ingest::ingest_boundary(&mut index, path).map_err(|e| e.to_string())?;
        }
        ingest::rescan_references(&mut index).map_err(|e| e.to_string())?;
        Ok(index)
    })
}
