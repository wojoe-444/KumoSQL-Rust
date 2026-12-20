//! Stand-in moves: rewrite the readers of a `stand_in` table onto its `canonical` table under a
//! typed `kumosql/stand-in/v1` contract ([`StandInContract`]).
//!
//! A stand-in contract says that two tables hold the same rows under a column mapping. That is a
//! claim about the **data**, not something a proof over the SQL can show, so rewriting a reader
//! from `stand_in` to `canonical` rests on it as a `data` assumption: it is applied only when the
//! caller admits data assumptions (`--admit data`, [`AdmissionPolicy::authorized_facts`]), and the
//! contract's read-only check SQL ([`StandInContract::violation_sql`]) is reported with every
//! rewrite it refuses, so the caller can confirm the contract on the warehouse.
//!
//! A reader is rewritten only when every one of these holds:
//!
//! * it is **compliant** ([`check_stand_in_compliance`]): it reads only `keys` and
//!   `column_map[].stand_in` columns of the stand-in, never `SELECT *` against it;
//! * the contract makes the canonical table **return the same rows** for it: `mode: equivalent`
//!   with `key_coverage: exact` and no non-zero `tolerance` (any reader), or `mode: consistent`
//!   with `key_coverage: exact` and no tolerance for a reader of key columns only. `subset` and
//!   `superset` coverage change which rows a scan, join or aggregate sees, and a tolerance lets
//!   values differ: those are reported as **unverified**, with the check SQL;
//! * every **precondition** of the contract is implied by the `WHERE` of each query block that
//!   reads the stand-in (proved with [`kumosql_prover::logic::implies`]), with no outer join in
//!   that block;
//! * the reader is an action the reduction may rewrite (not pinned, generated, incremental, ...).
//!
//! The rewrite points each read of the stand-in at the canonical table (as `${ref(...)}`, as the
//! project writes it) and renames each mapped column, keeping the names of the reader's output
//! columns (`total_amount AS gross_amt`). The rest of the reduction then proves everything else
//! against the rewritten project as usual: a stand-in no output reads any more is dropped with
//! everything only it reads.
//!
//! Nothing here reads or writes files.

use std::ops::ControlFlow;

use kumosql_analysis::semantic_contracts::{
    check_stand_in_compliance, ConsumerComplianceStatus, StandInConsumerFinding,
};
use kumosql_contracts::stand_in::{KeyCoverage, StandInContract, StandInMode};
use kumosql_prover::logic::{implies, PredicateFacts};
use kumosql_sql::expr_walk::{visit_expr_mut_top_down, visit_queries_mut_cf, TopDown};

use super::*;

/// The assumption category a stand-in rewrite rests on.
pub const STAND_IN_CATEGORY: &str = "data";

/// A refusal code: the contract does not hold for the reader as far as the SQL shows, or the
/// rewrite was not admitted.
pub mod codes {
    /// Data assumptions were not admitted (`--admit data`).
    pub const DATA_NOT_ADMITTED: &str = "data_not_admitted";
    /// The reader reads columns outside `keys`/`column_map`, or `SELECT *` against the stand-in.
    pub const CONSUMER_NOT_COMPLIANT: &str = "consumer_not_compliant";
    /// The reader's reads of the stand-in could not be resolved.
    pub const UNKNOWN_READER: &str = "unknown_reader";
    /// `key_coverage` is `subset` or `superset`: the canonical table may return other rows.
    pub const KEY_COVERAGE_UNVERIFIED: &str = "key_coverage_unverified";
    /// A mapped column allows a non-zero numeric tolerance.
    pub const TOLERANCE: &str = "tolerance";
    /// `mode: consistent` and the reader reads mapped values (which may differ where NULL).
    pub const CONSISTENT_VALUES_UNVERIFIED: &str = "consistent_values_unverified";
    /// A precondition of the contract is not shown to hold for the rows the reader reads.
    pub const PRECONDITIONS_UNVERIFIED: &str = "preconditions_unverified";
    /// The canonical table is not an action or declaration of the project.
    pub const CANONICAL_NOT_IN_PROJECT: &str = "canonical_not_in_project";
    /// The stand-in table is not an action or declaration of the project.
    pub const STAND_IN_NOT_IN_PROJECT: &str = "stand_in_not_in_project";
    /// No action reads the stand-in table.
    pub const NO_READERS: &str = "no_readers";
    /// The reader stays as written (pinned, generated, incremental, operations, ...).
    pub const READER_KEPT_AS_WRITTEN: &str = "reader_kept_as_written";
    /// The reader's query has a shape the rewrite does not handle.
    pub const REWRITE_NOT_SUPPORTED: &str = "rewrite_not_supported";
    /// The caller excluded the move (`exclude_moves`).
    pub const EXCLUDED: &str = "excluded";
    /// The contract is not valid.
    pub const INVALID_CONTRACT: &str = "invalid_contract";
}

/// The assumption a rewrite under `contract` rests on, as listed on proofs and verdicts.
pub fn stand_in_assumption(contract: &StandInContract) -> String {
    let scope = if contract.preconditions.is_empty() {
        ""
    } else {
        " within its preconditions"
    };
    format!(
        "stand-in contract {}: {} returns the rows of {} on keys ({}) and column_map ({}, key_coverage {}){scope} (admitted data fact; its check SQL returns no rows)",
        contract.id,
        contract.canonical,
        contract.stand_in,
        contract.keys.join(", "),
        contract.mode.as_str(),
        contract.key_coverage.as_str(),
    )
}

/// Merge stand-in contracts from several sources: the same id twice is kept once when both are
/// identical and refused when they differ.
pub fn merge_stand_in_contracts(
    groups: impl IntoIterator<Item = StandInContract>,
) -> Result<Vec<StandInContract>, ReductionError> {
    let mut out: Vec<StandInContract> = Vec::new();
    for contract in groups {
        match out.iter().find(|c| c.id == contract.id) {
            Some(existing) if *existing == contract => {}
            Some(_) => {
                return Err(ReductionError(format!(
                    "two different stand-in contracts have the id {}",
                    contract.id
                )))
            }
            None => out.push(contract),
        }
    }
    Ok(out)
}

/// One rewrite the pass applied.
#[derive(Debug, Clone)]
pub(super) struct Applied {
    pub contract: StandInContract,
    pub reader: String,
    pub stand_in: String,
    pub canonical: String,
    pub path: Option<String>,
    pub move_text: String,
}

impl Applied {
    pub fn to_json(&self) -> Value {
        let columns: Vec<Value> = self
            .contract
            .column_map
            .iter()
            .map(|m| json!({"stand_in": m.stand_in, "canonical": m.canonical}))
            .collect();
        json!({
            "contract": self.contract.id,
            "stand_in": self.stand_in,
            "canonical": self.canonical,
            "reader": self.reader,
            "file": self.path,
            "columns": columns,
            "id": crate::table_minimizer::move_id(&self.move_text),
            "move": self.move_text,
            "category": STAND_IN_CATEGORY,
            "assumption": stand_in_assumption(&self.contract),
        })
    }
}

/// What the stand-in pass did to one project state.
#[derive(Debug, Clone, Default)]
pub(super) struct Pass {
    /// The state's files after the rewrites (the original files when nothing was rewritten).
    pub files: BTreeMap<String, String>,
    pub applied: Vec<Applied>,
    /// Every refusal: `{contract, stand_in, canonical, status, reasons: [{code, detail}], sql,
    /// reader?, file?, unmapped_columns?, uses_select_star?}` (see [`check_entry`]).
    pub checks: Vec<Value>,
}

impl Pass {
    pub fn changed(&self) -> bool {
        !self.applied.is_empty()
    }

    pub fn rewrites_json(&self) -> Vec<Value> {
        self.applied.iter().map(Applied::to_json).collect()
    }

    /// Distinct contracts the pass applied.
    pub fn applied_contracts(&self) -> Vec<StandInContract> {
        let mut out: Vec<StandInContract> = Vec::new();
        for a in &self.applied {
            if !out.iter().any(|c| c.id == a.contract.id) {
                out.push(a.contract.clone());
            }
        }
        out
    }
}

/// A refusal of one reader (or of every reader of a contract).
#[derive(Debug, Clone)]
struct Refusal {
    status: &'static str,
    reasons: Vec<(&'static str, String)>,
}

impl Refusal {
    fn refused(code: &'static str, reason: impl Into<String>) -> Self {
        Refusal {
            status: "refused",
            reasons: vec![(code, reason.into())],
        }
    }

    fn unverified(code: &'static str, reason: impl Into<String>) -> Self {
        Refusal {
            status: "unverified",
            reasons: vec![(code, reason.into())],
        }
    }

    fn not_applicable(code: &'static str, reason: impl Into<String>) -> Self {
        Refusal {
            status: "not_applicable",
            reasons: vec![(code, reason.into())],
        }
    }

    fn unsupported(reason: impl Into<String>) -> Self {
        Refusal::refused(codes::REWRITE_NOT_SUPPORTED, reason)
    }
}

/// The project key a contract's table names: a model or a declared source.
fn resolve_table(project: &Project, name: &str) -> Option<String> {
    let cleaned = name.replace('`', "");
    if let Some(key) = project.pipeline.resolve(&cleaned) {
        return Some(key);
    }
    let lower = cleaned.to_lowercase();
    let suffix = format!(".{lower}");
    let mut matches = project
        .pipeline
        .models
        .keys()
        .chain(project.pipeline.sources.keys())
        .filter(|k| {
            let k = k.to_lowercase();
            k == lower || k.ends_with(&suffix)
        });
    match (matches.next(), matches.next()) {
        (Some(found), None) => Some(found.clone()),
        _ => None,
    }
}

/// The names `written_sql` needs to write a table read back as `${ref(...)}`.
fn writer_names(project: &Project) -> BTreeMap<String, Vec<String>> {
    let mut names: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for key in project
        .pipeline
        .models
        .keys()
        .chain(project.pipeline.sources.keys())
    {
        names
            .entry(key.rsplit('.').next().unwrap_or(key).to_lowercase())
            .or_default()
            .push(key.clone());
    }
    names
}

/// Run every contract over `project`. Rewrites are applied only when the policy admits data
/// assumptions; otherwise each one that would have applied is refused with `data_not_admitted`.
pub(super) fn run(
    project: &Project,
    contracts: &[StandInContract],
    options: &ReduceOptions,
) -> Pass {
    let admitted = options.admission.authorized_facts;
    let mut pass = Pass {
        files: project.files.clone(),
        ..Pass::default()
    };
    if contracts.is_empty() {
        return pass;
    }
    let report = check_stand_in_compliance(contracts, &project.pipeline);
    let findings: BTreeMap<(String, String), &StandInConsumerFinding> = report
        .findings
        .iter()
        .map(|f| ((f.contract_id.clone(), f.consumer_model.clone()), f))
        .collect();
    let mut leave = generated_to_leave(project, options);
    leave.extend(pinned_to_leave(project, options).unwrap_or_default());
    let mut sql: BTreeMap<String, String> = BTreeMap::new();
    let resolve = |name: &str| project.pipeline.resolve(name);

    for contract in contracts {
        let entry = |refusal: &Refusal, reader: Option<&str>| -> Value {
            let finding = reader.and_then(|r| findings.get(&(contract.id.clone(), r.to_string())));
            let file = reader
                .and_then(|r| project.pipeline.models.get(r))
                .and_then(|m| m.path.clone());
            check_entry(contract, refusal, reader, file.as_deref(), finding.copied())
        };
        if contract.validate().is_err() {
            pass.checks.push(entry(
                &Refusal::refused(
                    codes::INVALID_CONTRACT,
                    "the contract is not a valid kumosql/stand-in/v1 document",
                ),
                None,
            ));
            continue;
        }
        let Some(stand_in_key) = resolve_table(project, &contract.stand_in) else {
            pass.checks.push(entry(
                &Refusal::not_applicable(
                    codes::STAND_IN_NOT_IN_PROJECT,
                    "the stand-in table is not an action or declaration of the project",
                ),
                None,
            ));
            continue;
        };
        let canonical_key = resolve_table(project, &contract.canonical);
        let upstream = project.pipeline.upstream();
        let mut readers: Vec<String> = project
            .pipeline
            .models
            .iter()
            .filter(|(key, model)| {
                **key != stand_in_key
                    && model.kind != ModelKind::Assertion
                    && (project
                        .reads
                        .get(*key)
                        .is_some_and(|r| r.contains(&stand_in_key))
                        || upstream
                            .get(*key)
                            .is_some_and(|r| r.contains(&stand_in_key))
                        || findings.contains_key(&(contract.id.clone(), (*key).clone())))
            })
            .map(|(key, _)| key.clone())
            .collect();
        readers.sort();
        if readers.is_empty() {
            pass.checks.push(entry(
                &Refusal::not_applicable(
                    codes::NO_READERS,
                    "no action of the project reads the stand-in table",
                ),
                None,
            ));
            continue;
        }
        if let Some(refusal) = contract_refusal(contract, canonical_key.as_deref(), admitted) {
            pass.checks.push(entry(&refusal, None));
            continue;
        }
        for reader in &readers {
            let finding = findings
                .get(&(contract.id.clone(), reader.clone()))
                .copied();
            let move_text = format!(
                "stand-in {reader}: read {} for {stand_in_key} (contract {})",
                canonical_key.as_deref().unwrap_or(&contract.canonical),
                contract.id
            );
            let id = crate::table_minimizer::move_id(&move_text);
            let mut refusal = reader_refusal(project, &leave, contract, reader, finding);
            let mut rewritten = None;
            if refusal.is_none() {
                let canonical = canonical_key.as_deref().unwrap_or_default();
                let current = sql
                    .get(reader)
                    .cloned()
                    .unwrap_or_else(|| project.sql[reader].clone());
                match rewrite_sql(&current, &stand_in_key, canonical, contract, &resolve) {
                    Ok(text) => rewritten = Some(text),
                    Err(why) => refusal = Some(why),
                }
            }
            if refusal.is_none()
                && options
                    .exclude_moves
                    .iter()
                    .any(|e| *e == id || *e == move_text)
            {
                refusal = Some(Refusal::refused(
                    codes::EXCLUDED,
                    "the caller excluded this move",
                ));
            }
            if refusal.is_none() && !admitted {
                refusal = Some(Refusal::refused(
                    codes::DATA_NOT_ADMITTED,
                    DATA_NOT_ADMITTED_DETAIL,
                ));
            }
            match (refusal, rewritten) {
                (Some(refusal), _) => pass.checks.push(entry(&refusal, Some(reader))),
                (None, Some(text)) => {
                    sql.insert(reader.clone(), text);
                    pass.applied.push(Applied {
                        contract: contract.clone(),
                        reader: reader.clone(),
                        stand_in: stand_in_key.clone(),
                        canonical: canonical_key.clone().unwrap_or_default(),
                        path: project.pipeline.models[reader].path.clone(),
                        move_text,
                    });
                }
                (None, None) => {}
            }
        }
    }

    // write the rewritten readers back into their files
    let names = writer_names(project);
    let known: BTreeMap<String, String> = project
        .pipeline
        .models
        .keys()
        .chain(project.pipeline.sources.keys())
        .map(|k| (k.to_lowercase(), k.clone()))
        .collect();
    let write_resolve = |name: &str| -> Option<String> {
        known
            .get(&name.to_lowercase())
            .cloned()
            .or_else(|| project.pipeline.resolve(name))
    };
    let mut failed: BTreeSet<String> = BTreeSet::new();
    for (reader, text) in &sql {
        let model = &project.pipeline.models[reader];
        let Some(path) = model.path.clone() else {
            failed.insert(reader.clone());
            continue;
        };
        let Ok(body) = written_sql(project, text, &write_resolve, &names, &BTreeSet::new()) else {
            failed.insert(reader.clone());
            continue;
        };
        let original = project.texts.get(reader).cloned().unwrap_or_default();
        pass.files.insert(path, with_body(&original, &body));
    }
    if !failed.is_empty() {
        let (kept, dropped): (Vec<Applied>, Vec<Applied>) = std::mem::take(&mut pass.applied)
            .into_iter()
            .partition(|a| !failed.contains(&a.reader));
        pass.applied = kept;
        for a in dropped {
            if let Some(path) = &a.path {
                if let Some(text) = project.files.get(path) {
                    pass.files.insert(path.clone(), text.clone());
                }
            }
            pass.checks.push(check_entry(
                &a.contract,
                &Refusal::unsupported(
                    "the rewritten query could not be written back into its file",
                ),
                Some(&a.reader),
                a.path.as_deref(),
                None,
            ));
        }
    }
    pass
}

/// Why no reader of `contract` can be rewritten, whatever it reads: every reason at once.
fn contract_refusal(
    contract: &StandInContract,
    canonical: Option<&str>,
    admitted: bool,
) -> Option<Refusal> {
    let mut reasons: Vec<(&'static str, String)> = Vec::new();
    let mut status = "unverified";
    if canonical.is_none() {
        status = "not_applicable";
        reasons.push((
            codes::CANONICAL_NOT_IN_PROJECT,
            "the canonical table is not an action or declaration of the project, so a reader cannot be pointed at it".into(),
        ));
    }
    if contract.key_coverage != KeyCoverage::Exact {
        reasons.push((
            codes::KEY_COVERAGE_UNVERIFIED,
            format!(
                "key_coverage {}: the canonical table may return rows the stand-in does not (or the reverse), which changes what a scan, join or aggregate returns; run the check SQL and narrow the reader by hand",
                contract.key_coverage.as_str()
            ),
        ));
    }
    let tolerant: Vec<String> = contract
        .column_map
        .iter()
        .enumerate()
        .filter(|(_, m)| m.tolerance.is_some_and(|t| t > 0.0))
        .map(|(i, _)| format!("column_map[{i}]"))
        .collect();
    if !tolerant.is_empty() {
        reasons.push((
            codes::TOLERANCE,
            format!(
                "{} allow a non-zero numeric tolerance, so the canonical values may differ from the stand-in's",
                tolerant.join(", ")
            ),
        ));
    }
    if reasons.is_empty() {
        return None;
    }
    if !admitted {
        reasons.insert(
            0,
            (codes::DATA_NOT_ADMITTED, DATA_NOT_ADMITTED_DETAIL.into()),
        );
    }
    Some(Refusal { status, reasons })
}

const DATA_NOT_ADMITTED_DETAIL: &str = "reading the canonical table instead rests on the stand-in contract, a data assumption the SQL cannot prove: admit it with --admit data after running the check SQL";

/// One refusal as reported in `stand_in_checks`: the contract, why (typed codes with a sentence
/// that names columns, never values), the reader it concerns when it concerns one, and the
/// contract's read-only check SQL (`sql`, or `sql_error`: the field that kept it from being
/// built).
fn check_entry(
    contract: &StandInContract,
    refusal: &Refusal,
    reader: Option<&str>,
    file: Option<&str>,
    finding: Option<&StandInConsumerFinding>,
) -> Value {
    let mut out = json!({
        "contract": contract.id,
        "stand_in": contract.stand_in,
        "canonical": contract.canonical,
        "status": refusal.status,
        "reasons": refusal
            .reasons
            .iter()
            .map(|(code, detail)| json!({"code": code, "detail": detail}))
            .collect::<Vec<_>>(),
    });
    if let Some(reader) = reader {
        out["reader"] = json!(reader);
    }
    if let Some(file) = file {
        out["file"] = json!(file);
    }
    if let Some(finding) = finding {
        if !finding.unmapped_columns.is_empty() {
            out["unmapped_columns"] = json!(finding.unmapped_columns);
        }
        if finding.uses_select_star {
            out["uses_select_star"] = json!(true);
        }
    }
    match contract.violation_sql() {
        Ok(sql) => out["sql"] = json!(sql),
        Err(error) => out["sql_error"] = json!(error.field),
    }
    out
}

/// Why this reader cannot be rewritten under a contract that otherwise could apply.
fn reader_refusal(
    project: &Project,
    leave: &BTreeMap<String, String>,
    contract: &StandInContract,
    reader: &str,
    finding: Option<&StandInConsumerFinding>,
) -> Option<Refusal> {
    let fixed = fixed_reason(project, leave, reader);
    if !fixed.is_empty() {
        return Some(Refusal::refused(
            codes::READER_KEPT_AS_WRITTEN,
            format!("the reader stays as written: {fixed}"),
        ));
    }
    let Some(finding) = finding else {
        return Some(Refusal::refused(
            codes::UNKNOWN_READER,
            "the reader's reads of the stand-in table could not be resolved",
        ));
    };
    match finding.status {
        ConsumerComplianceStatus::Compliant => {}
        ConsumerComplianceStatus::NonCompliant if finding.uses_select_star => {
            return Some(Refusal::refused(
                codes::CONSUMER_NOT_COMPLIANT,
                "the reader reads the stand-in table with SELECT * (or a qualified wildcard), so it may read columns outside the contract",
            ))
        }
        ConsumerComplianceStatus::NonCompliant => {
            return Some(Refusal::refused(
                codes::CONSUMER_NOT_COMPLIANT,
                format!(
                    "the reader reads column(s) outside the contract's keys and column_map: {}",
                    finding.unmapped_columns.join(", ")
                ),
            ))
        }
        ConsumerComplianceStatus::Unknown => {
            return Some(Refusal::refused(
                codes::UNKNOWN_READER,
                finding
                    .reason
                    .clone()
                    .unwrap_or_else(|| "the reader's column reads could not be verified".into()),
            ))
        }
    }
    if contract.mode == StandInMode::Consistent {
        let keys: BTreeSet<String> = contract.keys.iter().map(|k| k.to_lowercase()).collect();
        if finding.columns_read.iter().any(|c| !keys.contains(c)) {
            return Some(Refusal::unverified(
                codes::CONSISTENT_VALUES_UNVERIFIED,
                "mode consistent: mapped values may differ where either side is NULL, so only a reader of key columns alone is rewritten; run the check SQL",
            ));
        }
    }
    None
}

// ---------------------------------------------------------------------------------- the rewrite

struct Ctx<'a> {
    stand_in: &'a str,
    canonical: &'a str,
    /// Lower-case stand-in column -> canonical column, for the columns whose name changes.
    renamed: BTreeMap<String, String>,
    resolve: &'a dyn Fn(&str) -> Option<String>,
    ctes: BTreeSet<String>,
    preconditions: Vec<Expr>,
}

/// `sql` (a reader's query) reading `canonical` wherever it read `stand_in`, mapped columns
/// renamed. Refused (with the reason) when the query has a shape the rewrite does not handle or
/// a precondition of the contract is not shown to hold for a block that reads the stand-in.
fn rewrite_sql(
    sql: &str,
    stand_in: &str,
    canonical: &str,
    contract: &StandInContract,
    resolve: &dyn Fn(&str) -> Option<String>,
) -> Result<String, Refusal> {
    let mut query = crate::sqltools::query_or_error(sql)
        .map_err(|_| Refusal::unsupported("the reader is not one query the rewrite can read"))?;
    let ctes = cte_names(&query);
    let last = |key: &str| key.rsplit('.').next().unwrap_or(key).to_lowercase();
    if ctes.contains(&last(stand_in)) || ctes.contains(&last(canonical)) {
        return Err(Refusal::unsupported(
            "a WITH table of the reader has the name of the stand-in or canonical table",
        ));
    }
    let mut renamed = BTreeMap::new();
    for m in &contract.column_map {
        if !m.stand_in.eq_ignore_ascii_case(&m.canonical) {
            renamed.insert(m.stand_in.to_lowercase(), m.canonical.clone());
        }
    }
    let mut preconditions = Vec::new();
    if !contract.preconditions.is_empty() {
        let same_name: BTreeSet<String> = contract
            .keys
            .iter()
            .map(|k| k.to_lowercase())
            .chain(
                contract
                    .column_map
                    .iter()
                    .filter(|m| m.stand_in.eq_ignore_ascii_case(&m.canonical))
                    .map(|m| m.stand_in.to_lowercase()),
            )
            .collect();
        for text in &contract.preconditions {
            let parsed = kumosql_sql::parse_expr(text).map_err(|_| {
                Refusal::unverified(
                    codes::PRECONDITIONS_UNVERIFIED,
                    "a precondition could not be read",
                )
            })?;
            let normal = normalize_precondition(&parsed, &same_name).ok_or_else(|| {
                Refusal::unverified(
                    codes::PRECONDITIONS_UNVERIFIED,
                    "a precondition reads a column that is not a key or a column of the same name on both sides, so it cannot be checked on the reader",
                )
            })?;
            preconditions.push(normal);
        }
    }
    let ctx = Ctx {
        stand_in,
        canonical,
        renamed,
        resolve,
        ctes,
        preconditions,
    };
    let mut reads = 0usize;
    let flow = visit_queries_mut_cf(
        &mut query,
        &mut |q: &mut Query| match rewrite_block(q, &ctx) {
            Ok(n) => {
                reads += n;
                ControlFlow::Continue(())
            }
            Err(refusal) => ControlFlow::Break(refusal),
        },
    );
    if let ControlFlow::Break(refusal) = flow {
        return Err(refusal);
    }
    if reads == 0 {
        return Err(Refusal::unsupported(
            "no read of the stand-in table was found in the reader's query",
        ));
    }
    let left = crate::sqltools::physical_reads(&query)
        .iter()
        .any(|t| resolve(t).as_deref() == Some(stand_in));
    if left {
        return Err(Refusal::unsupported(
            "a read of the stand-in table is in a part of the query the rewrite does not reach",
        ));
    }
    Ok(print(&query))
}

/// A precondition with every column unqualified and lower case, or `None` when it reads a column
/// outside `allowed` or a qualified one.
fn normalize_precondition(expr: &Expr, allowed: &BTreeSet<String>) -> Option<Expr> {
    let mut out = expr.clone();
    let mut ok = true;
    let _ = visit_expr_mut_top_down(&mut out, true, &mut |e| match e {
        Expr::Identifier(id) => {
            let lower = id.value.to_lowercase();
            if !allowed.contains(&lower) {
                ok = false;
                return TopDown::Break(());
            }
            *id = Ident::new(lower);
            TopDown::Skip
        }
        Expr::CompoundIdentifier(_)
        | Expr::Subquery(_)
        | Expr::Exists(_)
        | Expr::ArraySubquery(_)
        | Expr::InSubquery { .. } => {
            ok = false;
            TopDown::Break(())
        }
        _ => TopDown::Descend,
    });
    ok.then_some(out)
}

/// Rewrite the selects of one query level. Returns how many reads of the stand-in it replaced.
fn rewrite_block(query: &mut Query, ctx: &Ctx) -> Result<usize, Refusal> {
    let pipes = !query.pipes.is_empty();
    let Query { body, order_by, .. } = query;
    let n = match body {
        SetExpr::Select(select) => rewrite_select(select, Some(order_by), ctx)?,
        other => rewrite_set_expr(other, ctx)?,
    };
    if n > 0 && pipes {
        return Err(Refusal::unsupported(
            "the reader uses pipe syntax after a read of the stand-in table",
        ));
    }
    Ok(n)
}

fn rewrite_set_expr(body: &mut SetExpr, ctx: &Ctx) -> Result<usize, Refusal> {
    match body {
        SetExpr::Select(select) => rewrite_select(select, None, ctx),
        SetExpr::SetOperation { left, right, .. } => {
            Ok(rewrite_set_expr(left, ctx)? + rewrite_set_expr(right, ctx)?)
        }
        // a parenthesized query is visited as a query of its own
        SetExpr::Query(_) => Ok(0),
        SetExpr::From(from) => {
            let mut found = false;
            for twj in from.iter() {
                found |= twj_reads(twj, ctx);
            }
            if found {
                Err(Refusal::unsupported(
                    "the reader reads the stand-in table in pipe syntax",
                ))
            } else {
                Ok(0)
            }
        }
    }
}

fn is_stand_in(name: &ObjectName, ctx: &Ctx) -> bool {
    let dotted = name.dotted();
    if !dotted.contains('.') && ctx.ctes.contains(&dotted.to_lowercase()) {
        return false;
    }
    (ctx.resolve)(&dotted).as_deref() == Some(ctx.stand_in)
}

fn twj_reads(twj: &TableWithJoins, ctx: &Ctx) -> bool {
    factor_reads(&twj.relation, ctx) || twj.joins.iter().any(|j| factor_reads(&j.relation, ctx))
}

fn factor_reads(factor: &TableFactor, ctx: &Ctx) -> bool {
    match factor {
        TableFactor::Table { name, .. } => is_stand_in(name, ctx),
        TableFactor::NestedJoin { table, .. } => twj_reads(table, ctx),
        _ => false,
    }
}

/// The qualifier every FROM item of a select is known by (lower case).
fn factor_qualifiers(factor: &TableFactor, out: &mut Vec<String>) {
    match factor {
        TableFactor::NestedJoin { table, alias, .. } => {
            if let Some(a) = alias {
                out.push(a.value.to_lowercase());
            }
            factor_qualifiers(&table.relation, out);
            for j in &table.joins {
                factor_qualifiers(&j.relation, out);
            }
        }
        TableFactor::Table { name, alias, .. } => match alias {
            Some(a) => out.push(a.value.to_lowercase()),
            None => {
                let dotted = name.dotted().to_lowercase();
                out.push(dotted.rsplit('.').next().unwrap_or(&dotted).to_string());
            }
        },
        other => {
            if let Some(a) = other.alias() {
                out.push(a.value.to_lowercase());
            }
        }
    }
}

struct Scope {
    /// Lower-case qualifier of a stand-in read -> the qualifier to write instead (`None`: keep).
    qualifiers: BTreeMap<String, Option<String>>,
    /// Qualifiers of the other FROM items.
    others: BTreeSet<String>,
    /// The stand-in is the only FROM item, so a bare column is one of its columns.
    single: bool,
    /// Lower-case explicit aliases of select items that are not a bare column of the same name.
    aliases: BTreeSet<String>,
}

/// Swap every read of the stand-in in the FROM tree for the canonical table.
fn swap_factor(
    factor: &mut TableFactor,
    ctx: &Ctx,
    scope: &mut Scope,
    count: &mut usize,
) -> Result<(), Refusal> {
    match factor {
        TableFactor::NestedJoin { table, .. } => {
            swap_factor(&mut table.relation, ctx, scope, count)?;
            for j in &mut table.joins {
                swap_factor(&mut j.relation, ctx, scope, count)?;
            }
            Ok(())
        }
        TableFactor::Table {
            name,
            alias,
            system_time,
            sample,
        } => {
            if !is_stand_in(name, ctx) {
                return Ok(());
            }
            if system_time.is_some() || sample.is_some() {
                return Err(Refusal::unsupported(
                    "the reader reads the stand-in table with FOR SYSTEM_TIME or TABLESAMPLE",
                ));
            }
            match alias {
                Some(a) => {
                    scope.qualifiers.insert(a.value.to_lowercase(), None);
                }
                None => {
                    let dotted = name.dotted();
                    let old = dotted.rsplit('.').next().unwrap_or(&dotted).to_lowercase();
                    let new = ctx
                        .canonical
                        .rsplit('.')
                        .next()
                        .unwrap_or(ctx.canonical)
                        .to_string();
                    if scope.others.contains(&new.to_lowercase()) {
                        return Err(Refusal::unsupported(
                            "another table of the same query block is known by the canonical table's name",
                        ));
                    }
                    scope.qualifiers.insert(old, Some(new));
                }
            }
            *name = crate::sqltools::object_name(ctx.canonical);
            *count += 1;
            Ok(())
        }
        _ => Ok(()),
    }
}

/// The stand-in column a bare select item reads (`col` or `q.col`), as written.
fn bare_column(expr: &Expr, scope: &Scope) -> Option<String> {
    match expr {
        Expr::Identifier(id) if scope.single => Some(id.value.clone()),
        Expr::CompoundIdentifier(parts)
            if parts.len() == 2
                && scope
                    .qualifiers
                    .contains_key(&parts[0].value.to_lowercase()) =>
        {
            Some(parts[1].value.clone())
        }
        _ => None,
    }
}

/// Whether any expression of `query` names one of `names` as a column or qualifier.
fn mentions(query: &Query, names: &BTreeSet<String>) -> bool {
    let mut found = false;
    query.walk_exprs(|e| match e {
        Expr::Identifier(id) if names.contains(&id.value.to_lowercase()) => found = true,
        Expr::CompoundIdentifier(parts)
            if parts
                .first()
                .is_some_and(|p| names.contains(&p.value.to_lowercase())) =>
        {
            found = true
        }
        _ => {}
    });
    found
}

/// Rename the stand-in columns of one expression. `aliases_visible`: a bare name that is an
/// explicit select alias names that alias (GROUP BY, HAVING, QUALIFY, ORDER BY), not a column.
fn fix_expr(
    expr: &mut Expr,
    ctx: &Ctx,
    scope: &Scope,
    aliases_visible: bool,
) -> Result<(), Refusal> {
    let mut error: Option<Refusal> = None;
    let correlated: BTreeSet<String> = scope
        .qualifiers
        .keys()
        .cloned()
        .chain(
            scope
                .single
                .then(|| ctx.renamed.keys().cloned())
                .into_iter()
                .flatten(),
        )
        .collect();
    let _ = visit_expr_mut_top_down(expr, false, &mut |e| match e {
        Expr::Identifier(id) => {
            let lower = id.value.to_lowercase();
            if let Some(canonical) = ctx.renamed.get(&lower) {
                if aliases_visible && scope.aliases.contains(&lower) {
                    return TopDown::Skip;
                }
                if !scope.single {
                    error = Some(Refusal::unsupported(
                        "the reader names a renamed stand-in column without a table qualifier in a query block that reads several tables",
                    ));
                    return TopDown::Break(());
                }
                *id = Ident::new(canonical.clone());
            }
            TopDown::Skip
        }
        Expr::CompoundIdentifier(parts) => {
            let first = parts[0].value.to_lowercase();
            if let Some(new) = scope.qualifiers.get(&first) {
                if let Some(new) = new {
                    parts[0] = Ident::new(new.clone());
                }
                if let Some(canonical) = parts
                    .get(1)
                    .and_then(|p| ctx.renamed.get(&p.value.to_lowercase()))
                {
                    parts[1] = Ident::new(canonical.clone());
                }
            } else if let Some(canonical) = ctx.renamed.get(&first) {
                if scope.others.contains(&first) {
                    // a column of another table, known by an alias of the same name
                } else if scope.single {
                    // a field of a renamed struct column
                    parts[0] = Ident::new(canonical.clone());
                } else {
                    error = Some(Refusal::unsupported(
                        "the reader names a renamed stand-in column without a table qualifier in a query block that reads several tables",
                    ));
                    return TopDown::Break(());
                }
            } else if parts.len() >= 3 && !scope.others.contains(&first) {
                let path: Vec<String> = parts[..parts.len() - 1]
                    .iter()
                    .map(|p| p.value.clone())
                    .collect();
                if (ctx.resolve)(&path.join(".")).as_deref() == Some(ctx.stand_in) {
                    error = Some(Refusal::unsupported(
                        "the reader qualifies a stand-in column with the table's full path",
                    ));
                    return TopDown::Break(());
                }
            }
            TopDown::Skip
        }
        Expr::Subquery(q)
        | Expr::Exists(q)
        | Expr::ArraySubquery(q)
        | Expr::InSubquery { subquery: q, .. } => {
            if mentions(q, &correlated) {
                error = Some(Refusal::unsupported(
                    "a subquery of the reader may read columns of the stand-in table from outside",
                ));
                return TopDown::Break(());
            }
            TopDown::Descend
        }
        _ => TopDown::Descend,
    });
    match error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// The `WHERE` of a block that reads the stand-in, every stand-in column unqualified and lower
/// case, keeping only the conjuncts that read nothing else.
fn stand_in_filter(where_clause: Option<&Expr>, scope: &Scope) -> Option<Expr> {
    let conjuncts = where_clause?.split_conjuncts();
    let mut kept = Vec::new();
    for c in conjuncts {
        let mut e = c.clone();
        let mut ok = true;
        let _ = visit_expr_mut_top_down::<()>(&mut e, false, &mut |x| match x {
            Expr::Identifier(id) => {
                if scope.single {
                    *id = Ident::new(id.value.to_lowercase());
                } else {
                    ok = false;
                }
                TopDown::Skip
            }
            Expr::CompoundIdentifier(parts) => {
                if parts.len() == 2
                    && scope
                        .qualifiers
                        .contains_key(&parts[0].value.to_lowercase())
                {
                    *x = Expr::Identifier(Ident::new(parts[1].value.to_lowercase()));
                } else {
                    ok = false;
                }
                TopDown::Skip
            }
            Expr::Subquery(_)
            | Expr::Exists(_)
            | Expr::ArraySubquery(_)
            | Expr::InSubquery { .. } => {
                ok = false;
                TopDown::Skip
            }
            _ => TopDown::Descend,
        });
        if ok {
            kept.push(e);
        }
    }
    Expr::and_all(kept)
}

fn rewrite_select(
    select: &mut Select,
    order_by: Option<&mut Vec<OrderByExpr>>,
    ctx: &Ctx,
) -> Result<usize, Refusal> {
    if !select.from.iter().any(|twj| twj_reads(twj, ctx)) {
        return Ok(0);
    }
    let mut all = Vec::new();
    for twj in &select.from {
        factor_qualifiers(&twj.relation, &mut all);
        for j in &twj.joins {
            factor_qualifiers(&j.relation, &mut all);
        }
    }
    let single = select.from.len() == 1
        && select.from[0].joins.is_empty()
        && matches!(&select.from[0].relation, TableFactor::Table { name, .. } if is_stand_in(name, ctx));
    let outer = select.from.iter().any(|twj| {
        twj.joins
            .iter()
            .any(|j| !matches!(j.kind, JoinKind::Inner | JoinKind::Cross))
    });
    let mut scope = Scope {
        qualifiers: BTreeMap::new(),
        others: BTreeSet::new(),
        single,
        aliases: BTreeSet::new(),
    };
    // the qualifiers of the stand-in reads, and those of every other FROM item
    let mut count = 0usize;
    {
        let mut probe = Scope {
            qualifiers: BTreeMap::new(),
            others: BTreeSet::new(),
            single,
            aliases: BTreeSet::new(),
        };
        let mut from = select.from.clone();
        let mut n = 0;
        for twj in &mut from {
            swap_factor(&mut twj.relation, ctx, &mut probe, &mut n)?;
            for j in &mut twj.joins {
                swap_factor(&mut j.relation, ctx, &mut probe, &mut n)?;
            }
        }
        scope.others = all
            .into_iter()
            .filter(|q| !probe.qualifiers.contains_key(q))
            .collect();
    }
    for twj in &mut select.from {
        swap_factor(&mut twj.relation, ctx, &mut scope, &mut count)?;
        for j in &mut twj.joins {
            swap_factor(&mut j.relation, ctx, &mut scope, &mut count)?;
            if let JoinConstraint::Using(columns) = &j.constraint {
                if columns
                    .iter()
                    .any(|c| ctx.renamed.contains_key(&c.value.to_lowercase()))
                {
                    return Err(Refusal::unsupported(
                        "the reader joins the stand-in table USING a renamed column",
                    ));
                }
            }
        }
    }
    if count == 0 {
        return Ok(0);
    }
    if !ctx.preconditions.is_empty() {
        if outer {
            return Err(Refusal::unverified(
                codes::PRECONDITIONS_UNVERIFIED,
                "a query block that reads the stand-in table has an outer join, so its filter cannot be shown to keep only rows within the contract's preconditions",
            ));
        }
        let Some(filter) = stand_in_filter(select.where_clause.as_ref(), &scope) else {
            return Err(Refusal::unverified(
                codes::PRECONDITIONS_UNVERIFIED,
                "a query block that reads the stand-in table does not filter it to the contract's preconditions",
            ));
        };
        for (i, precondition) in ctx.preconditions.iter().enumerate() {
            if !implies(&filter, precondition, &PredicateFacts::default()).holds() {
                return Err(Refusal::unverified(
                    codes::PRECONDITIONS_UNVERIFIED,
                    format!(
                        "the filter of a query block that reads the stand-in table is not shown to imply preconditions[{i}]"
                    ),
                ));
            }
        }
    }
    for item in &select.projection {
        match item {
            SelectItem::Wildcard(_) => {
                return Err(Refusal::unsupported(
                    "the reader selects * from a query block that reads the stand-in table",
                ))
            }
            SelectItem::QualifiedWildcard { qualifier, .. } => {
                let q = kumosql_sql::printer::expr_to_sql(qualifier)
                    .replace('`', "")
                    .to_lowercase();
                if scope.qualifiers.contains_key(&q) {
                    return Err(Refusal::unsupported(
                        "the reader selects every column of the stand-in table",
                    ));
                }
            }
            SelectItem::Expr {
                expr,
                alias: Some(alias),
            } => {
                let bare =
                    bare_column(expr, &scope).is_some_and(|c| c.eq_ignore_ascii_case(&alias.value));
                if !bare {
                    scope.aliases.insert(alias.value.to_lowercase());
                }
            }
            SelectItem::Expr { .. } => {}
        }
    }
    for item in &mut select.projection {
        if let SelectItem::Expr { expr, alias } = item {
            if alias.is_none() {
                if let Some(column) = bare_column(expr, &scope) {
                    if ctx.renamed.contains_key(&column.to_lowercase()) {
                        *alias = Some(Ident::new(column));
                    }
                }
            }
            fix_expr(expr, ctx, &scope, false)?;
        }
    }
    if let Some(where_clause) = &mut select.where_clause {
        fix_expr(where_clause, ctx, &scope, false)?;
    }
    for twj in &mut select.from {
        fix_factor(&mut twj.relation, ctx, &scope)?;
        for j in &mut twj.joins {
            fix_factor(&mut j.relation, ctx, &scope)?;
            if let JoinConstraint::On(on) = &mut j.constraint {
                fix_expr(on, ctx, &scope, false)?;
            }
        }
    }
    if let Some(GroupBy::Items(items)) = &mut select.group_by {
        for item in items {
            fix_group(item, ctx, &scope)?;
        }
    }
    if let Some(having) = &mut select.having {
        fix_expr(having, ctx, &scope, true)?;
    }
    if let Some(qualify) = &mut select.qualify {
        fix_expr(qualify, ctx, &scope, true)?;
    }
    for window in &mut select.window {
        for e in &mut window.spec.partition_by {
            fix_expr(e, ctx, &scope, false)?;
        }
        for o in &mut window.spec.order_by {
            fix_expr(&mut o.expr, ctx, &scope, false)?;
        }
    }
    if let Some(order_by) = order_by {
        for o in order_by {
            fix_expr(&mut o.expr, ctx, &scope, true)?;
        }
    }
    Ok(count)
}

fn fix_group(item: &mut GroupByItem, ctx: &Ctx, scope: &Scope) -> Result<(), Refusal> {
    match item {
        GroupByItem::Expr(e) => fix_expr(e, ctx, scope, true),
        GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
            for e in es {
                fix_expr(e, ctx, scope, true)?;
            }
            Ok(())
        }
        GroupByItem::GroupingSets(items) => {
            for i in items {
                fix_group(i, ctx, scope)?;
            }
            Ok(())
        }
        GroupByItem::Empty => Ok(()),
    }
}

fn fix_factor(factor: &mut TableFactor, ctx: &Ctx, scope: &Scope) -> Result<(), Refusal> {
    match factor {
        TableFactor::Unnest { array, .. } => fix_expr(array, ctx, scope, false),
        TableFactor::NestedJoin { table, .. } => {
            fix_factor(&mut table.relation, ctx, scope)?;
            for j in &mut table.joins {
                fix_factor(&mut j.relation, ctx, scope)?;
                if let JoinConstraint::On(on) = &mut j.constraint {
                    fix_expr(on, ctx, scope, false)?;
                }
            }
            Ok(())
        }
        TableFactor::TableFunction { .. } => Err(Refusal::unsupported(
            "a query block that reads the stand-in table calls a table function",
        )),
        _ => Ok(()),
    }
}

/// Per model of `project`: the assumptions of the stand-in rewrites it rests on (a rewritten
/// reader, or a model that reads one, transitively).
pub(super) fn assumptions_by_model(
    project: &Project,
    pass: &Pass,
) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for contract in pass.applied_contracts() {
        let readers: BTreeSet<String> = pass
            .applied
            .iter()
            .filter(|a| a.contract.id == contract.id)
            .map(|a| a.reader.clone())
            .collect();
        let assumption = stand_in_assumption(&contract);
        for model in affected(project, &readers) {
            let entry = out.entry(model).or_default();
            if !entry.contains(&assumption) {
                entry.push(assumption.clone());
            }
        }
    }
    out
}

/// Turn a reduction of the rewritten state into one of the original: the patch starts from the
/// original files and carries the rewrites, the proofs that rest on a rewrite list its contract,
/// and the report lists the rewrites and refusals.
pub(super) fn finish(
    original: &Project,
    rewritten: &Project,
    pass: &Pass,
    options: &ReduceOptions,
    result: &mut ProjectReduction,
) {
    let preview = options.keep_policy.preview;
    if !preview {
        let mut files: Vec<FileChange> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for change in std::mem::take(&mut result.files) {
            seen.insert(change.path.clone());
            let before = original.files.get(&change.path).cloned();
            let fixed = match (change.action.as_str(), before) {
                ("add", _) => change,
                (_, Some(before)) => {
                    if change.action == "modify" && change.after == before {
                        continue;
                    }
                    FileChange { before, ..change }
                }
                (_, None) => change,
            };
            files.push(fixed);
        }
        for (path, after) in &pass.files {
            if seen.contains(path) {
                continue;
            }
            if let Some(before) = original.files.get(path) {
                if before != after {
                    files.push(FileChange {
                        path: path.clone(),
                        action: "modify".into(),
                        before: before.clone(),
                        after: after.clone(),
                    });
                }
            }
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        result.files = files;
    }
    let readers: BTreeSet<String> = pass.applied.iter().map(|a| a.reader.clone()).collect();
    for reader in &readers {
        let removed = result
            .removed
            .iter()
            .any(|r| r["model"].as_str() == Some(reader.as_str()));
        if !removed && !result.changed.contains(reader) {
            result.changed.push(reader.clone());
        }
    }
    let mut moves: Vec<String> = pass.applied.iter().map(|a| a.move_text.clone()).collect();
    let mut ids: Vec<Value> = pass
        .applied
        .iter()
        .map(|a| json!({"id": crate::table_minimizer::move_id(&a.move_text), "move": a.move_text}))
        .collect();
    moves.append(&mut result.moves);
    ids.append(&mut result.move_ids);
    result.moves = moves;
    result.move_ids = ids;
    let by_model = assumptions_by_model(original, pass);
    for (role, proofs) in [
        ("kept", &mut result.proofs),
        ("checked", &mut result.checks),
    ] {
        for (model, proof) in proofs.iter_mut() {
            let Some(extra) = by_model.get(model) else {
                continue;
            };
            let mut assumptions: Vec<Value> =
                proof["assumptions"].as_array().cloned().unwrap_or_default();
            for a in extra {
                if !assumptions.iter().any(|x| x.as_str() == Some(a.as_str())) {
                    assumptions.push(json!(a));
                }
            }
            proof["assumptions"] = json!(assumptions);
            if proof["status"] == "unchanged" {
                proof["status"] = json!("proved");
                proof["reason"] = json!(
                    "rewritten onto the canonical table under a stand-in contract; otherwise unchanged"
                );
            }
            let _ = role;
        }
    }
    if result.verified {
        for name in result.keep.clone() {
            if result.proofs.contains_key(&name) {
                continue;
            }
            if let Some(extra) = by_model.get(&name) {
                result.proofs.insert(
                    name.clone(),
                    json!({"table": name, "status": "proved", "assumptions": extra,
                           "reason": "kept as written over tables rewritten under a stand-in contract"}),
                );
            }
        }
    }
    for entry in &mut result.removed {
        let Some(model) = entry["model"].as_str().map(str::to_string) else {
            continue;
        };
        if let Some(a) = pass.applied.iter().find(|a| a.stand_in == model) {
            if entry["why"] == "not needed by any kept output" {
                entry["why"] = json!(format!(
                    "no longer read: its readers read {} instead (stand-in contract {})",
                    a.canonical, a.contract.id
                ));
            }
        }
    }
    result.score_before = project_score(&original.pipeline);
    result.actions_before = original.pipeline.models.len();
    let _ = rewritten;
    result.notes.insert(
        0,
        format!(
            "{} reader(s) were rewritten onto a canonical table under stand-in contracts (a data assumption); the reduction was proved against the rewritten project",
            readers.len()
        ),
    );
    result.stand_in_rewrites = pass.rewrites_json();
    result.stand_in_checks = pass.checks.clone();
}

/// The models of `project` that read a model `rewritten` touched, transitively, with the
/// rewritten models themselves.
pub(super) fn affected(project: &Project, rewritten: &BTreeSet<String>) -> BTreeSet<String> {
    let mut out = rewritten.clone();
    let mut changed = true;
    while changed {
        changed = false;
        for (key, reads) in &project.reads {
            if !out.contains(key) && reads.iter().any(|r| out.contains(r)) {
                out.insert(key.clone());
                changed = true;
            }
        }
    }
    out
}

/// Load the state `files` the pass produced. With a compiled graph, the graph's dependencies of a
/// rewritten reader still name the stand-in: they are pointed at the canonical table.
pub(super) fn load_rewritten(
    pass: &Pass,
    options: &ReduceOptions,
) -> Result<Project, ReductionError> {
    let mut pipeline = kumosql_pipeline::loader::load_from_files_with(
        &pass.files,
        &kumosql_pipeline::LoadOptions {
            generated_marker: options.generated_marker.clone(),
            generated_header_lines: options.generated_header_lines,
            ..Default::default()
        },
    )
    .map_err(|e| ReductionError(e.to_string()))?;
    if let Some(graph) = &options.compiled_graph {
        kumosql_pipeline::compiled_input::adopt_structure(
            &mut pipeline,
            graph,
            &kumosql_pipeline::LoadOptions::default(),
        );
        let mut touched = false;
        for applied in &pass.applied {
            let target = pipeline
                .models
                .get(&applied.canonical)
                .map(|m| m.target.clone())
                .or_else(|| pipeline.sources.get(&applied.canonical).cloned());
            let Some(model) = pipeline.models.get_mut(&applied.reader) else {
                continue;
            };
            model.dependencies.retain(|d| d.key() != applied.stand_in);
            if let Some(target) = target {
                if !model.dependencies.iter().any(|d| d.key() == target.key()) {
                    model.dependencies.push(target);
                }
            }
            touched = true;
        }
        if touched {
            pipeline.invalidate();
        }
    }
    load_project_with_graph(
        pass.files.clone(),
        Some(pipeline),
        None,
        options.generated_marker.as_deref(),
        options.generated_header_lines,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use kumosql_contracts::stand_in::ColumnMapping;

    fn contract() -> StandInContract {
        StandInContract {
            schema: kumosql_contracts::stand_in::STAND_IN_SCHEMA.into(),
            id: "legacy_orders".into(),
            stand_in: "legacy_orders_mart".into(),
            canonical: "canonical_orders".into(),
            mode: StandInMode::Equivalent,
            key_coverage: KeyCoverage::Exact,
            keys: vec!["region".into()],
            column_map: vec![
                ColumnMapping {
                    stand_in: "ord_id".into(),
                    canonical: "order_id".into(),
                    tolerance: None,
                },
                ColumnMapping {
                    stand_in: "gross_amt".into(),
                    canonical: "total_amount".into(),
                    tolerance: None,
                },
            ],
            preconditions: vec![],
            owner: None,
            description: None,
        }
    }

    fn rewrite(sql: &str, contract: &StandInContract) -> Result<String, String> {
        let resolve = |name: &str| -> Option<String> {
            match name.to_lowercase().as_str() {
                "d.legacy_orders_mart" | "legacy_orders_mart" => {
                    Some("d.legacy_orders_mart".into())
                }
                "d.canonical_orders" | "canonical_orders" => Some("d.canonical_orders".into()),
                "d.other" | "other" => Some("d.other".into()),
                _ => None,
            }
        };
        rewrite_sql(
            sql,
            "d.legacy_orders_mart",
            "d.canonical_orders",
            contract,
            &resolve,
        )
        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
        .map_err(|r| format!("{}: {}", r.reasons[0].0, r.reasons[0].1))
    }

    #[test]
    fn bare_and_qualified_columns_are_renamed_and_output_names_kept() {
        let c = contract();
        let out = rewrite(
            "SELECT ord_id, SUM(gross_amt) AS revenue FROM d.legacy_orders_mart WHERE gross_amt > 0 GROUP BY ord_id ORDER BY ord_id",
            &c,
        )
        .unwrap();
        assert!(out.contains("order_id AS ord_id"), "{out}");
        assert!(out.contains("SUM(total_amount) AS revenue"), "{out}");
        assert!(out.contains("WHERE total_amount > 0"), "{out}");
        assert!(out.contains("GROUP BY order_id"), "{out}");
        assert!(out.contains("d.canonical_orders"), "{out}");
        assert!(!out.contains("legacy_orders_mart"), "{out}");

        let out = rewrite(
            "SELECT l.ord_id, o.x, l.gross_amt AS amt FROM d.legacy_orders_mart AS l JOIN d.other AS o ON o.id = l.ord_id",
            &c,
        )
        .unwrap();
        assert!(out.contains("l.order_id AS ord_id"), "{out}");
        assert!(out.contains("l.total_amount AS amt"), "{out}");
        assert!(out.contains("ON o.id = l.order_id"), "{out}");
    }

    #[test]
    fn an_alias_named_like_a_renamed_column_is_left_to_name_the_alias() {
        let c = contract();
        let out = rewrite(
            "SELECT region, SUM(gross_amt) AS gross_amt FROM d.legacy_orders_mart GROUP BY region ORDER BY gross_amt DESC",
            &c,
        )
        .unwrap();
        assert!(out.contains("SUM(total_amount) AS gross_amt"), "{out}");
        assert!(out.contains("ORDER BY gross_amt DESC"), "{out}");
    }

    #[test]
    fn unqualified_renamed_columns_with_several_tables_are_refused() {
        let c = contract();
        let err = rewrite(
            "SELECT gross_amt FROM d.legacy_orders_mart AS l JOIN d.other AS o ON o.id = l.ord_id",
            &c,
        )
        .unwrap_err();
        assert!(err.starts_with(codes::REWRITE_NOT_SUPPORTED), "{err}");
    }

    #[test]
    fn preconditions_must_be_implied_by_the_filter() {
        let mut c = contract();
        c.preconditions = vec!["region = 'eu'".into()];
        let ok = rewrite(
            "SELECT ord_id FROM d.legacy_orders_mart WHERE region = 'eu' AND gross_amt > 0",
            &c,
        );
        assert!(ok.is_ok(), "{ok:?}");
        let err = rewrite(
            "SELECT ord_id FROM d.legacy_orders_mart WHERE gross_amt > 0",
            &c,
        )
        .unwrap_err();
        assert!(err.starts_with(codes::PRECONDITIONS_UNVERIFIED), "{err}");
        let err = rewrite("SELECT ord_id FROM d.legacy_orders_mart", &c).unwrap_err();
        assert!(err.starts_with(codes::PRECONDITIONS_UNVERIFIED), "{err}");
        // a precondition over a renamed column cannot be checked on the reader
        c.preconditions = vec!["gross_amt > 0".into()];
        let err = rewrite(
            "SELECT ord_id FROM d.legacy_orders_mart WHERE gross_amt > 0",
            &c,
        )
        .unwrap_err();
        assert!(err.starts_with(codes::PRECONDITIONS_UNVERIFIED), "{err}");
    }

    #[test]
    fn correlated_subqueries_are_refused() {
        let c = contract();
        let err = rewrite(
            "SELECT l.ord_id FROM d.legacy_orders_mart AS l WHERE EXISTS (SELECT 1 FROM d.other AS o WHERE o.id = l.gross_amt)",
            &c,
        )
        .unwrap_err();
        assert!(err.starts_with(codes::REWRITE_NOT_SUPPORTED), "{err}");
    }

    #[test]
    fn derived_tables_and_ctes_are_rewritten_in_their_own_scope() {
        let c = contract();
        let out = rewrite(
            "WITH base AS (SELECT ord_id, gross_amt FROM d.legacy_orders_mart) SELECT ord_id, gross_amt FROM base",
            &c,
        )
        .unwrap();
        assert!(
            out.contains(
                "SELECT order_id AS ord_id, total_amount AS gross_amt FROM d.canonical_orders"
            ),
            "{out}"
        );
        assert!(out.ends_with("SELECT ord_id, gross_amt FROM base"), "{out}");
    }
}
