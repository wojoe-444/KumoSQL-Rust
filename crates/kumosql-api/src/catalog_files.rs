//! Semantic catalogs on disk: `kumosql catalog check` and `kumosql catalog export`.
//!
//! Both read `kumosql/catalog/v1` files and folders and write nothing. The export is printed,
//! never sent: a caller posts it to an OpenMetadata server.

use std::path::PathBuf;

use kumosql_analysis::baseline::GateResult;
use kumosql_assets::semantic_catalog::{
    read_catalog_paths, CatalogError, CatalogFinding, SemanticCatalog,
};
use kumosql_assets::OpenMetadataExport;
use serde::Serialize;

use crate::{display_name, CliError, Command, Envelope, ErrorKind, Output};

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

/// The report of [`catalog_check`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CatalogCheckOutput {
    pub valid: bool,
    pub findings: Vec<CatalogFinding>,
    /// What the files hold together; absent when they cannot be merged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counts: Option<CatalogCounts>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<GateResult>,
}

/// `kumosql catalog check`: whether catalog files, merged, are a valid catalog: unique names,
/// and no reference to a domain, a glossary term or a metric that is not there.
pub fn catalog_check(
    paths: &[PathBuf],
    fail_on_findings: bool,
) -> Result<Envelope<CatalogCheckOutput>, CliError> {
    let (findings, counts) = match read(paths)? {
        Ok(catalog) => (
            catalog.validate(),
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
pub(crate) fn run_check(paths: &[PathBuf], fail_on_findings: bool, pretty: bool) -> Output {
    match catalog_check(paths, fail_on_findings) {
        Ok(document) => {
            let failed = crate::gates::failures(&document.report.gates);
            crate::gates::trip(Output::document(Ok(document), pretty), &failed)
        }
        Err(error) => Output::error(&error, pretty),
    }
}
