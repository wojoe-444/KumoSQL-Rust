//! Semantic catalogs on disk: `kumosql catalog check` and `kumosql catalog export`.
//!
//! Both read `kumosql/catalog/v1` files and folders and write nothing. The export is printed,
//! never sent: a caller posts it to an OpenMetadata server.

use std::collections::BTreeSet;
use std::path::PathBuf;

use kumosql_analysis::baseline::GateResult;
use kumosql_assets::semantic_catalog::{
    read_catalog_paths, CatalogError, CatalogFinding, CatalogFindingKind, SemanticCatalog,
};
use kumosql_assets::OpenMetadataExport;
use kumosql_pipeline::actions::{read_gaps, ActionUnknown};
use kumosql_pipeline::malloy_model::{read_malloy_dir_ignoring, MalloyUnknown};
use serde::Serialize;

use crate::project_scan::{configured_malloy_ignore, load_project_and_views};
use crate::{display_name, require_dir, CliError, Command, Envelope, ErrorKind, Output};

fn bad_input(message: impl Into<String>) -> CliError {
    CliError::new(ErrorKind::BadInput, message)
}

/// The catalog all of `paths` make together, or the findings that keep them from being merged.
fn read(paths: &[PathBuf]) -> Result<Result<SemanticCatalog, Vec<CatalogFinding>>, CliError> {
    if paths.is_empty() {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "give at least one catalog file or folder",
        ));
    }
    for path in paths {
        if !path.exists() {
            return Err(CliError::new(
                ErrorKind::NotFound,
                format!("the catalog {} does not exist", display_name(path)),
            ));
        }
    }
    let last = |path: &str| path.rsplit('/').next().unwrap_or_default().to_string();
    match read_catalog_paths(paths) {
        Ok(catalog) => Ok(Ok(catalog)),
        Err(CatalogError::Validation(findings)) => Ok(Err(findings)),
        Err(CatalogError::Io { path, .. }) => Err(CliError::new(
            ErrorKind::NotReadable,
            format!("the catalog {} could not be read", last(&path)),
        )),
        Err(CatalogError::UnsupportedExtension { path }) => Err(bad_input(format!(
            "the catalog {} is not a .yaml, .yml or .json file",
            last(&path)
        ))),
        // The parser's message can quote the document.
        Err(CatalogError::Parse { format, .. }) => Err(bad_input(format!(
            "a catalog is not a valid kumosql/catalog/v1 {format} document: check each file's keys and types"
        ))),
        Err(_) => Err(bad_input(
            "a catalog is not a kumosql/catalog/v1 document (its schema key says otherwise)",
        )),
    }
}

/// How many entries of each kind a catalog holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CatalogCounts {
    pub domains: usize,
    pub metrics: usize,
    pub tables: usize,
    pub glossary: usize,
    pub dashboards: usize,
    pub column_descriptions: usize,
    pub measure_descriptions: usize,
    pub metric_groups: usize,
    pub pipelines: usize,
    pub data_products: usize,
}

/// What the names in a catalog are compared with.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatalogSources {
    /// Folders of `.malloy` files: every `source_ref` must be one of their measures, or a column
    /// of `project`.
    pub malloy: Vec<PathBuf>,
    /// A Dataform project folder: every table of the catalog must be one of its tables or declared
    /// sources.
    pub project: Option<PathBuf>,
    /// A compiled Dataform graph for `project` (see [`crate::Request::Actions`]).
    pub compiled: Option<PathBuf>,
    /// The columns of the declared sources of `project`.
    pub schema: Option<PathBuf>,
}

/// What the names in the catalog were compared with.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct CatalogSourcesRead {
    /// What was compared: `source_refs`, `tables`.
    pub checked: Vec<&'static str>,
    /// Measures of the Malloy sources.
    pub measures: usize,
    /// Tables and declared sources of the project.
    pub tables: usize,
    /// References to a column of a project table whose columns are not all known, when no Malloy
    /// source has the name of the table.
    pub not_checked: Vec<String>,
    /// Malloy files and fields that could not be read: a measure in one is reported as missing.
    pub malloy_not_read: Vec<MalloyUnknown>,
    /// Files of the project that could not be read: a table in one is reported as missing.
    pub unread: Vec<ActionUnknown>,
}

/// The findings of `catalog` against `sources`, those of the catalog alone first.
fn compare(
    catalog: &SemanticCatalog,
    sources: &CatalogSources,
) -> Result<(Vec<CatalogFinding>, CatalogSourcesRead), CliError> {
    let mut read = CatalogSourcesRead::default();
    let (mut refs, mut models) = (BTreeSet::new(), BTreeSet::new());
    for folder in &sources.malloy {
        require_dir(folder, "Malloy folder")?;
        let mut model = read_malloy_dir_ignoring(folder, &configured_malloy_ignore());
        for source in &model.sources {
            models.insert(source.name.clone());
            for measure in &source.measures {
                refs.insert(format!("{}.{}", source.name, measure.name));
            }
        }
        read.malloy_not_read.append(&mut model.unknown);
    }
    read.measures = refs.len();
    if !sources.malloy.is_empty() {
        read.checked.push("source_refs");
    }
    let mut tables = BTreeSet::new();
    if let Some(folder) = &sources.project {
        let schema = crate::load_schema(sources.schema.as_deref())?;
        let pipeline =
            load_project_and_views(folder, schema.as_ref(), sources.compiled.as_deref())?;
        read.checked.push("tables");
        read.tables = pipeline.models.len() + pipeline.sources.len();
        read.unread = read_gaps(&pipeline);
        let known = |name: &str| {
            pipeline
                .resolve(name)
                .filter(|k| pipeline.models.contains_key(k) || pipeline.sources.contains_key(k))
        };
        for table in &catalog.tables {
            if known(&table.name).is_some() {
                tables.insert(table.name.clone());
            }
        }
        let metrics = catalog.metrics.iter().map(|m| &m.source_ref);
        let named: BTreeSet<&String> = metrics
            .chain(catalog.measure_descriptions.iter().map(|m| &m.source_ref))
            .filter(|_| !sources.malloy.is_empty())
            .collect();
        for reference in named {
            let Some((table, column)) = reference.rsplit_once('.') else {
                continue;
            };
            let Some(key) = known(table).filter(|_| !refs.contains(reference)) else {
                continue;
            };
            let columns = pipeline.output_columns(&key);
            if columns.iter().any(|c| c.eq_ignore_ascii_case(column)) {
                refs.insert(reference.clone());
            } else if !models.contains(table)
                && (columns.is_empty() || columns.iter().any(|c| c.contains('*')))
            {
                read.not_checked.push(reference.clone());
                refs.insert(reference.clone());
            }
        }
    }
    let mut findings = catalog.check_against_sources(&refs, &tables);
    findings.retain(|finding| match finding.kind {
        CatalogFindingKind::MissingSourceRef => !sources.malloy.is_empty(),
        CatalogFindingKind::MissingTable => sources.project.is_some(),
        _ => true,
    });
    Ok((findings, read))
}

/// The report of [`catalog_check`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CatalogCheckOutput {
    pub valid: bool,
    pub findings: Vec<CatalogFinding>,
    /// What the files hold together; absent when they cannot be merged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counts: Option<CatalogCounts>,
    /// With Malloy folders or a project, and a catalog whose files can be merged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sources: Option<CatalogSourcesRead>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<GateResult>,
}

/// `kumosql catalog check`: whether catalog files, merged, are a valid catalog: unique names,
/// and no reference to a domain, a glossary term or a metric that is not there. With `sources`,
/// also whether its measures and tables exist.
pub fn catalog_check(
    paths: &[PathBuf],
    sources: &CatalogSources,
    fail_on_findings: bool,
) -> Result<Envelope<CatalogCheckOutput>, CliError> {
    if sources.project.is_none() && (sources.compiled.is_some() || sources.schema.is_some()) {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "--compiled and --schema need --project",
        ));
    }
    let mut compared = None;
    let (findings, counts) = match read(paths)? {
        Ok(catalog) => (
            if sources.malloy.is_empty() && sources.project.is_none() {
                catalog.validate()
            } else {
                let (findings, read) = compare(&catalog, sources)?;
                compared = Some(read);
                findings
            },
            Some(CatalogCounts {
                domains: catalog.domains.len(),
                metrics: catalog.metrics.len(),
                tables: catalog.tables.len(),
                glossary: catalog.glossary.len(),
                dashboards: catalog.dashboards.len(),
                column_descriptions: catalog.column_descriptions.len(),
                measure_descriptions: catalog.measure_descriptions.len(),
                metric_groups: catalog.metric_groups.len(),
                pipelines: catalog.pipelines.len(),
                data_products: catalog.data_products.len(),
            }),
        ),
        Err(findings) => (findings, None),
    };
    let gates = fail_on_findings
        .then(|| GateResult {
            gate: "findings".into(),
            passed: findings.is_empty(),
            measured: findings.len() as f64,
            threshold: 0.0,
            offenders: Vec::new(),
            message: format!("{} finding(s) in the catalog", findings.len()),
        })
        .into_iter()
        .collect();
    Ok(Envelope::new(
        Command::CatalogCheck,
        CatalogCheckOutput {
            valid: findings.is_empty(),
            findings,
            counts,
            sources: compared,
            gates,
        },
    ))
}

/// The report of [`catalog_export`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CatalogExportOutput {
    /// The format written: `openmetadata`.
    pub target: &'static str,
    /// The entities by kind, each list in the order of its names.
    pub export: OpenMetadataExport,
}

/// `kumosql catalog export`: a valid catalog as OpenMetadata entities. Entity ids are derived
/// from the names, so the same catalog always gives the same document.
pub fn catalog_export(paths: &[PathBuf]) -> Result<Envelope<CatalogExportOutput>, CliError> {
    let refused = |count: usize| {
        bad_input(format!(
            "the catalog has {count} finding(s) and is not exported; kumosql catalog check lists them"
        ))
    };
    let catalog = read(paths)?.map_err(|findings| refused(findings.len()))?;
    let export = kumosql_assets::export_openmetadata(&catalog).map_err(|error| match error {
        CatalogError::Validation(findings) => refused(findings.len()),
        _ => CliError::internal("the catalog could not be exported"),
    })?;
    Ok(Envelope::new(
        Command::CatalogExport,
        CatalogExportOutput {
            target: "openmetadata",
            export,
        },
    ))
}

/// [`catalog_check`] with the exit status of its gate.
pub(crate) fn run_check(
    paths: &[PathBuf],
    sources: &CatalogSources,
    fail_on_findings: bool,
    pretty: bool,
) -> Output {
    match catalog_check(paths, sources, fail_on_findings) {
        Ok(document) => {
            let failed = crate::gates::failures(&document.report.gates);
            crate::gates::trip(Output::document(Ok(document), pretty), &failed)
        }
        Err(error) => Output::error(&error, pretty),
    }
}
