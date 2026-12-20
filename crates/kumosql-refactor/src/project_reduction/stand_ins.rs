//! The `replace_stand_in` step of a plan: move the readers of a stand-in table onto its
//! canonical table, under an admitted [`StandInContract`].
//!
//! A `kumosql/stand-in/v1` contract says that `stand_in` can stand in for `canonical`. Only the
//! strongest form is a premise a rewrite may rest on: `mode: equivalent` with
//! `key_coverage: exact`, no numeric `tolerance` and no `preconditions`. It then states that the
//! two tables hold the same rows on the contract's keys and mapped columns, so a reader that
//! looks at nothing else of `stand_in` returns the same rows when it reads
//! `(SELECT keys, canonical_column AS stand_in_column, ... FROM canonical)` instead. The premise
//! is a data fact: it is applied only under Data admission
//! ([`kumosql_prover::admission::AdmissionPolicy::authorized_facts`], `--admit data`), and every
//! output whose proof rests on it lists it as an assumption.
//!
//! A reader is rewritten only when
//! [`check_stand_in_compliance`](kumosql_analysis::semantic_contracts::check_stand_in_compliance)
//! finds it compliant: it reads only keys and mapped columns of `stand_in`, and never `*`.
//! Every refused contract comes back with the read-only reconciliation query of
//! [`StandInContract::violation_sql`] that would establish it.
//!
//! # Soundness
//!
//! The final proof of a plan never trusts this step. [`verify_with_premises`] proves the final
//! state against the original in two parts that only compose through the contract:
//!
//! 1. the original against the original with every compliant reader reading the *projection*
//!    of `stand_in` onto the contract's columns (an ordinary proof: it fails when a reader
//!    looks at a column the compliance check missed);
//! 2. the final state against the original with that projection replaced by the contract's
//!    projection of `canonical` (the premise, applied textually to the original, never taken
//!    from the step's output).
//!
//! An output holds only when both parts hold; the contract is added to its assumptions when it
//! reads a rewritten reader.

use kumosql_analysis::semantic_contracts::{check_stand_in_compliance, ConsumerComplianceStatus};
use kumosql_contracts::stand_in::{KeyCoverage, StandInContract, StandInMode};

use super::verify::{file_changes, upstream, verify_loaded, OutputVerdict, Verification};
use super::*;

/// The contracts the `replace_stand_in` steps of a plan read. The caller parses them: the
/// library reads no file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StandInContracts {
    /// From `--stand-ins` (or `kumosql.yaml`): every `replace_stand_in` step reads them.
    pub shared: Vec<StandInContract>,
    /// The contracts of each file or folder a step names in `stand_ins`, keyed by the path as the
    /// step writes it.
    pub by_path: BTreeMap<String, Vec<StandInContract>>,
}

impl StandInContracts {
    pub fn is_empty(&self) -> bool {
        self.shared.is_empty() && self.by_path.values().all(Vec::is_empty)
    }

    /// The contracts a step with these `stand_ins` paths reads: the shared ones, then those of
    /// each path, once per id. Two different contracts with one id are refused.
    pub fn for_step(&self, paths: &[String]) -> Result<Vec<StandInContract>, String> {
        let mut out: Vec<StandInContract> = Vec::new();
        let mut add = |contract: &StandInContract| -> Result<(), String> {
            match out.iter().find(|c| c.id == contract.id) {
                Some(same) if same == contract => Ok(()),
                Some(_) => Err(format!(
                    "two different stand-in contracts have the id {}",
                    short_id(&contract.id)
                )),
                None => {
                    out.push(contract.clone());
                    Ok(())
                }
            }
        };
        for contract in &self.shared {
            add(contract)?;
        }
        for path in paths {
            let Some(contracts) = self.by_path.get(path) else {
                return Err("a stand-in file the step names was not loaded".into());
            };
            for contract in contracts {
                add(contract)?;
            }
        }
        Ok(out)
    }
}

fn short_id(id: &str) -> String {
    id.chars().take(64).collect()
}

/// A stand-in contract a step applied, and the readers it rewrote.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Premise {
    pub contract: StandInContract,
}

/// The assumption every output that reads a rewritten reader carries.
pub fn premise_text(contract: &StandInContract) -> String {
    format!(
        "stand-in contract {}: {} holds the same rows as {} on the keys ({}) and the mapped columns (admitted data fact)",
        short_id(&contract.id),
        contract.stand_in,
        contract.canonical,
        contract.keys.join(", ")
    )
}

/// Why a contract was not applied: a stable code and a sentence (names only, never a value).
fn refusal(contract: &StandInContract, admitted: bool) -> Vec<(&'static str, &'static str)> {
    let mut out = Vec::new();
    if !admitted {
        out.push((
            "data_not_admitted",
            "the contract is a data fact; it is applied only with --admit data",
        ));
    }
    if contract.mode != StandInMode::Equivalent {
        out.push((
            "mode_not_equivalent",
            "only mode equivalent states that the two tables hold the same rows",
        ));
    }
    if contract.key_coverage != KeyCoverage::Exact {
        out.push((
            "key_coverage_unverified",
            "only key_coverage exact states that both tables have the same keys",
        ));
    }
    if contract.column_map.iter().any(|m| m.tolerance.is_some()) {
        out.push((
            "tolerance",
            "a numeric tolerance allows the mapped values to differ",
        ));
    }
    if !contract.preconditions.is_empty() {
        out.push((
            "preconditions_unverified",
            "the preconditions scope the contract to some rows only",
        ));
    }
    out
}

/// One refused contract: why, and the read-only query that would check it.
fn check(contract: &StandInContract, reasons: &[(&'static str, &'static str)]) -> Value {
    let mut out = json!({
        "contract": contract.id,
        "stand_in": contract.stand_in,
        "canonical": contract.canonical,
        "reasons": reasons.iter().map(|(code, why)| json!({"code": code, "detail": why})).collect::<Vec<_>>(),
    });
    match contract.violation_sql() {
        Ok(sql) => out["sql"] = json!(sql),
        Err(error) => out["sql_error"] = json!(error.field),
    }
    out
}

/// What one `replace_stand_in` step did.
#[derive(Debug, Clone, Default)]
pub(super) struct StandInOutcome {
    pub files: BTreeMap<String, String>,
    pub applied: Vec<Premise>,
    pub contracts: Vec<Value>,
    pub checks: Vec<Value>,
    pub notes: Vec<String>,
}

/// The key of the table `name` names in `pipeline`: an exact key, or the one model or source
/// whose key ends with it.
fn resolve(pipeline: &Pipeline, name: &str) -> Option<String> {
    let cleaned = name.replace('`', "").trim().to_string();
    if let Some(key) = pipeline.resolve(&cleaned) {
        return Some(key);
    }
    let lower = cleaned.to_lowercase();
    let suffix = format!(".{lower}");
    let mut hits = pipeline
        .models
        .keys()
        .chain(pipeline.sources.keys())
        .filter(|k| {
            let k = k.to_lowercase();
            k == lower || k.ends_with(&suffix)
        });
    match (hits.next(), hits.next()) {
        (Some(found), None) => Some(found.clone()),
        _ => None,
    }
}

fn quote(ident: &str) -> String {
    format!("`{}`", ident.replace('`', ""))
}

/// Where the rows of a reader's stand-in come from in a rewrite.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Source {
    /// `stand_in` itself, projected onto the contract's columns.
    Projection,
    /// `canonical`, its mapped columns renamed to the stand-in's names: the premise.
    Canonical,
}

const SOURCE_MARKER: &str = "kumo_stand_in_source";

/// The derived table a reader reads instead of `stand_in`.
fn derived(contract: &StandInContract, source: Source) -> Result<Query, String> {
    let mut items: Vec<String> = contract
        .keys
        .iter()
        .map(|k| format!("{} AS {}", quote(k), quote(k)))
        .collect();
    for m in &contract.column_map {
        let from = match source {
            Source::Projection => &m.stand_in,
            Source::Canonical => &m.canonical,
        };
        items.push(format!("{} AS {}", quote(from), quote(&m.stand_in)));
    }
    crate::sqltools::query_or_error(&format!("SELECT {} FROM {SOURCE_MARKER}", items.join(", ")))
}

/// Rewrite the readers `consumers` of `stand_key` in `project` to read the derived table of
/// `source`. Returns the new file texts, by path. A reader that cannot be rewritten (no file,
/// a time-travel or sampled read of the stand-in, a body that cannot be written back) is left
/// out and named in the error list.
pub(super) fn substitute(
    project: &Project,
    contract: &StandInContract,
    stand_key: &str,
    canonical_key: &str,
    consumers: &[String],
    source: Source,
) -> (BTreeMap<String, String>, Vec<String>) {
    let mut files = BTreeMap::new();
    let mut skipped = Vec::new();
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
    let known: BTreeMap<String, String> = project
        .pipeline
        .models
        .keys()
        .chain(project.pipeline.sources.keys())
        .map(|k| (k.to_lowercase(), k.clone()))
        .collect();
    let resolve_name = |name: &str| -> Option<String> {
        known
            .get(&name.replace('`', "").to_lowercase())
            .cloned()
            .or_else(|| project.pipeline.resolve(name))
    };
    let source_name = match source {
        Source::Projection => stand_key,
        Source::Canonical => canonical_key,
    };
    for consumer in consumers {
        let (Some(model), Some(sql)) = (
            project.pipeline.models.get(consumer),
            project.sql.get(consumer),
        ) else {
            skipped.push(consumer.clone());
            continue;
        };
        let Some(path) = model.path.clone() else {
            skipped.push(consumer.clone());
            continue;
        };
        let Ok(mut query) = crate::sqltools::query_or_error(sql) else {
            skipped.push(consumer.clone());
            continue;
        };
        let Ok(inner) = derived(contract, source) else {
            skipped.push(consumer.clone());
            continue;
        };
        let mut replaced = 0usize;
        let mut refused = false;
        query.visit_tables_mut(&mut |factor, bound| {
            if bound {
                return;
            }
            let TableFactor::Table {
                name,
                alias,
                system_time,
                sample,
            } = factor
            else {
                return;
            };
            if resolve_name(&name.dotted()).as_deref() != Some(stand_key) {
                return;
            }
            if system_time.is_some() || sample.is_some() {
                refused = true;
                return;
            }
            let alias = alias.clone().unwrap_or_else(|| {
                Ident::new(
                    name.parts()
                        .last()
                        .cloned()
                        .unwrap_or_else(|| "stand_in".into()),
                )
            });
            *factor = TableFactor::Derived {
                subquery: Box::new(inner.clone()),
                alias: Some(alias),
                sample: None,
            };
            replaced += 1;
        });
        if refused || replaced == 0 {
            skipped.push(consumer.clone());
            continue;
        }
        // the derived tables read the marker: name the real source now, a pass that only renames
        query.visit_tables_mut(&mut |factor, _| {
            if let TableFactor::Table { name, .. } = factor {
                if name.dotted() == SOURCE_MARKER {
                    *name = ObjectName(source_name.split('.').map(Ident::new).collect());
                }
            }
        });
        let rewritten = print(&query);
        let body = match written_sql(project, &rewritten, &resolve_name, &names, &BTreeSet::new()) {
            Ok(body) => body,
            Err(_) => {
                skipped.push(consumer.clone());
                continue;
            }
        };
        let text = project
            .texts
            .get(consumer)
            .cloned()
            .unwrap_or_else(|| model.raw_text.clone());
        files.insert(path, with_body(&text, &body));
    }
    (files, skipped)
}

/// The compliant readers of `contract` in `project`, and how every reader was classified.
fn readers(project: &Project, contract: &StandInContract) -> (Vec<String>, Vec<Value>) {
    let report = check_stand_in_compliance(std::slice::from_ref(contract), &project.pipeline);
    let mut compliant = Vec::new();
    let mut listed = Vec::new();
    for finding in report.findings {
        let status = match finding.status {
            ConsumerComplianceStatus::Compliant => "compliant",
            ConsumerComplianceStatus::NonCompliant => "non_compliant",
            ConsumerComplianceStatus::Unknown => "unknown",
        };
        if finding.status == ConsumerComplianceStatus::Compliant
            && project
                .pipeline
                .models
                .contains_key(&finding.consumer_model)
        {
            compliant.push(finding.consumer_model.clone());
        }
        let mut row = json!({"model": finding.consumer_model, "compliance": status});
        if !finding.unmapped_columns.is_empty() {
            row["unmapped_columns"] = json!(finding.unmapped_columns);
        }
        if finding.uses_select_star {
            row["uses_select_star"] = json!(true);
        }
        listed.push(row);
    }
    compliant.sort();
    compliant.dedup();
    (compliant, listed)
}

/// The keys of the stand-in and canonical tables of `contract` in `project`.
fn keys_of(project: &Project, contract: &StandInContract) -> Option<(String, String)> {
    let stand = resolve(&project.pipeline, &contract.stand_in)?;
    let canonical = resolve(&project.pipeline, &contract.canonical)?;
    (stand != canonical).then_some((stand, canonical))
}

/// Apply `contracts` (in order) to `state`. `admitted`: Data admission.
pub(super) fn replace_stand_ins(
    state: &BTreeMap<String, String>,
    contracts: &[StandInContract],
    admitted: bool,
) -> Result<StandInOutcome, ReductionError> {
    let mut out = StandInOutcome::default();
    let mut current = state.clone();
    for contract in contracts {
        let mut entry = json!({"contract": contract.id, "stand_in": contract.stand_in,
                               "canonical": contract.canonical});
        let reasons = refusal(contract, admitted);
        if !reasons.is_empty() {
            entry["status"] = json!("refused");
            entry["reasons"] = json!(reasons.iter().map(|(c, _)| c).collect::<Vec<_>>());
            out.checks.push(check(contract, &reasons));
            out.contracts.push(entry);
            continue;
        }
        let project = load_project(current.clone(), None)?;
        let Some((stand_key, canonical_key)) = keys_of(&project, contract) else {
            entry["status"] = json!("not_found");
            out.notes.push(format!(
                "stand-in contract {}: the stand-in or the canonical table is not in the project",
                short_id(&contract.id)
            ));
            out.contracts.push(entry);
            continue;
        };
        let (compliant, listed) = readers(&project, contract);
        entry["readers"] = json!(listed);
        let not_compliant = listed.len() - compliant.len();
        if compliant.is_empty() {
            entry["status"] = json!("no_compliant_reader");
            if not_compliant > 0 {
                let reasons = [(
                    "consumer_not_compliant",
                    "a reader reads columns outside the contract, or reads it with *",
                )];
                out.checks.push(check(contract, &reasons));
            }
            out.contracts.push(entry);
            continue;
        }
        let (files, skipped) = substitute(
            &project,
            contract,
            &stand_key,
            &canonical_key,
            &compliant,
            Source::Canonical,
        );
        if files.is_empty() {
            entry["status"] = json!("not_rewritten");
            entry["skipped"] = json!(skipped);
            out.contracts.push(entry);
            continue;
        }
        let rewritten: Vec<String> = compliant
            .iter()
            .filter(|c| !skipped.contains(c))
            .cloned()
            .collect();
        let mut next = current.clone();
        next.extend(files.clone());
        // the rewritten project must load without new problems
        match kumosql_pipeline::load_from_files(&next, None) {
            Ok(p) if p.diagnostics.len() <= project.pipeline.diagnostics.len() => {}
            _ => {
                entry["status"] = json!("not_loaded");
                out.notes.push(format!(
                    "stand-in contract {}: the rewritten readers do not load",
                    short_id(&contract.id)
                ));
                out.contracts.push(entry);
                continue;
            }
        }
        current = next;
        entry["status"] = json!("applied");
        entry["rewritten"] = json!(rewritten);
        if !skipped.is_empty() {
            entry["skipped"] = json!(skipped);
        }
        if not_compliant > 0 {
            out.notes.push(format!(
                "stand-in contract {}: {not_compliant} reader(s) outside the contract still read the stand-in",
                short_id(&contract.id)
            ));
        }
        out.contracts.push(entry);
        out.applied.push(Premise {
            contract: contract.clone(),
        });
    }
    out.files = current
        .into_iter()
        .filter(|(path, text)| state.get(path) != Some(text))
        .collect();
    Ok(out)
}

/// Apply every premise to `files` with `source`, one after the other. The rewritten readers of
/// each premise, by contract id.
fn apply_premises(
    files: &BTreeMap<String, String>,
    premises: &[Premise],
    source: Source,
) -> Result<(BTreeMap<String, String>, BTreeMap<String, Vec<String>>), ReductionError> {
    let mut current = files.clone();
    let mut readers_of = BTreeMap::new();
    for premise in premises {
        let project = load_project(current.clone(), None)?;
        let Some((stand_key, canonical_key)) = keys_of(&project, &premise.contract) else {
            continue;
        };
        let (compliant, _) = readers(&project, &premise.contract);
        let (changed, skipped) = substitute(
            &project,
            &premise.contract,
            &stand_key,
            &canonical_key,
            &compliant,
            source,
        );
        current.extend(changed);
        readers_of.insert(
            premise.contract.id.clone(),
            compliant
                .into_iter()
                .filter(|c| !skipped.contains(c))
                .collect(),
        );
    }
    Ok((current, readers_of))
}

/// The proof of the final state against the original when stand-in premises were applied. See
/// the module documentation.
pub(super) fn verify_with_premises(
    original: &Project,
    head: BTreeMap<String, String>,
    premises: &[Premise],
    keep: &[String],
    options: &ReduceOptions,
) -> Result<Verification, ReductionError> {
    let (projected, readers_of) = apply_premises(&original.files, premises, Source::Projection)?;
    let first = verify_loaded(original, projected, keep, options)?;
    let (premised, _) = apply_premises(&original.files, premises, Source::Canonical)?;
    let premised = load_project_with_graph(
        premised,
        None,
        options.compiled_graph.as_ref(),
        options.generated_marker.as_deref(),
        options.generated_header_lines,
    )?;
    let second = verify_loaded(&premised, head.clone(), keep, options)?;

    // which premises each model of the original rests on: it is a rewritten reader, or reads one
    let rests_on = |model: &str| -> Vec<String> {
        let above = upstream(original, model);
        premises
            .iter()
            .filter(|p| {
                readers_of
                    .get(&p.contract.id)
                    .is_some_and(|rs| rs.iter().any(|r| r == model || above.contains(r)))
            })
            .map(|p| premise_text(&p.contract))
            .collect()
    };
    let mut outputs: Vec<OutputVerdict> = Vec::new();
    for verdict in &second.outputs {
        let before = first
            .outputs
            .iter()
            .find(|o| o.model == verdict.model && o.role == verdict.role);
        let mut merged = verdict.clone();
        if let Some(before) = before.filter(|b| !b.holds()) {
            merged.label = "unknown";
            merged.reason = format!(
                "the readers of a stand-in it reads are not proved equal to their projection onto the contract's columns: {}",
                before.reason
            );
        } else if merged.holds() {
            let premises = rests_on(&merged.model);
            let mut assumptions: Vec<String> =
                before.map(|b| b.assumptions.clone()).unwrap_or_default();
            assumptions.extend(merged.assumptions.clone());
            assumptions.extend(premises.iter().cloned());
            merged.assumptions = crate::util::dedup_keep_order(assumptions);
            if !premises.is_empty() {
                merged.reason = if merged.reason.is_empty() {
                    "proved through an admitted stand-in contract".into()
                } else {
                    format!("{}; through an admitted stand-in contract", merged.reason)
                };
            }
            if !merged.assumptions.is_empty() {
                merged.label = "proven_with_assumptions";
            }
        }
        outputs.push(merged);
    }
    // a failure of the first part on something the second does not list still counts
    for verdict in &first.outputs {
        if !verdict.holds()
            && !outputs
                .iter()
                .any(|o| o.model == verdict.model && o.role == verdict.role)
        {
            outputs.push(verdict.clone());
        }
    }
    let mut diagnostics = first.diagnostics.clone();
    diagnostics.extend(second.diagnostics.clone());
    Ok(Verification {
        keep: second.keep.clone(),
        outputs,
        files: file_changes(&original.files, &head),
        diagnostics: crate::util::dedup_keep_order(diagnostics),
        actions_base: original.pipeline.models.len(),
        actions_head: second.actions_head,
        timed_out: first.timed_out || second.timed_out,
        // the facts either part rested on, and what the second (final) part admitted
        fact_dependencies: {
            let mut deps = first.fact_dependencies.clone();
            for d in &second.fact_dependencies {
                if !deps.contains(d) {
                    deps.push(d.clone());
                }
            }
            deps
        },
        fact_admission: if second.fact_admission.is_null() {
            first.fact_admission.clone()
        } else {
            second.fact_admission.clone()
        },
        notes: crate::util::dedup_keep_order(
            first
                .notes
                .iter()
                .chain(second.notes.iter())
                .cloned()
                .collect::<Vec<String>>(),
        ),
    })
}
