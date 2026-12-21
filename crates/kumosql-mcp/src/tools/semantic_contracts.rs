//! Offline semantic contract and coverage tools:
//!
//! * `check_fd_contracts`: validates `kumosql/fd-contract/v1` YAML/JSON contracts and runs static
//!   tie-determinism checks on `pick` contracts.
//! * `check_stand_ins`: validates `kumosql/stand-in/v1` YAML/JSON contracts against the loaded
//!   project's pipeline models and reports compliant vs non-compliant downstream consumers.
//! * `semantic_coverage`: reports offline coverage across SQLX models, optional inline Malloy
//!   models, optional inline semantic catalog, and optional profile measurements.
//!
//! All three tools are closed-world (`open_world: false`), byte-bounded, and strictly in-memory:
//! they read no warehouse and write no files.

use std::collections::BTreeMap;

use kumosql_analysis::semantic_contracts::{
    check_pick_fd_ties, check_stand_in_compliance, ConsumerComplianceStatus,
};
use kumosql_analysis::semantic_coverage::{
    compute_semantic_coverage, load_coverage_profile_json, CatalogDashboardRef,
    SemanticCatalogSnapshot, SemanticCoverageInput,
};
use kumosql_assets::semantic_catalog::{parse_catalog_json, parse_catalog_yaml, SemanticCatalog};
use kumosql_contracts::fd::{FdContract, FdKind};
use kumosql_contracts::stand_in::StandInContract;
use kumosql_pipeline::malloy::read_malloy;
use kumosql_prover::schema::ProverSchema;
use kumosql_prover::tie_determinism::TieFacts;
use serde_json::{json, Value};

use crate::answer::{plural, Answer, Listing, ToolError};
use crate::json::J;
use crate::project::Project;
use crate::registry::{string, Args, Tool};
use crate::tools::PAGE;

/// Maximum inline YAML/JSON text accepted by these tools.
pub const MAX_INLINE_BYTES: usize = 256 * 1024;

/// Maximum number of contracts evaluated from one inline call.
pub const MAX_CONTRACTS: usize = 100;

/// Return the three offline semantic contract and coverage tools.
pub fn tools() -> Vec<Tool> {
    vec![
        check_fd_contracts_tool(),
        check_stand_ins_tool(),
        semantic_coverage_tool(),
    ]
}

fn check_fd_contracts_tool() -> Tool {
    Tool {
        name: "check_fd_contracts",
        title: "Validate FD contracts and pick tie-breakers",
        description: "Validates one or more kumosql/fd-contract/v1 YAML or JSON documents strictly offline. \
For `pick` contracts, builds the canonical deduplication QUALIFY ROW_NUMBER() query and checks \
whether the tie_breaker is statically deterministic using project unique keys plus any caller-supplied \
`facts`. For `entity` contracts, checks whether they lower cleanly to prover functional dependencies.",
        properties: vec![
            (
                "text",
                string("YAML or JSON kumosql/fd-contract/v1 contract text (single contract, JSON array, or `---`-separated YAML documents)."),
            ),
            (
                "source",
                string("Optional format hint filename ending in .json, .yaml, or .yml."),
            ),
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
        description: "Validates one or more kumosql/stand-in/v1 YAML or JSON documents offline and \
classifies every downstream model in the loaded project that reads the `stand_in` table as \
`compliant` (only reads columns in `keys`, `column_map`, a `pivot`, or the contract's \
preconditions and stand-in scope), `non_compliant` (reads unmapped columns or uses SELECT *), or \
`unknown` (query could not be parsed). The model that builds the canonical table is listed under \
`excluded_consumers`, not classified; a `stand_in_function` contract has no table consumers. \
`column_issues` lists contract columns a model with known output columns does not output.",
        properties: vec![
            (
                "text",
                string("YAML or JSON kumosql/stand-in/v1 contract text (single contract, JSON array, or `---`-separated YAML documents)."),
            ),
            (
                "source",
                string("Optional format hint filename ending in .json, .yaml, or .yml."),
            ),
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
        description: "Computes offline coverage across the loaded project's SQLX models, optional \
inline Malloy model text, optional inline kumosql/catalog/v1 document, and optional profile JSON \
measurements. Reports per-layer counts, ratios, top uncovered tables and measures, and catalog \
cross-check findings without reading a warehouse or editing specs.",
        properties: vec![
            (
                "malloy_text",
                string("Optional inline Malloy semantic model text to measure coverage against."),
            ),
            (
                "catalog_text",
                string("Optional inline kumosql/catalog/v1 YAML or JSON governance catalog text."),
            ),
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
fn split_contract_docs(source: &str, text: &str) -> Result<Vec<String>, ToolError> {
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text).trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let looks_json = source.to_ascii_lowercase().ends_with(".json")
        || trimmed.starts_with('[')
        || trimmed.starts_with('{');
    if looks_json {
        if trimmed.starts_with('[') {
            let items: Vec<Value> = serde_json::from_str(trimmed)
                .map_err(|_| ToolError::new("contract text is not valid JSON"))?;
            if items.len() > MAX_CONTRACTS {
                return Err(ToolError::new(format!(
                    "at most {MAX_CONTRACTS} contracts may be checked in one call"
                )));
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
    if docs.len() > MAX_CONTRACTS {
        return Err(ToolError::new(format!(
            "at most {MAX_CONTRACTS} contracts may be checked in one call"
        )));
    }
    Ok(docs)
}

fn build_tie_facts_from_project(
    p: &Project,
    facts_json: Option<&str>,
) -> Result<(Option<ProverSchema>, TieFacts), ToolError> {
    let mut extra = TieFacts::default();
    for (key, model) in &p.pipeline.models {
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
            extra.unique_keys.insert(lower, keys);
        }
    }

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

    Ok((schema, extra))
}

fn run_check_fd_contracts(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    let Some(text) = args.str("text") else {
        let mut answer = Answer::new(
            "No FD contract text was supplied; pass text= with one or more kumosql/fd-contract/v1 YAML or JSON documents.",
        );
        answer.count("contracts_checked", 0);
        answer.unknown(
            "fd_contracts",
            "no inline contract text was supplied (offline mode does not read contract files from disk)",
        );
        answer.next(
            "Call check_fd_contracts with text=... containing a kumosql/fd-contract/v1 document.",
        );
        return Ok(answer);
    };
    check_size("text", text)?;
    let source = args.str("source").unwrap_or("contracts.yaml");
    let (schema, extra_facts) = build_tie_facts_from_project(p, args.str("facts"))?;
    let docs = split_contract_docs(source, text)?;
    if docs.is_empty() {
        let mut answer = Answer::new("No FD contracts found in the supplied text.");
        answer.count("contracts_checked", 0);
        answer.next("Pass at least one kumosql/fd-contract/v1 contract in text=.");
        return Ok(answer);
    }

    let mut valid = 0usize;
    let mut invalid = 0usize;
    let mut pick_deterministic = 0usize;
    let mut pick_non_deterministic = 0usize;
    let mut entity_ready = 0usize;
    let mut results: Vec<J> = Vec::new();

    for (idx, doc) in docs.iter().enumerate() {
        match FdContract::from_str_auto(source, doc) {
            Ok(contract) => {
                valid += 1;
                let mut tie_status: Option<&'static str> = None;
                let mut tie_findings: Vec<Value> = Vec::new();
                let mut prover_ready = false;
                let mut fact_ready = false;

                match contract.kind {
                    FdKind::Pick => {
                        match check_pick_fd_ties(&contract, schema.as_ref(), Some(&extra_facts)) {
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

                results.push(J::from(json!({
                    "index": idx,
                    "id": contract.id,
                    "table": contract.table,
                    "kind": contract.kind.as_str(),
                    "valid": true,
                    "tie_status": tie_status,
                    "tie_findings": tie_findings,
                    "prover_fd_ready": prover_ready,
                    "fact_ready": fact_ready,
                })));
            }
            Err(err) => {
                invalid += 1;
                results.push(J::from(json!({
                    "index": idx,
                    "valid": false,
                    "field": err.field,
                    "error": err.message,
                })));
            }
        }
    }

    let total = docs.len();
    let mut answer = Answer::new(format!(
        "Checked {total} FD contract{}: {valid} valid, {invalid} invalid ({pick_deterministic} deterministic pick, {pick_non_deterministic} non-deterministic pick, {entity_ready} entity ready for prover).",
        plural(total)
    ));
    answer.count("contracts_checked", total);
    answer.count("valid", valid);
    answer.count("invalid", invalid);
    answer.count("pick_deterministic", pick_deterministic);
    answer.count("pick_non_deterministic", pick_non_deterministic);
    answer.count("entity_ready", entity_ready);
    answer.list(
        "results",
        Listing::page(&results, args.offset(), PAGE).primary(),
    );
    if pick_non_deterministic > 0 {
        answer.next(
            "Add a unique key column to each non-deterministic pick tie_breaker or supply table unique_keys via facts=.",
        );
    } else if invalid > 0 {
        answer.next("Fix the reported validation field errors and re-run check_fd_contracts.");
    } else {
        answer.next("Use valid entity FD contracts as prover facts for simplify-fd and prove.");
    }
    Ok(answer)
}

fn run_check_stand_ins(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    let Some(text) = args.str("text") else {
        let mut answer = Answer::new(
            "No stand-in contract text was supplied; pass text= with one or more kumosql/stand-in/v1 YAML or JSON documents.",
        );
        answer.count("contracts_checked", 0);
        answer.unknown(
            "stand_in_contracts",
            "no inline contract text was supplied (offline mode does not read contract files from disk)",
        );
        answer
            .next("Call check_stand_ins with text=... containing a kumosql/stand-in/v1 document.");
        return Ok(answer);
    };
    check_size("text", text)?;
    let source = args.str("source").unwrap_or("stand_ins.yaml");
    let docs = split_contract_docs(source, text)?;
    if docs.is_empty() {
        let mut answer = Answer::new("No stand-in contracts found in the supplied text.");
        answer.count("contracts_checked", 0);
        answer.next("Pass at least one kumosql/stand-in/v1 contract in text=.");
        return Ok(answer);
    }

    let mut contracts = Vec::new();
    let mut parse_errors: Vec<J> = Vec::new();
    for (idx, doc) in docs.iter().enumerate() {
        match StandInContract::from_str_auto(source, doc) {
            Ok(c) => contracts.push(c),
            Err(err) => parse_errors.push(J::from(json!({
                "index": idx,
                "field": err.field,
                "error": err.message,
            }))),
        }
    }

    let report = check_stand_in_compliance(&contracts, &p.pipeline);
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

fn catalog_to_snapshot(catalog: &SemanticCatalog) -> SemanticCatalogSnapshot {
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

fn run_semantic_coverage(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    let malloy = match args.str("malloy_text") {
        Some(text) => {
            check_size("malloy_text", text)?;
            Some(read_malloy(text, &BTreeMap::new()))
        }
        None => None,
    };
    let catalog_snapshot = match args.str("catalog_text") {
        Some(text) => {
            check_size("catalog_text", text)?;
            let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text).trim_start();
            let parsed = if trimmed.starts_with('{') {
                parse_catalog_json(trimmed)
            } else {
                parse_catalog_yaml(trimmed)
            }
            .map_err(|_| {
                ToolError::new("catalog_text is not a valid kumosql/catalog/v1 document")
            })?;
            Some(catalog_to_snapshot(&parsed))
        }
        None => None,
    };
    let profile = match args.str("profile_text") {
        Some(text) => {
            check_size("profile_text", text)?;
            Some(load_coverage_profile_json("inline", text).map_err(ToolError::new)?)
        }
        None => None,
    };

    let input = SemanticCoverageInput {
        malloy: malloy.as_ref(),
        output_specs: &[],
        catalog: catalog_snapshot.as_ref(),
        bi_dashboards: &[],
        profile,
    };
    let report = compute_semantic_coverage(&p.pipeline, &input);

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
        "Semantic coverage: {} SQLX model{}, {} Malloy source{}, {} Malloy measure{}, {} uncovered table{}.",
        report.counts.sqlx_models,
        plural(report.counts.sqlx_models),
        report.counts.malloy_sources,
        plural(report.counts.malloy_sources),
        report.counts.malloy_measures,
        plural(report.counts.malloy_measures),
        report.uncovered_tables.len(),
        plural(report.uncovered_tables.len()),
    ));
    answer.field(
        "counts",
        serde_json::to_value(&report.counts).unwrap_or(Value::Null),
    );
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
    if let Some(prof) = &report.profile {
        answer.field("profile", serde_json::to_value(prof).unwrap_or(Value::Null));
    }
    if malloy.is_none() {
        answer.unknown(
            "malloy_sources",
            "no malloy_text was supplied (offline mode does not read .malloy files from disk)",
        );
    }
    if !report.catalog_findings.is_empty() {
        answer.next("Reconcile catalog_findings so every metric source_ref and table exists.");
    } else if !report.uncovered_tables.is_empty() {
        answer.next(
            "Pass malloy_text= and catalog_text= or add Malloy sources for uncovered SQLX models.",
        );
    } else {
        answer.next("All observed SQLX models and Malloy measures are covered.");
    }
    Ok(answer)
}
