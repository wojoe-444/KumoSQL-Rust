//! A project against its written semantic contracts: `fd-contracts`, `stand-ins` and
//! `semantic-coverage`. The MCP tools `check_fd_contracts`, `check_stand_ins` and
//! `semantic_coverage` answer the same questions one page at a time.
//!
//! Each input defaults to the matching `semantic` path of `kumosql.yaml`. Nothing here reads a
//! warehouse or writes a file: check SQL is printed, not run.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use kumosql_analysis::baseline::{GateResult, Offender};
use kumosql_analysis::contract_tables::{ContractTableResolver, TableResolution};
use kumosql_analysis::cube_semantic::load_output_spec;
use kumosql_analysis::semantic_contracts::{
    check_pick_fd_ties, check_stand_in_compliance, entity_fds_to_table_facts,
    fd_contract_consumers, resolve_stand_in_tables, FdConsumer, PickTieFinding,
    StandInComplianceReport,
};
use kumosql_analysis::semantic_coverage::{
    compute_semantic_coverage, load_coverage_profile_json, CatalogDashboardRef,
    CoverageProfileAttachment, SemanticCoverageInput, SemanticCoverageReport,
};
use kumosql_contracts::contract_files::{
    document_shape, read_fd_document, read_stand_in_document, DocumentShape, LoadedFdContract,
};
use kumosql_contracts::fd::FdKind;
use kumosql_contracts::stand_in::StandInContract;
use kumosql_contracts::ContractAssertion;
use kumosql_mcp::tools::semantic_contracts::{
    catalog_to_snapshot, facts_for_written_table, malloy_sources_of, parse_dashboards,
    project_tie_facts, read_catalog, spec_refs, split_contract_docs, MAX_FILE_CONTRACTS,
};
use kumosql_mcp::tools::semantic_files::declared;
use kumosql_prover::schema::TableFactsSpec;
use serde::Serialize;

use crate::gates::count_gate;
use crate::parity_analysis::{bad_args, bad_input};
use crate::project_reports::document;
use crate::stand_ins::read_logical_tables;
use crate::{
    display_name, semantic_files, CliError, Command, Envelope, ErrorKind, FloatArg, JsonInput,
    ProjectReportOutput, ProjectSource,
};

type ProjectResult<T> = Result<Envelope<ProjectReportOutput<T>>, CliError>;

// ------------------------------------------------------------------------- contract documents

/// One contract document of a file.
struct Document {
    file: String,
    text: String,
}

/// The contract documents of `paths` (default: `semantic.contracts`) whose shape `accept` takes,
/// and how many others there were. A named file of no known shape is kept, so that its error is
/// reported.
fn contract_documents(
    paths: &[PathBuf],
    accept: fn(&DocumentShape) -> bool,
) -> Result<(Vec<Document>, usize), CliError> {
    let configured;
    let paths = if paths.is_empty() {
        configured = crate::project_scan::configured_semantic().contracts;
        &configured[..]
    } else {
        paths
    };
    if paths.is_empty() {
        return Err(bad_args(
            "give the contract files with --contracts or semantic.contracts in kumosql.yaml",
        ));
    }
    let mut documents = Vec::new();
    let mut skipped = 0;
    for path in paths {
        let in_folder = path.is_dir();
        for file in semantic_files(std::slice::from_ref(path), "contract")? {
            let text = crate::reduce_keep::read_text(&file, "contract")?;
            let name = display_name(&file);
            let split = split_contract_docs(&name, &text, MAX_FILE_CONTRACTS)
                .map_err(|_| bad_input(format!("the contract file {name} could not be read")))?;
            for text in split {
                let shape = document_shape(&name, &text);
                if accept(&shape) || (shape == DocumentShape::Unknown && !in_folder) {
                    documents.push(Document {
                        file: name.clone(),
                        text,
                    });
                } else {
                    skipped += 1;
                }
            }
        }
    }
    Ok((documents, skipped))
}

/// The logical table names of `paths`, by default those of `semantic.logical_tables`.
fn logical_names(paths: &[PathBuf]) -> Result<Vec<(String, String)>, CliError> {
    if paths.is_empty() {
        read_logical_tables(&crate::project_scan::configured_semantic().logical_tables)
    } else {
        read_logical_tables(paths)
    }
}

/// A document that is not a valid contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContractDocumentError {
    pub file: String,
    pub field: String,
    pub error: String,
}

// ------------------------------------------------------------------------------- fd-contracts

/// The arguments of [`fd_contracts`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct FdContractsArgs {
    /// Contract files or folders. Empty: `semantic.contracts`.
    pub contracts: Vec<PathBuf>,
    /// Files or folders of logical table names. Empty: `semantic.logical_tables`.
    pub logical_tables: Vec<PathBuf>,
    /// Declared keys by table, in the format of `ties --facts`.
    pub facts: Option<JsonInput>,
    /// Fail the `invalid` gate when a document is not a valid contract.
    pub fail_on_invalid: bool,
    /// Fail the `unresolved` gate when a contract names a table the project does not have.
    pub fail_on_unresolved: bool,
    /// Fail the `ties` gate when a `pick` contract is not shown to pick one row.
    pub fail_on_ties: bool,
}

/// Whether the tie-breaker of a `pick` contract always picks the same row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PickTies {
    Deterministic,
    NonDeterministic,
    /// The contract picks by a predicate, which this check does not judge.
    NotChecked,
}

/// The tie check of a `pick` contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FdContractTies {
    pub status: PickTies,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub findings: Vec<PickTieFinding>,
    /// The picking query that was judged. Absent when the pick is not by an order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query_sql: Option<String>,
    /// The keys and `NOT NULL` columns the verdict rests on.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub judged_assuming: Vec<String>,
}

/// The tables of a contract in the project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FdContractTables {
    pub owner: TableResolution,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<TableResolution>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub related_owners: Vec<TableResolution>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub alias_tables: Vec<TableResolution>,
}

/// The check of one related owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RelatedOwnerCheck {
    pub table: String,
    pub sql: String,
}

/// A contract's check as a Dataform assertion, to save in the project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AssertionFile {
    pub name: String,
    /// Such as `fd_customer_name.sqlx`. The usual folder is `definitions/assertions`.
    pub file_name: String,
    /// The text of the file.
    pub source: String,
}

impl From<ContractAssertion> for AssertionFile {
    fn from(assertion: ContractAssertion) -> Self {
        Self {
            name: assertion.name,
            file_name: assertion.file_name,
            source: assertion.source,
        }
    }
}

/// One FD contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FdContractState {
    pub file: String,
    pub id: String,
    pub kind: &'static str,
    pub table: String,
    /// Whether the project has the tables that own the fact.
    pub resolved: bool,
    pub tables: FdContractTables,
    /// For `pick` contracts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ties: Option<FdContractTies>,
    /// Whether `prove` can use it as a functional dependency.
    pub usable_in_proofs: bool,
    /// A read-only query that returns the rows that break the contract.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_sql: Option<String>,
    /// Why there is no `check_sql`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assertion: Option<AssertionFile>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub related_owner_checks: Vec<RelatedOwnerCheck>,
    /// The models that read a dependent column.
    pub consumers: Vec<FdConsumer>,
    /// Models left out because they build one of the tables.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub builders: Vec<String>,
    /// What reading a document without a `schema` header changed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// The report of [`fd_contracts`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FdContractsReport {
    pub contracts: Vec<FdContractState>,
    pub errors: Vec<ContractDocumentError>,
    /// Documents of another kind among the files.
    pub skipped_documents: usize,
    /// What the contracts with `usable_in_proofs` state, by table: the format of `prove --facts`,
    /// which also takes this report. Nothing here checks that they hold.
    pub table_facts: BTreeMap<String, TableFactsSpec>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<GateResult>,
}

/// `kumosql fd-contracts`: check functional dependency contracts against the project.
pub fn fd_contracts(
    project: &ProjectSource<'_>,
    args: &FdContractsArgs,
) -> ProjectResult<FdContractsReport> {
    let (documents, skipped_documents) = contract_documents(&args.contracts, DocumentShape::is_fd)?;
    let logical = logical_names(&args.logical_tables)?;
    let facts = crate::parity_core::parse_table_facts(args.facts.as_ref())?;
    let declared = crate::parity_core::build_prover_schema(project.schema, &facts);
    let declared = (!declared.is_empty()).then_some(declared);
    let pipeline = project.load()?;
    let resolver = ContractTableResolver::new(&pipeline).with_logical_names(logical);
    let keys = project_tie_facts(&pipeline);

    let mut contracts = Vec::new();
    let mut errors = Vec::new();
    let mut stated = Vec::new();
    for Document { file, text } in documents {
        let LoadedFdContract {
            contract,
            shape: _,
            notes,
        } = match read_fd_document(&file, &text) {
            Ok(loaded) => loaded,
            Err(e) => {
                errors.push(ContractDocumentError {
                    file,
                    field: e.field,
                    error: e.message,
                });
                continue;
            }
        };
        let ties = (contract.kind == FdKind::Pick).then(|| {
            let known = facts_for_written_table(&contract, &resolver, &keys);
            match check_pick_fd_ties(&contract, declared.as_ref(), Some(&known)) {
                Ok(found) => FdContractTies {
                    status: if found.unsupported.is_some() {
                        PickTies::NotChecked
                    } else if found.deterministic {
                        PickTies::Deterministic
                    } else {
                        PickTies::NonDeterministic
                    },
                    reason: found.unsupported,
                    findings: found.findings,
                    query_sql: (!found.query_sql.is_empty()).then_some(found.query_sql),
                    judged_assuming: found.judged_assuming,
                },
                Err(e) => FdContractTies {
                    status: PickTies::NonDeterministic,
                    reason: Some(e.to_string()),
                    findings: Vec::new(),
                    query_sql: None,
                    judged_assuming: Vec::new(),
                },
            }
        });
        let found = fd_contract_consumers(&contract, &pipeline, &resolver);
        let checked = found.resolved_contract(&contract);
        if checked.kind == FdKind::Entity {
            stated.push(checked.clone());
        }
        let check = checked.violation_sql();
        contracts.push(FdContractState {
            file,
            kind: contract.kind.as_str(),
            resolved: found.owner.key.is_some()
                && found.source.as_ref().is_none_or(|s| s.key.is_some()),
            ties,
            usable_in_proofs: contract.kind == FdKind::Entity && contract.to_prover_fd().is_ok(),
            check_error: check.as_ref().err().map(|e| e.to_string()),
            check_sql: check.ok(),
            assertion: checked.dataform_assertion(None).ok().map(Into::into),
            related_owner_checks: checked
                .related_owner_checks()
                .unwrap_or_default()
                .into_iter()
                .map(|(table, sql)| RelatedOwnerCheck { table, sql })
                .collect(),
            id: contract.id,
            table: contract.table,
            tables: FdContractTables {
                owner: found.owner,
                source: found.source,
                related_owners: found.related_owners,
                alias_tables: found.alias_tables,
            },
            consumers: found.consumers,
            builders: found.builders,
            notes,
        });
    }

    let mut gates = Vec::new();
    if args.fail_on_invalid {
        gates.push(count_gate(
            "invalid",
            errors.len(),
            "document(s) are not valid contracts",
        ));
    }
    if args.fail_on_unresolved {
        gates.push(count_gate(
            "unresolved",
            contracts.iter().filter(|c| !c.resolved).count(),
            "contract(s) name a table the project does not have",
        ));
    }
    if args.fail_on_ties {
        gates.push(count_gate(
            "ties",
            contracts
                .iter()
                .filter(|c| {
                    c.ties
                        .as_ref()
                        .is_some_and(|t| t.status != PickTies::Deterministic)
                })
                .count(),
            "pick contract(s) are not shown to pick one row",
        ));
    }
    document(
        Command::FdContracts,
        &pipeline,
        FdContractsReport {
            contracts,
            errors,
            skipped_documents,
            // a contract that states no dependency has `usable_in_proofs: false`
            table_facts: entity_fds_to_table_facts(&stated).0,
            gates,
        },
    )
}

// ---------------------------------------------------------------------------------- stand-ins

/// The arguments of [`stand_ins`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct StandInsArgs {
    /// Contract files or folders. Empty: `semantic.contracts`.
    pub contracts: Vec<PathBuf>,
    /// Files or folders of logical table names. Empty: `semantic.logical_tables`.
    pub logical_tables: Vec<PathBuf>,
    pub fail_on_invalid: bool,
    pub fail_on_unresolved: bool,
    /// Fail the `non-compliant` gate when a model reads a column that the canonical table lacks.
    pub fail_on_non_compliant: bool,
    /// Fail the `unknown` gate when a model that reads a stand-in cannot be judged.
    pub fail_on_unknown: bool,
}

/// One table of a stand-in contract in the project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StandInTable {
    pub contract_id: String,
    /// `stand_in` or `canonical`.
    pub side: String,
    #[serde(flatten)]
    pub table: TableResolution,
}

/// What reading an equivalence file changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StandInNote {
    pub contract_id: String,
    pub note: String,
}

/// How to check one stand-in contract on the data. KumoSQL does not run it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StandInCheck {
    pub contract_id: String,
    pub stand_in: String,
    pub canonical: String,
    /// A read-only query that returns the rows that break the contract, each with its key and a
    /// `violation_reason`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_sql: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assertion: Option<AssertionFile>,
    /// Why there is no check.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn stand_in_check(contract: &StandInContract) -> StandInCheck {
    let sql = contract.violation_sql();
    StandInCheck {
        contract_id: contract.id.clone(),
        stand_in: contract.stand_in.clone(),
        canonical: contract.canonical.clone(),
        assertion: contract.dataform_assertion(None).ok().map(Into::into),
        error: sql.as_ref().err().map(|e| e.to_string()),
        check_sql: sql.ok(),
    }
}

/// The report of [`stand_ins`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StandInsReport {
    #[serde(flatten)]
    pub compliance: StandInComplianceReport,
    pub tables: Vec<StandInTable>,
    /// One entry per contract.
    pub checks: Vec<StandInCheck>,
    pub errors: Vec<ContractDocumentError>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<StandInNote>,
    /// Documents of another kind among the files.
    pub skipped_documents: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<GateResult>,
}

/// `kumosql stand-ins`: which readers of a stand-in table could read the canonical table instead.
pub fn stand_ins(
    project: &ProjectSource<'_>,
    args: &StandInsArgs,
) -> ProjectResult<StandInsReport> {
    use kumosql_analysis::semantic_contracts::ConsumerComplianceStatus::{NonCompliant, Unknown};
    let (documents, skipped_documents) =
        contract_documents(&args.contracts, DocumentShape::is_stand_in)?;
    let logical = logical_names(&args.logical_tables)?;
    let pipeline = project.load()?;
    let resolver = ContractTableResolver::new(&pipeline).with_logical_names(logical);

    let mut contracts = Vec::new();
    let mut errors = Vec::new();
    let mut notes = Vec::new();
    for Document { file, text } in documents {
        match read_stand_in_document(&file, &text) {
            Ok(loaded) => {
                for entry in loaded {
                    notes.extend(entry.notes.into_iter().map(|note| StandInNote {
                        contract_id: entry.contract.id.clone(),
                        note,
                    }));
                    contracts.push(entry.contract);
                }
            }
            Err(e) => errors.push(ContractDocumentError {
                file,
                field: e.field,
                error: e.message,
            }),
        }
    }
    let tables: Vec<StandInTable> = resolve_stand_in_tables(&mut contracts, &resolver)
        .into_iter()
        .map(|(contract_id, side, table)| StandInTable {
            contract_id,
            side: side.to_string(),
            table,
        })
        .collect();
    let compliance = check_stand_in_compliance(&contracts, &pipeline);

    let readers = |status| {
        let models: BTreeSet<&str> = compliance
            .findings
            .iter()
            .filter(|f| f.status == status)
            .map(|f| f.consumer_model.as_str())
            .collect();
        models.len()
    };
    let mut gates = Vec::new();
    if args.fail_on_invalid {
        gates.push(count_gate(
            "invalid",
            errors.len() + compliance.invalid_contracts.len(),
            "contract(s) are not valid",
        ));
    }
    if args.fail_on_unresolved {
        gates.push(count_gate(
            "unresolved",
            tables.iter().filter(|t| t.table.key.is_none()).count(),
            "table(s) of contracts are not in the project",
        ));
    }
    if args.fail_on_non_compliant {
        gates.push(count_gate(
            "non-compliant",
            readers(NonCompliant),
            "model(s) read more than the canonical table has",
        ));
    }
    if args.fail_on_unknown {
        gates.push(count_gate(
            "unknown",
            readers(Unknown),
            "model(s) could not be judged",
        ));
    }
    document(
        Command::StandIns,
        &pipeline,
        StandInsReport {
            compliance,
            tables,
            checks: contracts.iter().map(stand_in_check).collect(),
            errors,
            notes,
            skipped_documents,
            gates,
        },
    )
}

// -------------------------------------------------------------------------- semantic-coverage

/// The least share of a layer that must be covered.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CoverageMinimum {
    pub layer: String,
    pub ratio: FloatArg,
}

/// The arguments of [`semantic_coverage`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct SemanticCoverageArgs {
    /// A `.malloy` file or a folder of them. `None`: `semantic.models`.
    pub models: Option<PathBuf>,
    /// Output-spec files or folders. Empty: `semantic.output_specs`.
    pub output_specs: Vec<PathBuf>,
    /// A `kumosql/catalog/v1` file or folder. `None`: `semantic.catalog`.
    pub catalog: Option<PathBuf>,
    /// A JSON or YAML list of dashboards, each `{name, tables, metrics}`.
    pub dashboards: Option<PathBuf>,
    /// A JSON object with `table_counts` and `metrics`, copied into the report.
    pub profile: Option<PathBuf>,
    /// The least ratio per layer.
    pub minimums: Vec<CoverageMinimum>,
    /// Fail the `catalog` gate when the catalog names a table or metric that does not exist.
    pub fail_on_catalog: bool,
}

/// An output spec that could not be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OutputSpecError {
    pub file: String,
    pub error: String,
}

/// The report of [`semantic_coverage`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SemanticCoverageOutput {
    #[serde(flatten)]
    pub coverage: SemanticCoverageReport,
    /// Which optional inputs were read: `models`, `output_specs`, `catalog`, `dashboards`.
    pub inputs: Vec<&'static str>,
    pub output_spec_errors: Vec<OutputSpecError>,
    /// What of the Malloy models could not be read: nothing in it counts as covered.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub malloy_not_read: Vec<crate::CheckMalloyUnknown>,
    /// Files of the output-spec folders that are not output specs.
    pub skipped_documents: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<GateResult>,
}

fn found(path: &Path, what: &str) -> Result<(), CliError> {
    if crate::fs_paths::metadata(path).is_ok() {
        return Ok(());
    }
    Err(CliError::new(
        ErrorKind::NotFound,
        format!("the {what} {} does not exist", display_name(path)),
    ))
}

/// `kumosql semantic-coverage`: how much of the project the semantic layer covers.
pub fn semantic_coverage(
    project: &ProjectSource<'_>,
    args: &SemanticCoverageArgs,
) -> ProjectResult<SemanticCoverageOutput> {
    let configured = crate::project_scan::configured_semantic();
    let mut inputs = Vec::new();

    let malloy = match args.models.as_ref().or(configured.models.as_ref()) {
        Some(path) => {
            found(path, "Malloy models")?;
            inputs.push("models");
            let ignore = crate::project_scan::configured_malloy_ignore();
            Some(malloy_sources_of(path, &ignore))
        }
        None => None,
    };

    let spec_paths = if args.output_specs.is_empty() {
        &configured.output_specs
    } else {
        &args.output_specs
    };
    let mut output_specs = Vec::new();
    let mut output_spec_errors = Vec::new();
    let mut skipped_documents = 0;
    if !spec_paths.is_empty() {
        inputs.push("output_specs");
    }
    for path in spec_paths {
        let in_folder = path.is_dir();
        for file in semantic_files(std::slice::from_ref(path), "output spec")? {
            let name = display_name(&file);
            if in_folder {
                let text = crate::reduce_keep::read_text(&file, "output spec")?;
                let spec = declared(&name, &text, "spec");
                if spec.as_deref() != Some(kumosql_analysis::cube_semantic::OUTPUT_SPEC) {
                    skipped_documents += 1;
                    continue;
                }
            }
            match load_output_spec(&file) {
                Ok(spec) => output_specs.extend(spec_refs(&spec)),
                Err(e) => output_spec_errors.push(OutputSpecError {
                    file: name,
                    error: e.0.chars().take(200).collect(),
                }),
            }
        }
    }

    let catalog = match args.catalog.as_ref().or(configured.catalog.as_ref()) {
        Some(path) => {
            found(path, "catalog")?;
            inputs.push("catalog");
            let catalog = read_catalog(path).map_err(|_| {
                bad_input(format!(
                    "{} is not a valid kumosql/catalog/v1 document",
                    display_name(path)
                ))
            })?;
            Some(catalog_to_snapshot(&catalog))
        }
        None => None,
    };
    let dashboards: Vec<CatalogDashboardRef> = match &args.dashboards {
        Some(path) => {
            let text = crate::reduce_keep::read_text(path, "dashboard list")?;
            inputs.push("dashboards");
            parse_dashboards(&text, "--dashboards").map_err(|_| {
                // a YAML list starts with neither
                let place = match text.trim_start_matches('\u{feff}').trim_start() {
                    json if json.starts_with(['[', '{']) => crate::json_place::json_place(&text),
                    _ => String::new(),
                };
                bad_input(format!(
                    "--dashboards must be a JSON or YAML list of {{name, tables, metrics}}{place}"
                ))
            })?
        }
        None => Vec::new(),
    };
    let profile = match &args.profile {
        Some(path) => {
            let text = crate::reduce_keep::read_text(path, "coverage profile")?;
            let json = text.strip_prefix('\u{feff}').unwrap_or(&text);
            let place = serde_json::from_str::<CoverageProfileAttachment>(json)
                .err()
                .map_or(String::new(), |e| {
                    crate::json_place::at(e.line(), e.column())
                });
            Some(
                load_coverage_profile_json(&display_name(path), &text)
                    .map_err(|e| bad_input(format!("{e}{place}")))?,
            )
        }
        None => None,
    };

    let pipeline = project.load()?;
    let coverage = compute_semantic_coverage(
        &pipeline,
        &SemanticCoverageInput {
            malloy: malloy.as_ref(),
            output_specs: &output_specs,
            catalog: catalog.as_ref(),
            bi_dashboards: &dashboards,
            profile,
        },
    );
    let malloy_not_read = malloy
        .iter()
        .flat_map(|read| &read.unknown)
        .map(|(what, reason)| crate::CheckMalloyUnknown {
            what: what.clone(),
            reason: reason.clone(),
        })
        .collect();
    let mut gates = Vec::new();
    for CoverageMinimum { layer, ratio } in &args.minimums {
        let known = coverage.layers.iter().find(|l| l.layer == *layer);
        let known = known.ok_or_else(|| {
            let names: Vec<&str> = coverage.layers.iter().map(|l| l.layer.as_str()).collect();
            bad_args(format!(
                "--min-coverage takes one of these layers: {}",
                names.join(", ")
            ))
        })?;
        let least = ratio.get();
        if !(0.0..=1.0).contains(&least) {
            return Err(bad_args("--min-coverage takes a ratio from 0 to 1"));
        }
        // An empty layer has nothing to cover.
        let measured = known.ratio.unwrap_or(1.0);
        gates.push(GateResult {
            gate: format!("coverage:{layer}"),
            passed: measured >= least,
            measured,
            threshold: least,
            offenders: Vec::new(),
            message: format!("{} of {} covered", known.covered, known.total),
        });
    }
    if args.fail_on_catalog {
        let found = &coverage.catalog_findings;
        gates.push(GateResult {
            offenders: found
                .iter()
                .map(|f| Offender {
                    subject: format!("{}:{}", f.entity_kind, f.entity_name),
                    baseline: None,
                    current: None,
                    delta: None,
                    detail: Some(f.kind.clone()),
                })
                .collect(),
            ..count_gate(
                "catalog",
                found.len(),
                "catalog entries name something that does not exist",
            )
        });
    }
    document(
        Command::SemanticCoverage,
        &pipeline,
        SemanticCoverageOutput {
            coverage,
            inputs,
            output_spec_errors,
            malloy_not_read,
            skipped_documents,
            gates,
        },
    )
}
