//! Offline semantic contract and coverage tools:
//!
//! * `check_fd_contracts`: validates `kumosql/fd-contract/v1` YAML/JSON contracts (and header-less
//!   FD specs), resolves their tables, returns check SQL and consumers, and runs static
//!   tie-determinism checks on `pick` contracts.
//! * `check_stand_ins`: validates `kumosql/stand-in/v1` YAML/JSON contracts (and header-less
//!   equivalence files) against the loaded project's pipeline models and reports compliant vs
//!   non-compliant downstream consumers.
//! * `semantic_coverage`: reports offline coverage across SQLX models, Malloy models, output
//!   specs, a semantic catalog, BI dashboards and optional profile measurements.
//!
//! Each input comes from inline text, from a path argument (a file or folder inside the permitted
//! folders, see [`super::semantic_files`]), or from the configured semantic defaults
//! ([`crate::SemanticInputs`], usually the `semantic:` key of `kumosql.yaml`), in that order. All
//! three tools are closed-world (`open_world: false`) and byte-bounded: they read no warehouse
//! and write no files.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use kumosql_analysis::contract_tables::{
    logical_names_from_documents, ContractTableResolver, TableResolution,
};
use kumosql_analysis::cube_semantic::{load_output_spec, OutputSpec, SpecMeasure, OUTPUT_SPEC};
use kumosql_analysis::semantic_contracts::{
    check_pick_fd_ties, check_stand_in_compliance, fd_contract_consumers, resolve_stand_in_tables,
    ConsumerComplianceStatus,
};
use kumosql_analysis::semantic_coverage::{
    compute_semantic_coverage, load_coverage_profile_json, CatalogDashboardRef, OutputSpecRef,
    SemanticCatalogSnapshot, SemanticCoverageInput,
};
use kumosql_assets::semantic_catalog::{
    load_catalog_dir, parse_catalog_json, parse_catalog_yaml, SemanticCatalog,
};
use kumosql_contracts::contract_files::{
    document_shape, read_fd_document, read_stand_in_document, DocumentShape,
};
use kumosql_contracts::fd::FdKind;
use kumosql_pipeline::malloy::{read_malloy, MalloyField, MalloySource, MalloySources};
use kumosql_pipeline::Pipeline;
use kumosql_prover::schema::ProverSchema;
use kumosql_prover::tie_determinism::TieFacts;
use serde_json::{json, Value};

use super::semantic_files::{self as files, declared, Listed};
use crate::answer::{plural, Answer, Listing, ToolError};
use crate::json::J;
use crate::project::Project;
use crate::registry::{string, strings, Args, Tool};
use crate::tools::PAGE;

/// Maximum inline YAML/JSON text accepted by these tools.
pub const MAX_INLINE_BYTES: usize = 256 * 1024;

/// Maximum number of contracts evaluated from one inline call.
pub const MAX_CONTRACTS: usize = 100;

/// Maximum number of contracts read from files and folders in one call.
pub const MAX_FILE_CONTRACTS: usize = 1000;

/// Return the three offline semantic contract and coverage tools.
pub fn tools() -> Vec<Tool> {
    vec![
        check_fd_contracts_tool(),
        check_stand_ins_tool(),
        semantic_coverage_tool(),
    ]
}

const PATHS_ARG: &str = "Contract files or folders, relative to the project folder (or inside a configured semantic path). A folder's .json, .yaml and .yml files are read; documents that declare another schema are skipped. Default: the configured semantic.contracts.";
const PROJECT_DIR_ARG: &str = "A Dataform project folder inside the project folder to read models from instead of the loaded project.";
const LOGICAL_TABLES_ARG: &str = "Files or folders of logical table names (relative to the project folder): semantic source documents with `source` (the name contracts use) and `table`, or a mapping of name to table. Contract tables named this way resolve to that table. Default (when neither this nor logical_tables_text is given): the configured semantic.logical_tables.";
const LOGICAL_TABLES_TEXT_ARG: &str = "Inline logical table names: `---`-separated YAML or JSON documents, each {source, table} or a mapping of name to table. Replaces the configured semantic.logical_tables.";

fn check_fd_contracts_tool() -> Tool {
    Tool {
        name: "check_fd_contracts",
        title: "Validate FD contracts and pick tie-breakers",
        description: "Validates one or more kumosql/fd-contract/v1 YAML or JSON documents (or \
header-less functional dependency specs with version, source, determinant and dependent) strictly \
offline. Resolves each contract's tables in the project (through its Dataform naming settings and \
optional logical_tables), returns the read-only check SQL against the resolved names, and lists the \
models that read a dependent (by name or alias). \
For `pick` contracts, builds the canonical deduplication QUALIFY ROW_NUMBER() query and checks \
whether the tie_breaker is statically deterministic using project unique keys plus any caller-supplied \
`facts`. For `entity` contracts, checks whether they lower cleanly to prover functional dependencies. \
Contracts come from `text`, else the files or folders in `paths`, else the configured semantic.contracts.",
        properties: vec![
            (
                "text",
                string("YAML or JSON kumosql/fd-contract/v1 contract text (single contract, JSON array, or `---`-separated YAML documents)."),
            ),
            (
                "source",
                string("Optional format hint filename ending in .json, .yaml, or .yml."),
            ),
            ("paths", strings(PATHS_ARG)),
            ("project_dir", string(PROJECT_DIR_ARG)),
            ("logical_tables", strings(LOGICAL_TABLES_ARG)),
            ("logical_tables_text", string(LOGICAL_TABLES_TEXT_ARG)),
            (
                "facts",
                string("Optional JSON object mapping table names to {unique_keys, not_null, functional_dependencies} for pick tie-determinism checks."),
            ),
        ],
        required: &[],
        open_world: false,
        run: run_check_fd_contracts,
        assets: None,
    }
}

fn check_stand_ins_tool() -> Tool {
    Tool {
        name: "check_stand_ins",
        title: "Check stand-in contract consumer compliance",
        description: "Validates one or more kumosql/stand-in/v1 YAML or JSON documents (or header-less \
equivalence files with version and contracts) offline, resolves each contract's tables in the project \
(through its Dataform naming settings and optional logical_tables), and \
classifies every downstream model in the loaded project that reads the `stand_in` table as \
`compliant` (only reads columns in `keys`, `column_map`, a `pivot`, or the contract's \
preconditions and stand-in scope), `non_compliant` (reads unmapped columns or uses SELECT *), or \
`unknown` (query could not be parsed). The model that builds the canonical table is listed under \
`excluded_consumers`, not classified; a `stand_in_function` contract has no table consumers. \
`column_issues` lists contract columns a model with known output columns does not output. \
Contracts come from `text`, else the files or folders in `paths`, else the configured semantic.contracts.",
        properties: vec![
            (
                "text",
                string("YAML or JSON kumosql/stand-in/v1 contract text (single contract, JSON array, or `---`-separated YAML documents)."),
            ),
            (
                "source",
                string("Optional format hint filename ending in .json, .yaml, or .yml."),
            ),
            ("paths", strings(PATHS_ARG)),
            ("project_dir", string(PROJECT_DIR_ARG)),
            ("logical_tables", strings(LOGICAL_TABLES_ARG)),
            ("logical_tables_text", string(LOGICAL_TABLES_TEXT_ARG)),
        ],
        required: &[],
        open_world: false,
        run: run_check_stand_ins,
        assets: None,
    }
}

fn semantic_coverage_tool() -> Tool {
    Tool {
        name: "semantic_coverage",
        title: "Compute offline semantic layer coverage",
        description: "Computes offline coverage across the loaded project's SQLX models, Malloy \
models, kumosql/output-spec/v1 output specs, a kumosql/catalog/v1 catalog, BI dashboards and \
optional profile JSON measurements. Each input is inline text, a path inside the project folder, \
or the configured semantic default (semantic.models, semantic.output_specs, semantic.catalog). \
Reports per-layer counts, ratios, top uncovered tables and measures, and catalog cross-check \
findings without reading a warehouse or editing specs.",
        properties: vec![
            (
                "malloy_text",
                string("Optional inline Malloy semantic model text to measure coverage against."),
            ),
            (
                "models",
                string("A .malloy file or folder of Malloy models (default: the configured semantic.models)."),
            ),
            (
                "output_specs",
                strings("kumosql/output-spec/v1 files or folders whose output measures count as covered (default: the configured semantic.output_specs)."),
            ),
            (
                "catalog_text",
                string("Optional inline kumosql/catalog/v1 YAML or JSON governance catalog text."),
            ),
            (
                "catalog",
                string("A kumosql/catalog/v1 file or folder (default: the configured semantic.catalog)."),
            ),
            (
                "bi_dashboards_text",
                string("Inline JSON or YAML list of BI dashboards, each {name, tables, metrics} (or {dashboards: [...]})."),
            ),
            (
                "bi_dashboards",
                string("A JSON or YAML file of BI dashboards in the bi_dashboards_text format."),
            ),
            ("project_dir", string(PROJECT_DIR_ARG)),
            (
                "profile_text",
                string("Optional inline coverage profile JSON object with measured table_counts and metrics."),
            ),
        ],
        required: &[],
        open_world: false,
        run: run_semantic_coverage,
        assets: None,
    }
}

fn check_size(label: &str, text: &str) -> Result<(), ToolError> {
    if text.len() > MAX_INLINE_BYTES {
        return Err(ToolError::new(format!(
            "{label} exceeds {MAX_INLINE_BYTES} bytes"
        )));
    }
    Ok(())
}

/// Split inline text into individual contract documents:
/// * JSON arrays become one JSON string per element.
/// * YAML streams split on standalone `---` document separators.
pub fn split_contract_docs(
    source: &str,
    text: &str,
    limit: usize,
) -> Result<Vec<String>, ToolError> {
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text).trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let too_many = || {
        ToolError::new(format!(
            "at most {limit} contracts may be checked in one call"
        ))
    };
    let looks_json = source.to_ascii_lowercase().ends_with(".json")
        || trimmed.starts_with('[')
        || trimmed.starts_with('{');
    if looks_json {
        if trimmed.starts_with('[') {
            let items: Vec<Value> = serde_json::from_str(trimmed)
                .map_err(|_| ToolError::new("contract text is not valid JSON"))?;
            if items.len() > limit {
                return Err(too_many());
            }
            return items
                .into_iter()
                .map(|v| {
                    serde_json::to_string(&v)
                        .map_err(|_| ToolError::new("contract text is not valid JSON"))
                })
                .collect();
        }
        return Ok(vec![trimmed.to_string()]);
    }

    let mut docs = Vec::new();
    let mut current = Vec::new();
    for line in trimmed.lines() {
        if line.trim() == "---" {
            let chunk = current.join("\n");
            if !chunk.trim().is_empty() {
                docs.push(chunk);
            }
            current.clear();
        } else {
            current.push(line);
        }
    }
    let tail = current.join("\n");
    if !tail.trim().is_empty() {
        docs.push(tail);
    }
    if docs.len() > limit {
        return Err(too_many());
    }
    Ok(docs)
}

/// One contract document and where it came from.
struct Doc {
    /// The file it was read from (its last path part); `None` for inline text.
    file: Option<String>,
    /// The format hint (`.json`, `.yaml`).
    source: String,
    text: String,
}

/// Where a tool's contracts came from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Inline,
    Paths,
    Config,
}

impl Origin {
    fn as_str(self) -> &'static str {
        match self {
            Origin::Inline => "text",
            Origin::Paths => "paths",
            Origin::Config => "semantic.contracts",
        }
    }
}

/// The contracts of a call: inline `text`, else the files of `paths`, else the configured
/// `semantic.contracts`. File documents whose shape ([`document_shape`]) `accept` refuses are
/// skipped (counted): those that declare another schema or are the other contract family, and,
/// in a folder, documents of no known shape. `None`: no input.
fn contract_docs(
    p: &Project,
    args: &Args,
    accept: fn(&DocumentShape) -> bool,
    default_source: &str,
) -> Result<Option<(Vec<Doc>, Origin, usize)>, ToolError> {
    let paths = args.strings("paths").unwrap_or_default();
    if let Some(text) = args.str("text") {
        if !paths.is_empty() {
            return Err(ToolError::new("pass text or paths, not both"));
        }
        check_size("text", text)?;
        let source = args.str("source").unwrap_or(default_source);
        let docs = split_contract_docs(source, text, MAX_CONTRACTS)?
            .into_iter()
            .map(|text| Doc {
                file: None,
                source: source.to_string(),
                text,
            })
            .collect();
        return Ok(Some((docs, Origin::Inline, 0)));
    }
    let (resolved, origin) = if !paths.is_empty() {
        (files::resolve_all(p, &paths)?, Origin::Paths)
    } else {
        let configured = &files::defaults(p).contracts;
        if configured.is_empty() {
            return Ok(None);
        }
        if configured.iter().any(|c| !c.exists()) {
            return Err(
                ToolError::new("a configured semantic.contracts path does not exist").with_next(
                    "Fix semantic.contracts in kumosql.yaml, or pass paths=... or text=...",
                ),
            );
        }
        (configured.clone(), Origin::Config)
    };
    let mut docs = Vec::new();
    let mut skipped = 0usize;
    for Listed { path, in_folder } in files::list_documents(&resolved)? {
        let name = files::name(&path);
        let text = files::read_text(&path)?;
        for doc in split_contract_docs(&name, &text, MAX_FILE_CONTRACTS)? {
            let shape = document_shape(&name, &doc);
            let keep = accept(&shape) || (shape == DocumentShape::Unknown && !in_folder);
            if !keep {
                skipped += 1;
                continue;
            }
            docs.push(Doc {
                file: Some(name.clone()),
                source: name.clone(),
                text: doc,
            });
            if docs.len() > MAX_FILE_CONTRACTS {
                return Err(ToolError::new(format!(
                    "at most {MAX_FILE_CONTRACTS} contracts may be checked in one call"
                )));
            }
        }
    }
    Ok(Some((docs, origin, skipped)))
}

/// Where a call's logical table names came from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LogicalOrigin {
    /// None were given or configured.
    None,
    /// `logical_tables` and/or `logical_tables_text` of the call.
    Call,
    /// The configured `semantic.logical_tables`.
    Config,
}

/// Logical table names of a call: `logical_tables_text` plus the documents of the
/// `logical_tables` files and folders, read with [`logical_names_from_documents`]. When the call
/// gives neither, the configured `semantic.logical_tables` are read instead.
fn logical_tables(
    p: &Project,
    args: &Args,
) -> Result<(Vec<(String, String)>, LogicalOrigin), ToolError> {
    let mut documents = Vec::new();
    let text = args.str("logical_tables_text");
    if let Some(text) = text {
        check_size("logical_tables_text", text)?;
        documents.extend(split_contract_docs(
            "logical_tables.yaml",
            text,
            MAX_FILE_CONTRACTS,
        )?);
    }
    let paths = args.strings("logical_tables").unwrap_or_default();
    let (resolved, origin) = if !paths.is_empty() {
        (files::resolve_all(p, &paths)?, LogicalOrigin::Call)
    } else if text.is_some() {
        (Vec::new(), LogicalOrigin::Call)
    } else {
        let configured = &files::defaults(p).logical_tables;
        if configured.is_empty() {
            return Ok((Vec::new(), LogicalOrigin::None));
        }
        if configured.iter().any(|c| !c.exists()) {
            return Err(
                ToolError::new("a configured semantic.logical_tables path does not exist")
                    .with_next("Fix semantic.logical_tables in kumosql.yaml, or pass logical_tables=... or logical_tables_text=..."),
            );
        }
        (configured.clone(), LogicalOrigin::Config)
    };
    for Listed { path, .. } in files::list_documents(&resolved)? {
        let name = files::name(&path);
        let text = files::read_text(&path)?;
        documents.extend(split_contract_docs(&name, &text, MAX_FILE_CONTRACTS)?);
    }
    Ok((logical_names_from_documents(&documents), origin))
}

/// Record how many logical table names a call used and where they came from.
fn add_logical_origin(answer: &mut Answer, names: usize, origin: LogicalOrigin) {
    let from = match origin {
        LogicalOrigin::None => return,
        LogicalOrigin::Call => "logical_tables",
        LogicalOrigin::Config => "semantic.logical_tables",
    };
    answer.field("logical_tables_from", from);
    answer.count("logical_tables", names);
}

fn resolution_json(r: &TableResolution) -> Value {
    serde_json::to_value(r).unwrap_or(Value::Null)
}

/// The pipeline a call reads: the Dataform project of `project_dir`, else the loaded project.
fn pipeline_for<'a>(p: &'a Project, args: &Args) -> Result<Cow<'a, Pipeline>, ToolError> {
    let Some(dir) = args.str("project_dir") else {
        return Ok(Cow::Borrowed(&p.pipeline));
    };
    let dir = files::resolve(p, dir)?;
    if !dir.is_dir() {
        return Err(ToolError::new("project_dir is not a folder"));
    }
    kumosql_pipeline::load_sqlx_project(&dir, None)
        .map(Cow::Owned)
        .map_err(|_| ToolError::new("project_dir could not be read as a Dataform project"))
}

/// The unique keys the project's models declare or assert, by lower-case table name.
pub fn project_tie_facts(pipeline: &Pipeline) -> TieFacts {
    let mut facts = TieFacts::default();
    for (key, model) in &pipeline.models {
        let lower = key.to_ascii_lowercase();
        let mut keys = Vec::new();
        for uk in model
            .unique_keys
            .iter()
            .chain(model.assertion_unique_keys.iter())
        {
            let normalized: Vec<String> = uk.iter().map(|c| c.to_ascii_lowercase()).collect();
            if !normalized.is_empty() && !keys.contains(&normalized) {
                keys.push(normalized);
            }
        }
        if !keys.is_empty() {
            facts.unique_keys.insert(lower, keys);
        }
    }
    facts
}

fn build_tie_facts_from_project(
    pipeline: &Pipeline,
    facts_json: Option<&str>,
) -> Result<(Option<ProverSchema>, TieFacts), ToolError> {
    let schema = match facts_json {
        Some(raw) => {
            check_size("facts", raw)?;
            let mut ps = ProverSchema::new();
            ps.add_table_facts_json(raw).map_err(|()| {
                ToolError::new(
                    "facts must be a JSON object mapping table names to {unique_keys, not_null, functional_dependencies}",
                )
            })?;
            Some(ps)
        }
        None => None,
    };

    Ok((schema, project_tie_facts(pipeline)))
}

/// The project's unique keys with those of the table the pick reads (its `source_table`, else
/// its `table`) also filed under the name the contract writes, so a table written as a logical
/// name or before the Dataform naming settings keeps the keys of the model it resolves to.
pub fn facts_for_written_table(
    contract: &kumosql_contracts::fd::FdContract,
    resolver: &ContractTableResolver<'_>,
    facts: &TieFacts,
) -> TieFacts {
    let written = contract
        .source_table
        .as_deref()
        .unwrap_or(contract.table.as_str());
    let Some(key) = resolver.resolve(written).key else {
        return facts.clone();
    };
    let Some(keys) = facts.unique_keys.get(&key.to_ascii_lowercase()).cloned() else {
        return facts.clone();
    };
    let mut out = facts.clone();
    out.unique_keys
        .entry(written.replace('`', "").trim().to_ascii_lowercase())
        .or_insert(keys);
    out
}

fn add_origin(answer: &mut Answer, origin: Origin, skipped: usize) {
    answer.field("contracts_from", origin.as_str());
    if skipped > 0 {
        answer.count("skipped_documents", skipped);
    }
}

fn run_check_fd_contracts(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    let Some((docs, origin, skipped)) =
        contract_docs(p, args, DocumentShape::is_fd, "contracts.yaml")?
    else {
        let mut answer = Answer::new(
            "No FD contracts were supplied; pass text= with kumosql/fd-contract/v1 documents, or paths= with contract files or folders.",
        );
        answer.count("contracts_checked", 0);
        answer.unknown(
            "fd_contracts",
            "no contract text, contract paths or configured semantic.contracts were given",
        );
        answer.next(
            "Call check_fd_contracts with text=... or paths=[...], or set semantic.contracts in kumosql.yaml.",
        );
        return Ok(answer);
    };
    let pipeline = pipeline_for(p, args)?;
    let (logical, logical_origin) = logical_tables(p, args)?;
    let logical_count = logical.len();
    let resolver = ContractTableResolver::new(&pipeline).with_logical_names(logical);
    let (schema, extra_facts) = build_tie_facts_from_project(&pipeline, args.str("facts"))?;
    if docs.is_empty() {
        let mut answer = Answer::new("No FD contracts found in the supplied input.");
        answer.count("contracts_checked", 0);
        add_origin(&mut answer, origin, skipped);
        add_logical_origin(&mut answer, logical_count, logical_origin);
        answer.next("Pass at least one kumosql/fd-contract/v1 contract in text= or paths=.");
        return Ok(answer);
    }

    let mut valid = 0usize;
    let mut invalid = 0usize;
    let mut pick_deterministic = 0usize;
    let mut pick_non_deterministic = 0usize;
    let mut pick_predicate = 0usize;
    let mut entity_ready = 0usize;
    let mut resolved_count = 0usize;
    let mut unresolved_count = 0usize;
    let mut with_consumers = 0usize;
    let mut consumer_count = 0usize;
    let mut results: Vec<J> = Vec::new();
    let mut sql_items: Vec<J> = Vec::new();
    let mut consumer_items: Vec<J> = Vec::new();

    for (idx, doc) in docs.iter().enumerate() {
        let mut result = match read_fd_document(&doc.source, &doc.text) {
            Ok(loaded) => {
                let contract = loaded.contract;
                valid += 1;
                let mut tie_status: Option<&'static str> = None;
                let mut tie_findings: Vec<Value> = Vec::new();
                let mut prover_ready = false;
                let mut fact_ready = false;

                match contract.kind {
                    FdKind::Pick => {
                        let pick_facts =
                            facts_for_written_table(&contract, &resolver, &extra_facts);
                        match check_pick_fd_ties(&contract, schema.as_ref(), Some(&pick_facts)) {
                            Ok(res) if res.unsupported.is_some() => {
                                pick_predicate += 1;
                                tie_status = Some("predicate");
                                tie_findings.push(json!({
                                    "kind": "predicate_pick",
                                    "detail": res.unsupported,
                                }));
                            }
                            Ok(res) => {
                                if res.deterministic {
                                    pick_deterministic += 1;
                                    tie_status = Some("deterministic");
                                } else {
                                    pick_non_deterministic += 1;
                                    tie_status = Some("non_deterministic");
                                    tie_findings = res
                                        .findings
                                        .into_iter()
                                        .map(|f| {
                                            json!({
                                                "kind": f.kind,
                                                "function": f.function,
                                                "detail": f.detail,
                                                "fix": f.fix,
                                            })
                                        })
                                        .collect();
                                }
                            }
                            Err(err) => {
                                pick_non_deterministic += 1;
                                tie_status = Some("error");
                                tie_findings.push(json!({
                                    "kind": "validation",
                                    "detail": err.to_string(),
                                }));
                            }
                        }
                    }
                    FdKind::Entity => {
                        prover_ready = contract.to_prover_fd().is_ok();
                        fact_ready = contract.to_fact().is_ok();
                        if prover_ready {
                            entity_ready += 1;
                        }
                    }
                    FdKind::Rollup | FdKind::AsOf => {}
                }

                let report = fd_contract_consumers(&contract, &pipeline, &resolver);
                let resolved = report.owner.key.is_some()
                    && report.source.as_ref().is_none_or(|s| s.key.is_some());
                if resolved {
                    resolved_count += 1;
                } else {
                    unresolved_count += 1;
                }
                if !report.consumers.is_empty() {
                    with_consumers += 1;
                    consumer_count += report.consumers.len();
                }
                let checked = report.resolved_contract(&contract);
                let check_sql = checked.violation_sql().ok();
                let related_checks: Vec<Value> = checked
                    .related_owner_checks()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(table, sql)| json!({"table": table, "sql": sql}))
                    .collect();
                let mut resolution = serde_json::Map::new();
                resolution.insert("owner".into(), resolution_json(&report.owner));
                if let Some(source) = &report.source {
                    resolution.insert("source".into(), resolution_json(source));
                }
                if !report.related_owners.is_empty() {
                    resolution.insert(
                        "related_owners".into(),
                        report.related_owners.iter().map(resolution_json).collect(),
                    );
                }
                if !report.alias_tables.is_empty() {
                    resolution.insert(
                        "alias_tables".into(),
                        report.alias_tables.iter().map(resolution_json).collect(),
                    );
                }
                for c in &report.consumers {
                    let mut v = json!({
                        "contract_id": c.contract_id,
                        "model": c.model,
                        "role": c.role,
                        "table": c.table,
                        "columns": c.columns,
                    });
                    if let Some(obj) = v.as_object_mut() {
                        if let Some(file) = &c.file {
                            obj.insert("file".into(), json!(file));
                        }
                        if !c.via_alias.is_empty() {
                            obj.insert("via_alias".into(), json!(c.via_alias));
                        }
                    }
                    consumer_items.push(J::from(v));
                }
                let consumer_models: Vec<&str> =
                    report.consumers.iter().map(|c| c.model.as_str()).collect();
                if let Some(sql) = &check_sql {
                    let mut v = json!({"index": idx, "id": contract.id, "sql": sql});
                    if let (false, Some(obj)) = (related_checks.is_empty(), v.as_object_mut()) {
                        obj.insert("related_owner_checks".into(), json!(related_checks));
                    }
                    sql_items.push(J::from(v));
                }
                let mut v = json!({
                    "index": idx,
                    "id": contract.id,
                    "table": contract.table,
                    "kind": contract.kind.as_str(),
                    "valid": true,
                    "shape": loaded.shape.as_str(),
                    "resolved": resolved,
                    "resolution": Value::Object(resolution),
                    "check_sql_emitted": check_sql.is_some(),
                    "consumers": consumer_models,
                    "tie_status": tie_status,
                    "tie_findings": tie_findings,
                    "prover_fd_ready": prover_ready,
                    "fact_ready": fact_ready,
                });
                if let Some(obj) = v.as_object_mut() {
                    if !report.builders.is_empty() {
                        obj.insert("builders".into(), json!(report.builders));
                    }
                    if !loaded.notes.is_empty() {
                        obj.insert("notes".into(), json!(loaded.notes));
                    }
                }
                v
            }
            Err(err) => {
                invalid += 1;
                json!({
                    "index": idx,
                    "valid": false,
                    "shape": document_shape(&doc.source, &doc.text).as_str(),
                    "field": err.field,
                    "error": err.message,
                })
            }
        };
        if let (Some(file), Some(obj)) = (&doc.file, result.as_object_mut()) {
            obj.insert("file".into(), json!(file));
        }
        results.push(J::from(result));
    }

    let total = docs.len();
    let mut answer = Answer::new(format!(
        "Checked {total} FD contract{}: {valid} valid, {invalid} invalid ({pick_deterministic} deterministic pick, {pick_non_deterministic} non-deterministic pick, {entity_ready} entity ready for prover); {resolved_count} resolved in the project, {with_consumers} with consumers.",
        plural(total)
    ));
    answer.count("contracts_checked", total);
    answer.count("valid", valid);
    answer.count("invalid", invalid);
    answer.count("pick_deterministic", pick_deterministic);
    answer.count("pick_non_deterministic", pick_non_deterministic);
    if pick_predicate > 0 {
        answer.count("pick_predicate", pick_predicate);
    }
    answer.count("entity_ready", entity_ready);
    answer.count("resolved", resolved_count);
    answer.count("unresolved", unresolved_count);
    answer.count("with_consumers", with_consumers);
    answer.count("consumers", consumer_count);
    if origin != Origin::Inline {
        add_origin(&mut answer, origin, skipped);
        add_logical_origin(&mut answer, logical_count, logical_origin);
    }
    answer.list(
        "results",
        Listing::page(&results, args.offset(), PAGE).primary(),
    );
    if !consumer_items.is_empty() {
        answer.list(
            "consumers",
            Listing::page(&consumer_items, 0, PAGE).cut_first(),
        );
    }
    if !sql_items.is_empty() {
        answer.list("check_sql", Listing::page(&sql_items, 0, PAGE).cut_first());
    }
    if pick_non_deterministic > 0 {
        answer.next(
            "Add a unique key column to each non-deterministic pick tie_breaker or supply table unique_keys via facts=.",
        );
    } else if invalid > 0 {
        answer.next("Fix the reported validation field errors and re-run check_fd_contracts.");
    } else if unresolved_count > 0 {
        answer.next(
            "Fix the unresolved or ambiguous table names (see resolution), or pass logical_tables= for logical source names.",
        );
    } else {
        answer.next(
            "Valid entity FD contracts can back a proof: save the report of `kumosql fd-contracts` and give it to prove or simplify-fd as --facts or --fds.",
        );
    }
    Ok(answer)
}

fn run_check_stand_ins(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    let Some((docs, origin, skipped)) =
        contract_docs(p, args, DocumentShape::is_stand_in, "stand_ins.yaml")?
    else {
        let mut answer = Answer::new(
            "No stand-in contracts were supplied; pass text= with kumosql/stand-in/v1 documents, or paths= with contract files or folders.",
        );
        answer.count("contracts_checked", 0);
        answer.unknown(
            "stand_in_contracts",
            "no contract text, contract paths or configured semantic.contracts were given",
        );
        answer.next(
            "Call check_stand_ins with text=... or paths=[...], or set semantic.contracts in kumosql.yaml.",
        );
        return Ok(answer);
    };
    let pipeline = pipeline_for(p, args)?;
    let (logical, logical_origin) = logical_tables(p, args)?;
    let logical_count = logical.len();
    let resolver = ContractTableResolver::new(&pipeline).with_logical_names(logical);
    if docs.is_empty() {
        let mut answer = Answer::new("No stand-in contracts found in the supplied input.");
        answer.count("contracts_checked", 0);
        add_origin(&mut answer, origin, skipped);
        add_logical_origin(&mut answer, logical_count, logical_origin);
        answer.next("Pass at least one kumosql/stand-in/v1 contract in text= or paths=.");
        return Ok(answer);
    }

    let mut contracts = Vec::new();
    let mut parse_errors: Vec<J> = Vec::new();
    let mut notes: Vec<J> = Vec::new();
    for (idx, doc) in docs.iter().enumerate() {
        match read_stand_in_document(&doc.source, &doc.text) {
            Ok(loaded) => {
                for l in loaded {
                    for note in &l.notes {
                        notes.push(J::from(json!({
                            "contract_id": l.contract.id,
                            "shape": l.shape.as_str(),
                            "note": note,
                        })));
                    }
                    contracts.push(l.contract);
                }
            }
            Err(err) => {
                let mut error = json!({
                    "index": idx,
                    "field": err.field,
                    "error": err.message,
                });
                if let (Some(file), Some(obj)) = (&doc.file, error.as_object_mut()) {
                    obj.insert("file".into(), json!(file));
                }
                parse_errors.push(J::from(error));
            }
        }
    }

    let resolutions = resolve_stand_in_tables(&mut contracts, &resolver);
    let unresolved_tables = resolutions
        .iter()
        .filter(|(_, _, r)| r.key.is_none())
        .count();
    let resolution_items: Vec<J> = resolutions
        .iter()
        .map(|(id, side, r)| {
            let mut v = resolution_json(r);
            if let Some(obj) = v.as_object_mut() {
                obj.insert("contract_id".into(), json!(id));
                obj.insert("side".into(), json!(side));
            }
            J::from(v)
        })
        .collect();
    let report = check_stand_in_compliance(&contracts, &pipeline);
    let findings: Vec<J> = report
        .findings
        .iter()
        .map(|f| {
            let status = match f.status {
                ConsumerComplianceStatus::Compliant => "compliant",
                ConsumerComplianceStatus::NonCompliant => "non_compliant",
                ConsumerComplianceStatus::Unknown => "unknown",
            };
            J::from(json!({
                "contract_id": f.contract_id,
                "stand_in": f.stand_in,
                "canonical": f.canonical,
                "consumer_model": f.consumer_model,
                "file": f.file,
                "status": status,
                "columns_read": f.columns_read,
                "unmapped_columns": f.unmapped_columns,
                "uses_select_star": f.uses_select_star,
                "reason": f.reason,
            }))
        })
        .collect();

    let mut answer = Answer::new(format!(
        "Checked {} stand-in contract{}: {} compliant, {} non-compliant, {} unknown downstream consumer{}.",
        report.contracts_checked,
        plural(report.contracts_checked),
        report.compliant_consumers,
        report.non_compliant_consumers,
        report.unknown_consumers,
        plural(report.findings.len()),
    ));
    answer.count("contracts_checked", report.contracts_checked);
    answer.count(
        "invalid_contracts",
        parse_errors.len() + report.invalid_contracts.len(),
    );
    answer.count("compliant_consumers", report.compliant_consumers);
    answer.count("non_compliant_consumers", report.non_compliant_consumers);
    answer.count("unknown_consumers", report.unknown_consumers);
    answer.count("unresolved_tables", unresolved_tables);
    if origin != Origin::Inline {
        add_origin(&mut answer, origin, skipped);
        add_logical_origin(&mut answer, logical_count, logical_origin);
    }
    answer.list(
        "findings",
        Listing::page(&findings, args.offset(), PAGE).primary(),
    );
    if !report.excluded_consumers.is_empty() {
        let excluded: Vec<J> = report
            .excluded_consumers
            .iter()
            .map(|e| {
                J::from(json!({
                    "contract_id": e.contract_id,
                    "model": e.model,
                    "reason": e.reason,
                }))
            })
            .collect();
        answer.list("excluded_consumers", Listing::page(&excluded, 0, PAGE));
    }
    if !report.column_issues.is_empty() {
        let issues: Vec<J> = report
            .column_issues
            .iter()
            .map(|i| {
                J::from(json!({
                    "contract_id": i.contract_id,
                    "side": i.side,
                    "model": i.model,
                    "column": i.column,
                }))
            })
            .collect();
        answer.list("column_issues", Listing::page(&issues, 0, PAGE));
    }
    if !resolution_items.is_empty() {
        answer.list(
            "resolutions",
            Listing::page(&resolution_items, 0, PAGE).cut_first(),
        );
    }
    if !notes.is_empty() {
        answer.list("notes", Listing::page(&notes, 0, PAGE).cut_first());
    }
    if !parse_errors.is_empty() {
        answer.list("errors", Listing::page(&parse_errors, 0, PAGE).cut_first());
    }
    if report.non_compliant_consumers > 0 {
        answer.next(
            "Add missing columns to column_map or replace SELECT * in non-compliant consumers before migrating them to canonical.",
        );
    } else if report.compliant_consumers > 0 {
        answer.next(
            "Compliant consumers only read mapped columns and can migrate to the canonical table in untangle/model-reuse workflows.",
        );
    } else {
        answer
            .next("Verify the stand_in table name matches a model or source read by this project.");
    }
    Ok(answer)
}

/// The names of a catalog that coverage compares.
pub fn catalog_to_snapshot(catalog: &SemanticCatalog) -> SemanticCatalogSnapshot {
    SemanticCatalogSnapshot {
        metric_source_refs: catalog
            .metrics
            .iter()
            .map(|m| m.source_ref.clone())
            .collect(),
        metric_names: catalog.metrics.iter().map(|m| m.name.clone()).collect(),
        tables: catalog.tables.iter().map(|t| t.name.clone()).collect(),
        dashboards: catalog
            .dashboards
            .iter()
            .map(|d| CatalogDashboardRef {
                name: d.name.clone(),
                tables: d.tables.clone(),
                metrics: d.metrics.clone(),
            })
            .collect(),
    }
}

fn parse_catalog_text(text: &str, label: &str) -> Result<SemanticCatalog, ToolError> {
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text).trim_start();
    if trimmed.starts_with('{') {
        parse_catalog_json(trimmed)
    } else {
        parse_catalog_yaml(trimmed)
    }
    .map_err(|_| {
        ToolError::new(format!(
            "{label} is not a valid kumosql/catalog/v1 document"
        ))
    })
}

/// The catalog of a call: `catalog_text`, else the `catalog` path, else `semantic.catalog`.
fn coverage_catalog(
    p: &Project,
    args: &Args,
) -> Result<(Option<SemanticCatalogSnapshot>, Option<&'static str>), ToolError> {
    if let Some(text) = args.str("catalog_text") {
        check_size("catalog_text", text)?;
        let parsed = parse_catalog_text(text, "catalog_text")?;
        return Ok((Some(catalog_to_snapshot(&parsed)), Some("catalog_text")));
    }
    let (path, origin) = match args.str("catalog") {
        Some(given) => (files::resolve(p, given)?, "catalog"),
        None => match &files::defaults(p).catalog {
            Some(path) if path.exists() => (path.clone(), "semantic.catalog"),
            Some(_) => {
                return Err(ToolError::new(
                    "the configured semantic.catalog path does not exist",
                ))
            }
            None => return Ok((None, None)),
        },
    };
    Ok((
        Some(catalog_to_snapshot(&read_catalog(&path)?)),
        Some(origin),
    ))
}

/// The `kumosql/catalog/v1` catalog of a file or folder.
pub fn read_catalog(path: &Path) -> Result<SemanticCatalog, ToolError> {
    if path.is_dir() {
        load_catalog_dir(path)
            .map_err(|_| ToolError::new("the catalog is not a valid kumosql/catalog/v1 document"))
    } else {
        parse_catalog_text(&files::read_text(path)?, "the catalog")
    }
}

/// Malloy sources of a models folder or file, in the shape coverage reads.
pub fn malloy_sources_of(path: &Path, ignore: &[String]) -> MalloySources {
    let model = if path.is_dir() {
        kumosql_pipeline::malloy_model::read_malloy_dir_ignoring(path, ignore)
    } else {
        let text = files::read_text(path).unwrap_or_default();
        kumosql_pipeline::malloy_model::read_malloy_files(&[(files::name(path), text)])
    };
    let field = |kind: &str, f: &kumosql_pipeline::malloy_model::MalloyFieldRecord| MalloyField {
        kind: kind.to_string(),
        name: f.name.clone(),
        expression: f.expression.clone(),
        line: f.line,
        inherited_from: f.inherited_from.clone(),
    };
    MalloySources {
        sources: model
            .sources
            .iter()
            .map(|s| MalloySource {
                name: s.name.clone(),
                table: s.table.clone(),
                extends: s.extends.clone(),
                primary_key: s.primary_key.clone(),
                fields: s
                    .dimensions
                    .iter()
                    .map(|f| field("dimension", f))
                    .chain(s.measures.iter().map(|f| field("measure", f)))
                    .collect(),
                filters: s.filters.clone(),
                views: s.views.clone(),
                ..MalloySource::default()
            })
            .collect(),
        unknown: model
            .unknown
            .iter()
            .map(|u| (u.what.clone(), u.reason.clone()))
            .collect(),
        imports: Vec::new(),
        exports: Vec::new(),
    }
}

/// The Malloy model of a call: `malloy_text`, else the `models` path, else `semantic.models`.
fn coverage_malloy(
    p: &Project,
    args: &Args,
) -> Result<(Option<MalloySources>, Option<&'static str>), ToolError> {
    if let Some(text) = args.str("malloy_text") {
        check_size("malloy_text", text)?;
        return Ok((
            Some(read_malloy(text, &BTreeMap::new())),
            Some("malloy_text"),
        ));
    }
    let ignore = &files::defaults(p).ignore;
    match args.str("models") {
        Some(given) => {
            let path = files::resolve(p, given)?;
            Ok((Some(malloy_sources_of(&path, ignore)), Some("models")))
        }
        None => match &files::defaults(p).models {
            Some(path) if path.exists() => Ok((
                Some(malloy_sources_of(path, ignore)),
                Some("semantic.models"),
            )),
            Some(_) => Err(ToolError::new(
                "the configured semantic.models path does not exist",
            )),
            None => Ok((None, None)),
        },
    }
}

/// One output spec as the outputs, sources and measures coverage counts.
pub fn spec_refs(spec: &OutputSpec) -> Vec<OutputSpecRef> {
    let measure_name = |m: &SpecMeasure| match m {
        SpecMeasure::Name(name) => name.clone(),
        SpecMeasure::Defined(defined) => defined.name.clone(),
    };
    spec.outputs
        .iter()
        .map(|output| {
            let mut sources = Vec::new();
            let mut metrics = Vec::new();
            let mut add = |source: Option<&String>, measures: &[SpecMeasure]| {
                if let Some(source) = source {
                    if !sources.contains(source) {
                        sources.push(source.clone());
                    }
                }
                for m in measures {
                    let name = measure_name(m);
                    metrics.push(match source {
                        Some(source) => format!("{source}.{name}"),
                        None => name,
                    });
                }
            };
            add(output.source.as_ref(), &output.measures);
            for family in &output.families {
                add(Some(&family.source), &family.measures);
            }
            OutputSpecRef {
                name: output.id.clone(),
                sources,
                metrics,
            }
        })
        .collect()
}

/// The output specs `semantic_coverage` reads, and how it found them.
#[derive(Default)]
struct CoverageSpecs {
    refs: Vec<OutputSpecRef>,
    /// `output_specs` or `semantic.output_specs`; `None` when there were none.
    from: Option<&'static str>,
    /// Folder files that are not output specs.
    skipped: usize,
    /// Output-spec files that could not be read, one item each.
    errors: Vec<J>,
}

/// The output specs of a call: the `output_specs` paths, else `semantic.output_specs`. In a
/// folder, files that do not declare `spec: kumosql/output-spec/v1` are skipped (counted).
fn coverage_output_specs(p: &Project, args: &Args) -> Result<CoverageSpecs, ToolError> {
    let given = args.strings("output_specs").unwrap_or_default();
    let (paths, origin): (Vec<PathBuf>, &'static str) = if !given.is_empty() {
        (files::resolve_all(p, &given)?, "output_specs")
    } else {
        let configured = &files::defaults(p).output_specs;
        if configured.is_empty() {
            return Ok(CoverageSpecs::default());
        }
        if configured.iter().any(|c| !c.exists()) {
            return Err(ToolError::new(
                "a configured semantic.output_specs path does not exist",
            ));
        }
        (configured.clone(), "semantic.output_specs")
    };
    let mut refs = Vec::new();
    let mut skipped = 0usize;
    let mut errors = Vec::new();
    for Listed { path, in_folder } in files::list_documents(&paths)? {
        let name = files::name(&path);
        if in_folder {
            let text = files::read_text(&path)?;
            if declared(&name, &text, "spec").as_deref() != Some(OUTPUT_SPEC) {
                skipped += 1;
                continue;
            }
        }
        match load_output_spec(&path) {
            Ok(spec) => refs.extend(spec_refs(&spec)),
            Err(e) => errors.push(J::from(json!({
                "file": name,
                "error": crate::answer::clip(&e.0, 200),
            }))),
        }
    }
    Ok(CoverageSpecs {
        refs,
        from: Some(origin),
        skipped,
        errors,
    })
}

/// BI dashboards: a JSON or YAML list of `{name, tables, metrics}`, or `{dashboards: [...]}`.
pub fn parse_dashboards(text: &str, label: &str) -> Result<Vec<CatalogDashboardRef>, ToolError> {
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text).trim_start();
    let value: Value = if trimmed.starts_with('{') || trimmed.starts_with('[') {
        serde_json::from_str(trimmed).ok()
    } else {
        serde_yaml::from_str::<serde_yaml::Value>(trimmed)
            .ok()
            .and_then(|v| serde_json::to_value(v).ok())
    }
    .ok_or_else(|| ToolError::new(format!("{label} is not valid JSON or YAML")))?;
    let list = match value {
        Value::Object(mut map) => map.remove("dashboards").unwrap_or(Value::Null),
        other => other,
    };
    serde_json::from_value(list).map_err(|_| {
        ToolError::new(format!(
            "{label} must be a list of dashboards, each {{name, tables, metrics}}"
        ))
    })
}

fn coverage_dashboards(p: &Project, args: &Args) -> Result<Vec<CatalogDashboardRef>, ToolError> {
    if let Some(text) = args.str("bi_dashboards_text") {
        check_size("bi_dashboards_text", text)?;
        return parse_dashboards(text, "bi_dashboards_text");
    }
    match args.str("bi_dashboards") {
        Some(given) => {
            let path = files::resolve(p, given)?;
            if !path.is_file() {
                return Err(ToolError::new("bi_dashboards must name a file"));
            }
            parse_dashboards(&files::read_text(&path)?, "bi_dashboards")
        }
        None => Ok(Vec::new()),
    }
}

fn run_semantic_coverage(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    let (malloy, malloy_from) = coverage_malloy(p, args)?;
    let (catalog_snapshot, catalog_from) = coverage_catalog(p, args)?;
    let CoverageSpecs {
        refs: output_specs,
        from: specs_from,
        skipped: specs_skipped,
        errors: spec_errors,
    } = coverage_output_specs(p, args)?;
    let bi_dashboards = coverage_dashboards(p, args)?;
    let profile = match args.str("profile_text") {
        Some(text) => {
            check_size("profile_text", text)?;
            Some(load_coverage_profile_json("inline", text).map_err(ToolError::new)?)
        }
        None => None,
    };
    let pipeline = pipeline_for(p, args)?;

    let input = SemanticCoverageInput {
        malloy: malloy.as_ref(),
        output_specs: &output_specs,
        catalog: catalog_snapshot.as_ref(),
        bi_dashboards: &bi_dashboards,
        profile,
    };
    let report = compute_semantic_coverage(&pipeline, &input);

    let layers: Vec<J> = report
        .layers
        .iter()
        .map(|l| {
            J::from(json!({
                "layer": l.layer,
                "covered": l.covered,
                "total": l.total,
                "ratio": l.ratio,
            }))
        })
        .collect();
    let uncovered_tables: Vec<J> = report
        .uncovered_tables
        .iter()
        .map(|t| J::from(json!(t)))
        .collect();
    let uncovered_measures: Vec<J> = report
        .uncovered_measures
        .iter()
        .map(|m| J::from(json!(m)))
        .collect();
    let catalog_findings: Vec<J> = report
        .catalog_findings
        .iter()
        .map(|f| {
            J::from(json!({
                "kind": f.kind,
                "entity_kind": f.entity_kind,
                "entity_name": f.entity_name,
                "reference": f.reference,
                "message": f.message,
            }))
        })
        .collect();

    let mut answer = Answer::new(format!(
        "Semantic coverage: {} SQLX model{}, {} Malloy source{}, {} Malloy measure{}, {} output spec output{}, {} uncovered table{}.",
        report.counts.sqlx_models,
        plural(report.counts.sqlx_models),
        report.counts.malloy_sources,
        plural(report.counts.malloy_sources),
        report.counts.malloy_measures,
        plural(report.counts.malloy_measures),
        report.counts.output_specs,
        plural(report.counts.output_specs),
        report.uncovered_tables.len(),
        plural(report.uncovered_tables.len()),
    ));
    let mut counts = serde_json::to_value(&report.counts).unwrap_or(Value::Null);
    if let (true, Some(counts)) = (specs_skipped > 0, counts.as_object_mut()) {
        counts.insert("skipped_documents".into(), json!(specs_skipped));
    }
    answer.field("counts", counts);
    let mut inputs = serde_json::Map::new();
    for (key, from) in [
        ("malloy", malloy_from),
        ("output_specs", specs_from),
        ("catalog", catalog_from),
    ] {
        if let Some(from) = from {
            inputs.insert(key.into(), json!(from));
        }
    }
    if !bi_dashboards.is_empty() {
        inputs.insert("bi_dashboards".into(), json!(bi_dashboards.len()));
    }
    if !inputs.is_empty() {
        answer.field("inputs", Value::Object(inputs));
    }
    answer.list("layers", Listing::page(&layers, 0, PAGE).cut_first());
    answer.list(
        "uncovered_tables",
        Listing::page(&uncovered_tables, args.offset(), PAGE).primary(),
    );
    if !uncovered_measures.is_empty() {
        answer.list(
            "uncovered_measures",
            Listing::page(&uncovered_measures, 0, PAGE).cut_first(),
        );
    }
    if !catalog_findings.is_empty() {
        answer.list(
            "catalog_findings",
            Listing::page(&catalog_findings, 0, PAGE).cut_first(),
        );
    }
    if !spec_errors.is_empty() {
        answer.list(
            "output_spec_errors",
            Listing::page(&spec_errors, 0, PAGE).cut_first(),
        );
    }
    if let Some(prof) = &report.profile {
        answer.field("profile", serde_json::to_value(prof).unwrap_or(Value::Null));
    }
    if malloy.is_none() {
        answer.unknown(
            "malloy_sources",
            "no malloy_text, models path or configured semantic.models was given",
        );
    }
    if !report.catalog_findings.is_empty() {
        answer.next("Reconcile catalog_findings so every metric source_ref and table exists.");
    } else if !report.uncovered_tables.is_empty() {
        answer.next(
            "Pass models= (or malloy_text=) and catalog= or add Malloy sources for uncovered SQLX models.",
        );
    } else {
        answer.next("All observed SQLX models and Malloy measures are covered.");
    }
    Ok(answer)
}
