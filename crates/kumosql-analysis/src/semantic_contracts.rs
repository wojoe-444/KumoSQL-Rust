//! Integration hooks connecting typed FD and stand-in contracts to KumoSQL's static analyses.
//!
//! * **Pick FDs → tie determinism** ([`check_pick_fd_ties`]): builds the canonical deduplication
//!   `QUALIFY ROW_NUMBER() OVER (PARTITION BY <determinant> ORDER BY <tie_breaker>) = 1` query for
//!   an [`FdKind::Pick`] contract and checks it with
//!   [`kumosql_prover::tie_determinism::check_query_ties_with`].
//! * **Entity FDs → prover schema / table facts** ([`entity_fds_to_prover_schema`],
//!   [`entity_fds_to_table_facts`], [`apply_entity_fds_to_prover_schema`]): converts valid
//!   [`FdKind::Entity`] contracts using [`FdContract::to_prover_fd`] so `simplify-fd` and `prove`
//!   can consume `kumosql/fd-contract/v1` documents directly.
//! * **FD contracts → consumers** ([`fd_contract_consumers`]): the models that read a dependent
//!   of an FD contract from its owner table, a related owner or a table its scoped aliases name,
//!   matching columns by name and alias. Table names resolve through
//!   [`crate::contract_tables`] (the project's Dataform naming settings included).
//! * **Stand-in contracts → consumer compliance** ([`check_stand_in_compliance`]): inspects every
//!   downstream model reading a `stand_in` table and classifies it as `compliant` (only reads
//!   columns covered by `keys` or `column_map`), `non_compliant` (reads unmapped columns or uses
//!   `SELECT *`), or `unknown` (query could not be parsed). The models that build the canonical
//!   table are not judged as consumers ([`canonical_owners`]).
//!
//! All checks run strictly offline on in-memory inputs.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_contracts::fd::{FdContract, FdContractError, FdKind, SortDirection};

use crate::contract_tables::{resolve_contract_table, ContractTableResolver, TableResolution};
use kumosql_contracts::stand_in::StandInContract;
use kumosql_pipeline::Pipeline;
use kumosql_prover::schema::{ProverSchema, TableFactsSpec, TableSchema};
use kumosql_prover::tie_determinism::{check_query_ties_with, TieFacts, TieKind};
use kumosql_sql::ast::{Query, SelectItem, SetExpr, Statement, TableFactor};
use kumosql_sql::quote_backtick_ident_escaped;
use serde::{Deserialize, Serialize};

/// Serializable view of a single tie-determinism finding for a `pick` FD contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickTieFinding {
    pub kind: String,
    pub function: String,
    pub location: String,
    pub detail: String,
    pub fix: String,
}

/// Result of checking whether a [`FdKind::Pick`] contract's `tie_breaker` is statically
/// deterministic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickTieCheckResult {
    pub contract_id: String,
    pub table: String,
    pub query_sql: String,
    pub deterministic: bool,
    pub findings: Vec<PickTieFinding>,
    pub judged_assuming: Vec<String>,
    pub sites_checked: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsupported: Option<String>,
}

/// An FD contract skipped when building prover schema / table facts entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedFdContract {
    pub contract_id: String,
    pub kind: String,
    pub reason: String,
}

/// Build the canonical deduplication `QUALIFY ROW_NUMBER() ... = 1` query for an [`FdKind::Pick`]
/// contract and verify tie-breaker determinism with [`check_query_ties_with`].
pub fn check_pick_fd_ties(
    contract: &FdContract,
    schema: Option<&ProverSchema>,
    extra_facts: Option<&TieFacts>,
) -> Result<PickTieCheckResult, FdContractError> {
    contract.validate()?;
    if contract.kind != FdKind::Pick {
        return Err(FdContractError {
            field: "kind".into(),
            message: format!(
                "tie-determinism checking requires kind `pick` (got `{}`)",
                contract.kind.as_str()
            ),
        });
    }

    if contract.tie_breaker.is_none() {
        // a predicate pick: whether one row is picked is a fact about the data, which the
        // contract's violation query checks; there is no ordering to analyse
        return Ok(PickTieCheckResult {
            contract_id: contract.id.clone(),
            table: contract
                .source_table
                .clone()
                .unwrap_or_else(|| contract.table.clone()),
            query_sql: String::new(),
            deterministic: false,
            findings: Vec::new(),
            judged_assuming: Vec::new(),
            sites_checked: 0,
            unsupported: Some(
                "the picked row is chosen by pick_predicate, not ordered by a tie_breaker: it is unique only when at most one row per determinant satisfies the predicate, which the contract's violation query checks (multiple_picked_rows)".to_string(),
            ),
        });
    }
    let query_sql = build_pick_dedup_query(contract)?;
    let query = kumosql_sql::parse_query(&query_sql).map_err(|_| FdContractError {
        field: "$".into(),
        message: "generated pick deduplication query failed to parse".into(),
    })?;
    let facts = merge_tie_facts(schema, extra_facts);
    let report = check_query_ties_with(&query, &facts);

    let findings = report
        .findings
        .iter()
        .map(|f| PickTieFinding {
            kind: tie_kind_str(f.kind).to_string(),
            function: f.function.clone(),
            location: f.location.clone(),
            detail: f.detail.clone(),
            fix: f.fix.clone(),
        })
        .collect();

    Ok(PickTieCheckResult {
        contract_id: contract.id.clone(),
        table: contract.table.clone(),
        query_sql,
        deterministic: report.deterministic(),
        findings,
        judged_assuming: report.judged_assuming,
        sites_checked: report.sites_checked,
        unsupported: report.unsupported,
    })
}

/// Build the canonical BigQuery deduplication query representing a `pick` FD contract.
pub fn build_pick_dedup_query(contract: &FdContract) -> Result<String, FdContractError> {
    contract.validate()?;
    let keys = contract
        .tie_breaker
        .as_ref()
        .ok_or_else(|| FdContractError {
            field: "tie_breaker".into(),
            message: "required and must be non-empty when kind is `pick`".into(),
        })?;
    // with a source table the pick happens there: its columns are read as the contract maps
    // them, and its scope filter (not the owner's filter) restricts the rows
    let source_cols: BTreeMap<String, String> = contract
        .source_columns()?
        .into_iter()
        .map(|(c, sql)| (c.to_ascii_lowercase(), sql))
        .collect();
    let read = |col: &str| -> String {
        source_cols
            .get(&col.to_ascii_lowercase())
            .cloned()
            .unwrap_or_else(|| quote_backtick_ident_escaped(col))
    };
    let mut proj_cols: Vec<String> = Vec::new();
    let mut seen = BTreeSet::new();
    for col in contract
        .determinant
        .iter()
        .chain(contract.dependents.iter())
    {
        if seen.insert(col.to_ascii_lowercase()) {
            if source_cols.is_empty() {
                proj_cols.push(quote_backtick_ident_escaped(col));
            } else {
                proj_cols.push(format!(
                    "{} AS {}",
                    read(col),
                    quote_backtick_ident_escaped(col)
                ));
            }
        }
    }
    let partition = contract
        .determinant
        .iter()
        .map(|c| read(c))
        .collect::<Vec<_>>()
        .join(", ");
    let order = keys
        .iter()
        .map(|k| {
            let dir = match k.direction {
                SortDirection::Asc => "ASC",
                SortDirection::Desc => "DESC",
            };
            let nulls = match k.nulls_first {
                Some(true) => " NULLS FIRST",
                Some(false) => " NULLS LAST",
                None => "",
            };
            format!("{} {dir}{nulls}", quote_backtick_ident_escaped(&k.column))
        })
        .collect::<Vec<_>>()
        .join(", ");
    let (table, filter) = match &contract.source_table {
        Some(source) => (
            quote_table_ident(source),
            contract.rule.as_ref().and_then(|r| r.scope_filter.as_ref()),
        ),
        None => (quote_table_ident(&contract.table), contract.filter.as_ref()),
    };
    let conds: Vec<String> = filter
        .into_iter()
        .chain(contract.pick_predicate.as_ref())
        .map(|f| format!("({f})"))
        .collect();
    let where_clause = if conds.is_empty() {
        String::new()
    } else {
        format!("\nWHERE {}", conds.join(" AND "))
    };
    Ok(format!(
        "SELECT {}\nFROM {table}{where_clause}\nQUALIFY ROW_NUMBER() OVER (PARTITION BY {partition} ORDER BY {order}) = 1",
        proj_cols.join(", ")
    ))
}

fn quote_table_ident(table: &str) -> String {
    table
        .split('.')
        .map(quote_backtick_ident_escaped)
        .collect::<Vec<_>>()
        .join(".")
}

fn tie_kind_str(kind: TieKind) -> &'static str {
    match kind {
        TieKind::Window => "window",
        TieKind::Limit => "limit",
        TieKind::Aggregate => "aggregate",
        TieKind::Approximate => "approximate",
        TieKind::Array => "array",
    }
}

fn merge_tie_facts(schema: Option<&ProverSchema>, extra: Option<&TieFacts>) -> TieFacts {
    let mut facts = TieFacts::default();
    if let Some(schema) = schema {
        for (table, spec) in &schema.tables {
            let key = table.to_ascii_lowercase();
            if !spec.unique_keys.is_empty() {
                facts
                    .unique_keys
                    .entry(key.clone())
                    .or_default()
                    .extend(spec.unique_keys.iter().cloned());
            }
            if !spec.not_null.is_empty() {
                facts
                    .not_null
                    .entry(key.clone())
                    .or_default()
                    .extend(spec.not_null.iter().cloned());
            }
            if !spec.types.is_empty() {
                let entry = facts.types.entry(key.clone()).or_default();
                for (col, ty) in &spec.types {
                    entry.insert(col.to_ascii_lowercase(), ty.clone());
                }
            }
            if !spec.functional_dependencies.is_empty() {
                facts
                    .functional_dependencies
                    .entry(key)
                    .or_default()
                    .extend(spec.functional_dependencies.iter().cloned());
            }
        }
    }
    if let Some(extra) = extra {
        for (table, uks) in &extra.unique_keys {
            facts
                .unique_keys
                .entry(table.to_ascii_lowercase())
                .or_default()
                .extend(uks.iter().cloned());
        }
        for (table, nn) in &extra.not_null {
            facts
                .not_null
                .entry(table.to_ascii_lowercase())
                .or_default()
                .extend(nn.iter().cloned());
        }
        for (table, tys) in &extra.types {
            let entry = facts.types.entry(table.to_ascii_lowercase()).or_default();
            for (col, ty) in tys {
                entry.insert(col.to_ascii_lowercase(), ty.clone());
            }
        }
        for (table, fds) in &extra.functional_dependencies {
            facts
                .functional_dependencies
                .entry(table.to_ascii_lowercase())
                .or_default()
                .extend(fds.iter().cloned());
        }
    }
    facts
}

/// Convert all valid [`FdKind::Entity`] contracts into a new [`ProverSchema`], returning any
/// skipped contracts (non-entity kinds or invalid entries).
pub fn entity_fds_to_prover_schema(
    contracts: &[FdContract],
) -> (ProverSchema, Vec<SkippedFdContract>) {
    let mut schema = ProverSchema::new();
    let skipped = apply_entity_fds_to_prover_schema(&mut schema, contracts);
    (schema, skipped)
}

/// Merge all valid [`FdKind::Entity`] contracts into an existing [`ProverSchema`] using
/// [`FdContract::to_prover_fd`], returning any skipped contracts.
pub fn apply_entity_fds_to_prover_schema(
    schema: &mut ProverSchema,
    contracts: &[FdContract],
) -> Vec<SkippedFdContract> {
    let mut skipped = Vec::new();
    for contract in contracts {
        if contract.kind != FdKind::Entity {
            skipped.push(SkippedFdContract {
                contract_id: contract.id.clone(),
                kind: contract.kind.as_str().to_string(),
                reason:
                    "only `entity` FD contracts lower directly to prover functional dependencies"
                        .to_string(),
            });
            continue;
        }
        match contract.to_prover_fd() {
            Ok(fd) => {
                let table = TableSchema {
                    functional_dependencies: vec![fd],
                    ..TableSchema::default()
                };
                schema.add_table(&contract.table, table);
            }
            Err(err) => {
                skipped.push(SkippedFdContract {
                    contract_id: contract.id.clone(),
                    kind: contract.kind.as_str().to_string(),
                    reason: err.to_string(),
                });
            }
        }
    }
    skipped
}

/// Convert all valid [`FdKind::Entity`] contracts into a table-keyed map of [`TableFactsSpec`]
/// entries ready for `simplify-fd`, `prove`, or JSON table-facts consumers.
pub fn entity_fds_to_table_facts(
    contracts: &[FdContract],
) -> (BTreeMap<String, TableFactsSpec>, Vec<SkippedFdContract>) {
    let mut out: BTreeMap<String, TableFactsSpec> = BTreeMap::new();
    let mut skipped = Vec::new();
    for contract in contracts {
        if contract.kind != FdKind::Entity {
            skipped.push(SkippedFdContract {
                contract_id: contract.id.clone(),
                kind: contract.kind.as_str().to_string(),
                reason: "only `entity` FD contracts lower directly to table facts".to_string(),
            });
            continue;
        }
        match contract.to_prover_fd() {
            Ok(fd) => {
                let key = contract.table.replace('`', "").trim().to_ascii_lowercase();
                let entry = out.entry(key).or_default();
                if !entry.functional_dependencies.contains(&fd) {
                    entry.functional_dependencies.push(fd);
                }
            }
            Err(err) => {
                skipped.push(SkippedFdContract {
                    contract_id: contract.id.clone(),
                    kind: contract.kind.as_str().to_string(),
                    reason: err.to_string(),
                });
            }
        }
    }
    (out, skipped)
}

/// Whether a downstream model reading a `stand_in` table stays inside the contract's mapped
/// columns and keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsumerComplianceStatus {
    /// Every column read from `stand_in` is in `keys` or `column_map[].stand_in` and no wildcard
    /// projection touches `stand_in`.
    Compliant,
    /// The model reads unmapped columns from `stand_in` or uses `SELECT *` against it.
    NonCompliant,
    /// The model references `stand_in` but its SQL could not be parsed to verify column reads.
    Unknown,
}

/// One downstream consumer's compliance against a [`StandInContract`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandInConsumerFinding {
    pub contract_id: String,
    pub stand_in: String,
    pub canonical: String,
    pub consumer_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    pub status: ConsumerComplianceStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns_read: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmapped_columns: Vec<String>,
    pub uses_select_star: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Aggregate result of checking downstream model consumers against one or more
/// [`StandInContract`]s.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandInComplianceReport {
    pub contracts_checked: usize,
    pub compliant_consumers: usize,
    pub non_compliant_consumers: usize,
    pub unknown_consumers: usize,
    pub findings: Vec<StandInConsumerFinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invalid_contracts: Vec<String>,
    /// Models that read the stand-in but build the canonical table itself: they legitimately read
    /// the stand-in and are not judged as consumers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_consumers: Vec<ExcludedStandInConsumer>,
    /// Columns a contract names that the project's model does not output.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub column_issues: Vec<StandInColumnIssue>,
}

/// A model left out of a contract's consumers, with the reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludedStandInConsumer {
    pub contract_id: String,
    pub model: String,
    pub reason: String,
}

/// A column a stand-in contract reads that the model it names does not output (only reported
/// when the model's output columns are fully known).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandInColumnIssue {
    pub contract_id: String,
    /// `stand_in` or `canonical`.
    pub side: String,
    pub model: String,
    pub column: String,
}

/// The models of `pipeline` that build the canonical table of `contract`: the model whose key is
/// the canonical table, and every action whose statements write it. They may read the stand-in
/// while the canonical table is built, so they are not consumers of it.
pub fn canonical_owners(contract: &StandInContract, pipeline: &Pipeline) -> BTreeSet<String> {
    let canonical_key = resolve_pipeline_table(&contract.canonical, pipeline);
    let mut owners: BTreeSet<String> = pipeline
        .models
        .keys()
        .filter(|k| k.eq_ignore_ascii_case(&canonical_key))
        .cloned()
        .collect();
    for (model, tables) in pipeline.table_writes() {
        if tables.iter().any(|t| {
            table_names_match(t, &canonical_key) || table_names_match(t, &contract.canonical)
        }) {
            owners.insert(model);
        }
    }
    owners
}

/// Contract columns the stand-in or canonical model does not output, when its outputs are known.
fn contract_column_issues(
    contract: &StandInContract,
    pipeline: &Pipeline,
) -> Vec<StandInColumnIssue> {
    let mut issues = Vec::new();
    let sides = [
        ("stand_in", &contract.stand_in, contract.stand_in_columns()),
        (
            "canonical",
            &contract.canonical,
            contract.canonical_columns(),
        ),
    ];
    for (side, table, columns) in sides {
        let key = resolve_pipeline_table(table, pipeline);
        let Some(model) = pipeline
            .models
            .keys()
            .find(|k| k.eq_ignore_ascii_case(&key))
        else {
            continue;
        };
        let outputs = pipeline.output_columns(model);
        if outputs.is_empty() || outputs.iter().any(|c| c == "*") {
            continue;
        }
        let known: BTreeSet<String> = outputs.iter().map(|c| c.to_ascii_lowercase()).collect();
        for column in columns {
            if !known.contains(&column) {
                issues.push(StandInColumnIssue {
                    contract_id: contract.id.clone(),
                    side: side.to_string(),
                    model: model.clone(),
                    column,
                });
            }
        }
    }
    issues
}

/// Classify every downstream query model in `pipeline` reading a `stand_in` table declared by
/// `contracts` as compliant, non-compliant, or unknown.
///
/// A reader is compliant when it reads only the columns the contract covers
/// ([`StandInContract::covered_stand_in_columns`]: bare keys and mapped columns, pivot columns
/// and the columns of `preconditions` and `stand_in_scope`). The models that build the canonical
/// table ([`canonical_owners`]) are listed in `excluded_consumers`, not judged. A function
/// stand-in (`stand_in_function`) has no table readers and is only validated.
pub fn check_stand_in_compliance(
    contracts: &[StandInContract],
    pipeline: &Pipeline,
) -> StandInComplianceReport {
    let mut report = StandInComplianceReport::default();
    let consumed = pipeline.consumed_columns();

    for contract in contracts {
        if contract.validate().is_err() {
            report.invalid_contracts.push(contract.id.clone());
            continue;
        }
        report.contracts_checked += 1;
        if contract.stand_in_function.is_some() {
            continue;
        }
        report
            .column_issues
            .extend(contract_column_issues(contract, pipeline));

        let allowed: BTreeSet<String> = contract.covered_stand_in_columns().into_iter().collect();
        let expression_only: BTreeSet<String> = contract
            .stand_in_columns()
            .into_iter()
            .filter(|c| !allowed.contains(c))
            .collect();

        let stand_in_key = resolve_pipeline_table(&contract.stand_in, pipeline);
        let owners = canonical_owners(contract, pipeline);

        for (model_key, model) in &pipeline.models {
            if !model.is_query() {
                continue;
            }
            if model_key.eq_ignore_ascii_case(&stand_in_key) {
                continue;
            }

            let depends_on_stand_in = model.dependencies.iter().any(|d| {
                let dk = d.key();
                table_names_match(&dk, &stand_in_key) || table_names_match(&dk, &contract.stand_in)
            });
            let read_cols: BTreeSet<String> = consumed
                .get(model_key)
                .map(|refs| {
                    refs.iter()
                        .filter(|r| {
                            table_names_match(&r.table, &stand_in_key)
                                || table_names_match(&r.table, &contract.stand_in)
                        })
                        .map(|r| r.column.to_ascii_lowercase())
                        .collect()
                })
                .unwrap_or_default();

            let (sql_refs_stand_in, uses_star, parse_failed) =
                inspect_model_for_stand_in(&model.sql, &stand_in_key, &contract.stand_in);

            if !depends_on_stand_in && read_cols.is_empty() && !sql_refs_stand_in {
                continue;
            }
            if owners.contains(model_key) {
                report.excluded_consumers.push(ExcludedStandInConsumer {
                    contract_id: contract.id.clone(),
                    model: model_key.clone(),
                    reason: "builds the canonical table, so it may read the stand-in".to_string(),
                });
                continue;
            }

            let columns_read: Vec<String> = read_cols.iter().cloned().collect();
            let unmapped_columns: Vec<String> = read_cols
                .iter()
                .filter(|c| !allowed.contains(c.as_str()))
                .cloned()
                .collect();

            let (status, reason) = if uses_star {
                (
                    ConsumerComplianceStatus::NonCompliant,
                    Some("reads stand_in with SELECT * (or qualified wildcard)".to_string()),
                )
            } else if !unmapped_columns.is_empty() {
                let inside: Vec<&str> = unmapped_columns
                    .iter()
                    .filter(|c| expression_only.contains(c.as_str()))
                    .map(String::as_str)
                    .collect();
                let reason = if inside.is_empty() {
                    "reads column(s) outside the stand-in contract column_map/keys".to_string()
                } else {
                    format!(
                        "reads column(s) outside the stand-in contract column_map/keys; {} appear only inside a mapped expression, whose raw value the contract does not state",
                        inside.join(", ")
                    )
                };
                (ConsumerComplianceStatus::NonCompliant, Some(reason))
            } else if parse_failed {
                (
                    ConsumerComplianceStatus::Unknown,
                    Some("consumer query could not be parsed to verify column reads".to_string()),
                )
            } else if columns_read.is_empty() {
                (
                    ConsumerComplianceStatus::Unknown,
                    Some("model depends on stand_in but no column reads were resolved".to_string()),
                )
            } else {
                (ConsumerComplianceStatus::Compliant, None)
            };

            match status {
                ConsumerComplianceStatus::Compliant => report.compliant_consumers += 1,
                ConsumerComplianceStatus::NonCompliant => report.non_compliant_consumers += 1,
                ConsumerComplianceStatus::Unknown => report.unknown_consumers += 1,
            }

            report.findings.push(StandInConsumerFinding {
                contract_id: contract.id.clone(),
                stand_in: contract.stand_in.clone(),
                canonical: contract.canonical.clone(),
                consumer_model: model_key.clone(),
                file: model.path.clone(),
                status,
                columns_read,
                unmapped_columns,
                uses_select_star: uses_star,
                reason,
            });
        }
    }

    report.findings.sort_by(|a, b| {
        (&a.contract_id, &a.consumer_model).cmp(&(&b.contract_id, &b.consumer_model))
    });
    report
        .excluded_consumers
        .sort_by(|a, b| (&a.contract_id, &a.model).cmp(&(&b.contract_id, &b.model)));
    report
}

/// The lower-case project key a contract table name resolves to ([`resolve_contract_table`]:
/// the project's own resolution, then its Dataform naming settings, then a unique table name),
/// or the cleaned name when it resolves to no one key.
fn resolve_pipeline_table(name: &str, pipeline: &Pipeline) -> String {
    match resolve_contract_table(pipeline, name).key {
        Some(key) => key.to_ascii_lowercase(),
        None => name.replace('`', "").trim().to_ascii_lowercase(),
    }
}

fn table_names_match(a: &str, b: &str) -> bool {
    let na = a.replace('`', "").trim().to_ascii_lowercase();
    let nb = b.replace('`', "").trim().to_ascii_lowercase();
    if na == nb {
        return true;
    }
    let (long, short) = if na.len() >= nb.len() {
        (&na, &nb)
    } else {
        (&nb, &na)
    };
    long.ends_with(&format!(".{short}"))
}

/// Inspect a model's SQL AST to check whether it references the stand-in table and whether it uses
/// `SELECT *` (or `alias.*`) against that table.
fn inspect_model_for_stand_in(
    sql: &str,
    stand_in_key: &str,
    raw_stand_in: &str,
) -> (bool, bool, bool) {
    let stmt = match kumosql_sql::parse_statement(sql) {
        Ok(s) => s,
        Err(_) => return (false, false, true),
    };
    let query = match stmt {
        Statement::Query(q) => q,
        _ => return (false, false, false),
    };
    let mut refs_stand_in = false;
    let mut uses_star = false;
    visit_query_for_stand_in(
        &query,
        stand_in_key,
        raw_stand_in,
        &mut refs_stand_in,
        &mut uses_star,
    );
    (refs_stand_in, uses_star, false)
}

fn visit_query_for_stand_in(
    query: &Query,
    stand_in_key: &str,
    raw_stand_in: &str,
    refs_stand_in: &mut bool,
    uses_star: &mut bool,
) {
    if let Some(with) = &query.with {
        for cte in &with.ctes {
            visit_query_for_stand_in(
                &cte.query,
                stand_in_key,
                raw_stand_in,
                refs_stand_in,
                uses_star,
            );
        }
    }
    visit_set_expr(
        &query.body,
        stand_in_key,
        raw_stand_in,
        refs_stand_in,
        uses_star,
    );
}

fn visit_set_expr(
    body: &SetExpr,
    stand_in_key: &str,
    raw_stand_in: &str,
    refs_stand_in: &mut bool,
    uses_star: &mut bool,
) {
    match body {
        SetExpr::Select(sel) => {
            let mut stand_in_aliases: BTreeSet<String> = BTreeSet::new();
            let mut local_refs = false;
            for item in &sel.from {
                collect_from_factor(
                    &item.relation,
                    stand_in_key,
                    raw_stand_in,
                    &mut local_refs,
                    uses_star,
                    &mut stand_in_aliases,
                );
                for join in &item.joins {
                    collect_from_factor(
                        &join.relation,
                        stand_in_key,
                        raw_stand_in,
                        &mut local_refs,
                        uses_star,
                        &mut stand_in_aliases,
                    );
                }
            }
            if local_refs {
                *refs_stand_in = true;
                for proj in &sel.projection {
                    match proj {
                        SelectItem::Wildcard(_) => {
                            *uses_star = true;
                        }
                        SelectItem::QualifiedWildcard { qualifier, .. } => {
                            let qual = kumosql_sql::printer::expr_to_sql(qualifier)
                                .replace('`', "")
                                .to_ascii_lowercase();
                            if stand_in_aliases.contains(&qual)
                                || table_names_match(&qual, stand_in_key)
                                || table_names_match(&qual, raw_stand_in)
                            {
                                *uses_star = true;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        SetExpr::SetOperation { left, right, .. } => {
            visit_set_expr(left, stand_in_key, raw_stand_in, refs_stand_in, uses_star);
            visit_set_expr(right, stand_in_key, raw_stand_in, refs_stand_in, uses_star);
        }
        SetExpr::Query(q) => {
            visit_query_for_stand_in(q, stand_in_key, raw_stand_in, refs_stand_in, uses_star);
        }
        _ => {}
    }
}

fn collect_from_factor(
    factor: &TableFactor,
    stand_in_key: &str,
    raw_stand_in: &str,
    local_refs: &mut bool,
    uses_star: &mut bool,
    aliases: &mut BTreeSet<String>,
) {
    match factor {
        TableFactor::Table { name, alias, .. } => {
            let tname = name.dotted();
            if table_names_match(&tname, stand_in_key) || table_names_match(&tname, raw_stand_in) {
                *local_refs = true;
                if let Some(a) = alias {
                    aliases.insert(a.value.to_ascii_lowercase());
                } else {
                    aliases.insert(tname.to_ascii_lowercase());
                    if let Some(tail) = tname.rsplit('.').next() {
                        aliases.insert(tail.to_ascii_lowercase());
                    }
                }
            }
        }
        TableFactor::Derived { subquery, .. } => {
            visit_query_for_stand_in(subquery, stand_in_key, raw_stand_in, local_refs, uses_star);
        }
        _ => {}
    }
}

// ------------------------------------------------------------------ FD contract consumers

/// A model that reads at least one dependent of an FD contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FdConsumer {
    pub contract_id: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// `owner`, `related_owner` or `alias_table`.
    pub role: String,
    /// The project key of the table it reads.
    pub table: String,
    /// The contract's columns it reads (determinant and dependents, by the contract's names).
    pub columns: Vec<String>,
    /// The aliases it reads them under, as `alias -> column`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub via_alias: Vec<String>,
}

/// How an FD contract's tables resolve in a project, and the models that read its dependents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FdConsumerReport {
    pub contract_id: String,
    pub owner: TableResolution,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<TableResolution>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_owners: Vec<TableResolution>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alias_tables: Vec<TableResolution>,
    pub consumers: Vec<FdConsumer>,
    /// Models left out because they build one of the contract's tables.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub builders: Vec<String>,
}

impl FdConsumerReport {
    /// Every table resolution of the report (owner, source, related owners, alias tables).
    pub fn resolutions(&self) -> impl Iterator<Item = &TableResolution> {
        std::iter::once(&self.owner)
            .chain(self.source.iter())
            .chain(self.related_owners.iter())
            .chain(self.alias_tables.iter())
    }

    /// The contract with every resolved table name replaced by its project key, for check SQL
    /// that runs against the project's tables.
    pub fn resolved_contract(&self, contract: &FdContract) -> FdContract {
        let names: BTreeMap<String, String> = self
            .resolutions()
            .filter_map(|r| {
                r.key
                    .as_ref()
                    .map(|k| (r.name.to_ascii_lowercase(), k.clone()))
            })
            .collect();
        contract.with_table_names(|t| {
            names
                .get(&t.replace('`', "").trim().to_ascii_lowercase())
                .cloned()
        })
    }
}

/// Resolve the tables of `contract` in `pipeline` and list the query models that read one of its
/// dependents from the owner table, a related owner, or a table a scoped alias names, matching
/// each column read by the contract's name and by its aliases ([`FdContract::names_in`]). Models
/// that build one of those tables are left out (listed in `builders`); models reading only the
/// source table or only determinant columns are not consumers.
pub fn fd_contract_consumers(
    contract: &FdContract,
    pipeline: &Pipeline,
    resolver: &ContractTableResolver<'_>,
) -> FdConsumerReport {
    let owner = resolver.resolve(&contract.table);
    let source = contract
        .source_table
        .as_deref()
        .map(|s| resolver.resolve(s));
    let related: Vec<TableResolution> = contract
        .related_owners
        .iter()
        .map(|o| resolver.resolve(o.table()))
        .collect();
    let alias_tables: Vec<TableResolution> = contract
        .alias_tables()
        .iter()
        .map(|t| resolver.resolve(t))
        .collect();

    // (project key, role, the name the contract writes)
    let mut tables: Vec<(String, &'static str, String)> = Vec::new();
    let mut add = |r: &TableResolution, role: &'static str| {
        if let Some(key) = &r.key {
            if !tables.iter().any(|(k, _, _)| k.eq_ignore_ascii_case(key)) {
                tables.push((key.clone(), role, r.name.clone()));
            }
        }
    };
    add(&owner, "owner");
    for r in &related {
        add(r, "related_owner");
    }
    for r in &alias_tables {
        add(r, "alias_table");
    }

    let mut builders: BTreeSet<String> = BTreeSet::new();
    let writes = pipeline.table_writes();
    for (key, _, _) in &tables {
        for model in pipeline.models.keys() {
            if model.eq_ignore_ascii_case(key) {
                builders.insert(model.clone());
            }
        }
        for (model, written) in &writes {
            if written.iter().any(|t| table_names_match(t, key)) {
                builders.insert(model.clone());
            }
        }
    }

    let dependents: BTreeSet<String> = contract
        .dependents
        .iter()
        .map(|d| d.to_ascii_lowercase())
        .collect();
    let consumed = pipeline.consumed_columns();
    let mut consumers = Vec::new();
    for (model_key, model) in &pipeline.models {
        if !model.is_query() || builders.contains(model_key) {
            continue;
        }
        let Some(refs) = consumed.get(model_key) else {
            continue;
        };
        for (key, role, written) in &tables {
            let read: BTreeSet<String> = refs
                .iter()
                .filter(|r| table_names_match(&r.table, key))
                .map(|r| r.column.to_ascii_lowercase())
                .collect();
            if read.is_empty() {
                continue;
            }
            let mut columns = Vec::new();
            let mut via_alias = Vec::new();
            for column in contract.determinant.iter().chain(&contract.dependents) {
                let names = contract.names_in(column, written);
                if let Some(hit) = names.iter().find(|n| read.contains(*n)) {
                    columns.push(column.clone());
                    if !hit.eq_ignore_ascii_case(column) {
                        via_alias.push(format!("{hit} -> {column}"));
                    }
                }
            }
            if !columns
                .iter()
                .any(|c| dependents.contains(&c.to_ascii_lowercase()))
            {
                continue;
            }
            consumers.push(FdConsumer {
                contract_id: contract.id.clone(),
                model: model_key.clone(),
                file: model.path.clone(),
                role: (*role).to_string(),
                table: key.clone(),
                columns,
                via_alias,
            });
        }
    }
    consumers.sort_by(|a, b| (&a.model, &a.table).cmp(&(&b.model, &b.table)));

    FdConsumerReport {
        contract_id: contract.id.clone(),
        owner,
        source,
        related_owners: related,
        alias_tables,
        consumers,
        builders: builders.into_iter().collect(),
    }
}

/// Replace the `stand_in` and `canonical` of each contract by the project key it resolves to
/// with `resolver` (logical names included), returning each resolution as
/// `(contract id, side, resolution)`. A side that does not resolve keeps its name. Use it before
/// [`check_stand_in_compliance`] when names are logical; Dataform naming is applied either way.
pub fn resolve_stand_in_tables(
    contracts: &mut [StandInContract],
    resolver: &ContractTableResolver<'_>,
) -> Vec<(String, &'static str, TableResolution)> {
    let mut out = Vec::new();
    for contract in contracts.iter_mut() {
        if contract.stand_in_function.is_some() {
            let r = resolver.resolve(&contract.canonical);
            if let Some(key) = r.key.clone() {
                contract.canonical = key;
            }
            out.push((contract.id.clone(), "canonical", r));
            continue;
        }
        for side in ["stand_in", "canonical"] {
            let name = if side == "stand_in" {
                &mut contract.stand_in
            } else {
                &mut contract.canonical
            };
            let r = resolver.resolve(name);
            if let Some(key) = r.key.clone() {
                *name = key;
            }
            out.push((contract.id.clone(), side, r));
        }
    }
    out
}
