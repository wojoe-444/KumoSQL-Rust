//! The `replace_stand_in` step of a plan: move the readers of a stand-in table onto its
//! canonical table, under an admitted [`StandInContract`].
//!
//! A `kumosql/stand-in/v1` contract says that `stand_in` can stand in for `canonical`. The
//! rewrite is the one `reduce --stand-ins` makes ([`super::stand_in`]): a compliant reader
//! (keys and mapped columns only, never `*`) of an `equivalent` contract with `exact` key
//! coverage and no tolerance, whose `WHERE` implies the contract's preconditions, reads
//! `canonical` in place of `stand_in` with each mapped column renamed and its output names
//! kept. The premise is a data fact: it is applied only under Data admission
//! ([`kumosql_prover::admission::AdmissionPolicy::authorized_facts`], `--admit data`), and every
//! output whose proof rests on it lists it as an assumption. Every refusal comes back with a
//! typed reason and the read-only reconciliation query of [`StandInContract::violation_sql`]
//! that would establish the contract.
//!
//! # Soundness
//!
//! The final proof of a plan never trusts this step. [`verify_with_premises`] proves the final
//! state against the original in two parts that only compose through the contract:
//!
//! 1. the original against the original with every compliant reader reading the *projection*
//!    of `stand_in` onto the contract's columns (an ordinary proof: it fails when a reader
//!    looks at a column the compliance check missed). The projection evaluates no expression,
//!    so this part accepts the runtime-error scope whatever the caller admits;
//! 2. the final state against the original with those readers rewritten onto `canonical` (the
//!    premise, applied to the original by the same rewrite, never taken from the step's output).
//!
//! An output holds only when both parts hold; the contract is added to its assumptions when it
//! reads a rewritten reader.

use kumosql_analysis::semantic_contracts::{check_stand_in_compliance, ConsumerComplianceStatus};
use kumosql_contracts::stand_in::StandInContract;
use kumosql_prover::admission::AdmissionPolicy;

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

/// The assumption every output that reads a rewritten reader carries: the text of
/// [`super::stand_in_assumption`].
pub fn premise_text(contract: &StandInContract) -> String {
    super::stand_in::stand_in_assumption(contract)
}

/// What one `replace_stand_in` step did.
#[derive(Debug, Clone, Default)]
pub(super) struct StandInOutcome {
    pub files: BTreeMap<String, String>,
    pub applied: Vec<Premise>,
    pub contracts: Vec<Value>,
    pub checks: Vec<Value>,
    /// Every reader moved onto a canonical table (see [`super::stand_in::Applied::to_json`]).
    pub rewrites: Vec<Value>,
    pub notes: Vec<String>,
}

/// The key of the table `name` names in `pipeline`: the project's own resolution, else the
/// project's Dataform naming settings (see [`kumosql_analysis::contract_tables`]; a qualified
/// name never resolves to a table in another dataset).
fn resolve(pipeline: &Pipeline, name: &str) -> Option<String> {
    kumosql_analysis::contract_tables::ContractTableResolver::new(pipeline)
        .strict()
        .resolve(name)
        .key
}

/// Why a contract's tables are not found, naming the side and what matched.
fn not_found_detail(pipeline: &Pipeline, contract: &StandInContract) -> String {
    let resolver = kumosql_analysis::contract_tables::ContractTableResolver::new(pipeline).strict();
    let mut parts = Vec::new();
    for (side, name) in [
        ("stand_in", &contract.stand_in),
        ("canonical", &contract.canonical),
    ] {
        let r = resolver.resolve(name);
        if r.key.is_none() {
            parts.push(format!("{side} {}", r.describe()));
        }
    }
    parts.join("; ")
}

const SOURCE_MARKER: &str = "kumo_stand_in_source";

/// The derived table a reader reads instead of `stand_in`: its projection onto the contract's
/// columns (bare keys and mapped columns, then the columns only its scopes and preconditions
/// read).
fn derived(contract: &StandInContract) -> Result<Query, String> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut items: Vec<String> = Vec::new();
    let named = contract
        .keys
        .iter()
        .filter_map(|k| k.stand_in_column())
        .chain(
            contract
                .column_map
                .iter()
                .filter_map(|m| m.stand_in_column()),
        )
        .map(str::to_string)
        .collect::<Vec<_>>();
    for column in named.into_iter().chain(contract.covered_stand_in_columns()) {
        if seen.insert(column.to_lowercase()) {
            items.push(format!(
                "{} AS {}",
                kumosql_sql::quote_backtick_ident_escaped(&column),
                kumosql_sql::quote_backtick_ident_escaped(&column)
            ));
        }
    }
    crate::sqltools::query_or_error(&format!("SELECT {} FROM {SOURCE_MARKER}", items.join(", ")))
}

/// Rewrite the readers `consumers` of `stand_key` in `project` to read the projection of
/// `stand_key` onto the contract's columns. Returns the new file texts, by path. A reader that
/// cannot be rewritten (no file, a time-travel or sampled read of the stand-in, a body that
/// cannot be written back) is left out and named in the error list.
fn project_readers(
    project: &Project,
    contract: &StandInContract,
    stand_key: &str,
    consumers: &[String],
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
    let source_name = stand_key;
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
        let Ok(inner) = derived(contract) else {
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

/// How every reader of `contract` in `project` was classified by the compliance check.
fn readers(project: &Project, contract: &StandInContract) -> Vec<Value> {
    let report = check_stand_in_compliance(std::slice::from_ref(contract), &project.pipeline);
    let mut listed = Vec::new();
    for finding in report.findings {
        let status = match finding.status {
            ConsumerComplianceStatus::Compliant => "compliant",
            ConsumerComplianceStatus::NonCompliant => "non_compliant",
            ConsumerComplianceStatus::Unknown => "unknown",
        };
        let mut row = json!({"model": finding.consumer_model, "compliance": status});
        if !finding.unmapped_columns.is_empty() {
            row["unmapped_columns"] = json!(finding.unmapped_columns);
        }
        if finding.uses_select_star {
            row["uses_select_star"] = json!(true);
        }
        listed.push(row);
    }
    listed
}

/// The key of the stand-in table of `contract` in `project`.
fn stand_in_key(project: &Project, contract: &StandInContract) -> Option<String> {
    let stand = resolve(&project.pipeline, &contract.stand_in)?;
    let canonical = resolve(&project.pipeline, &contract.canonical)?;
    (stand != canonical).then_some(stand)
}

/// Apply `contracts` (in order) to `state` with the rewrite of [`super::stand_in`]. Readers are
/// moved only when `options` admits data assumptions.
pub(super) fn replace_stand_ins(
    state: &BTreeMap<String, String>,
    contracts: &[StandInContract],
    options: &ReduceOptions,
) -> Result<StandInOutcome, ReductionError> {
    let mut out = StandInOutcome::default();
    let mut current = state.clone();
    for contract in contracts {
        let mut entry = json!({"contract": contract.id, "stand_in": contract.stand_in,
                               "canonical": contract.canonical});
        let project = load_project(current.clone(), None)?;
        let listed = readers(&project, contract);
        if !listed.is_empty() {
            entry["readers"] = json!(listed);
        }
        let pass = super::stand_in::run(&project, std::slice::from_ref(contract), options);
        let mut codes: Vec<String> = pass
            .checks
            .iter()
            .flat_map(|c| c["reasons"].as_array().cloned().unwrap_or_default())
            .filter_map(|r| r["code"].as_str().map(str::to_string))
            .collect();
        codes.sort();
        codes.dedup();
        out.checks.extend(pass.checks.iter().cloned());
        if !pass.changed() {
            let not_found = codes.iter().any(|c| {
                c == super::stand_in::codes::STAND_IN_NOT_IN_PROJECT
                    || c == super::stand_in::codes::CANONICAL_NOT_IN_PROJECT
            });
            entry["status"] = json!(if not_found { "not_found" } else { "refused" });
            if !codes.is_empty() {
                entry["reasons"] = json!(codes);
            }
            if not_found {
                let detail = not_found_detail(&project.pipeline, contract);
                out.notes.push(if detail.is_empty() {
                    format!(
                        "stand-in contract {}: the stand-in or the canonical table is not in the project",
                        short_id(&contract.id)
                    )
                } else {
                    format!(
                        "stand-in contract {}: the stand-in or the canonical table is not in the project ({detail})",
                        short_id(&contract.id)
                    )
                });
            }
            out.contracts.push(entry);
            continue;
        }
        let next = pass.files.clone();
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
        let rewritten: Vec<String> = pass.applied.iter().map(|a| a.reader.clone()).collect();
        entry["status"] = json!("applied");
        entry["rewritten"] = json!(rewritten);
        let skipped: Vec<Value> = pass
            .checks
            .iter()
            .filter_map(|c| c.get("reader").cloned())
            .collect();
        if !skipped.is_empty() {
            out.notes.push(format!(
                "stand-in contract {}: {} reader(s) still read the stand-in (see stand_in_checks)",
                short_id(&contract.id),
                skipped.len()
            ));
            entry["skipped"] = json!(skipped);
        }
        out.contracts.push(entry);
        out.rewrites.extend(pass.rewrites_json());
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

/// Apply every premise to `files`: with `canonical`, the rewrite of [`super::stand_in`] (the
/// premise admitted); otherwise the projection of the stand-in onto the contract's columns,
/// for the same readers. The rewritten readers of each premise, by contract id.
fn apply_premises(
    files: &BTreeMap<String, String>,
    premises: &[Premise],
    canonical: bool,
    options: &ReduceOptions,
) -> Result<(BTreeMap<String, String>, BTreeMap<String, Vec<String>>), ReductionError> {
    let admitted = ReduceOptions {
        admission: AdmissionPolicy {
            authorized_facts: true,
            ..options.admission
        },
        stand_ins: Vec::new(),
        exclude_moves: Vec::new(),
        ..options.clone()
    };
    let mut current = files.clone();
    let mut readers_of = BTreeMap::new();
    for premise in premises {
        let project = load_project(current.clone(), None)?;
        let pass =
            super::stand_in::run(&project, std::slice::from_ref(&premise.contract), &admitted);
        let rewritten: Vec<String> = pass.applied.iter().map(|a| a.reader.clone()).collect();
        if canonical {
            current = pass.files;
            readers_of.insert(premise.contract.id.clone(), rewritten);
        } else {
            let Some(stand_key) = stand_in_key(&project, &premise.contract) else {
                continue;
            };
            let (changed, skipped) =
                project_readers(&project, &premise.contract, &stand_key, &rewritten);
            current.extend(changed);
            readers_of.insert(
                premise.contract.id.clone(),
                rewritten
                    .into_iter()
                    .filter(|c| !skipped.contains(c))
                    .collect(),
            );
        }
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
    let (projected, _) = apply_premises(&original.files, premises, false, options)?;
    // the projection only selects columns of the stand-in, so it evaluates nothing that can fail:
    // both sides raise an error on exactly the same rows, and the error-scope premise of this
    // part holds by construction (the second part keeps the caller's policy)
    let projection_options = ReduceOptions {
        admission: AdmissionPolicy {
            accept_error_scope: true,
            ..options.admission
        },
        ..options.clone()
    };
    let first = verify_loaded(original, projected, keep, &projection_options)?;
    let (premised, readers_of) = apply_premises(&original.files, premises, true, options)?;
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
        // a cycle either part could not clear stays unproved
        skipped_cycles: {
            let mut cycles = second.skipped_cycles.clone();
            for c in &first.skipped_cycles {
                if c.status == "unknown"
                    && !cycles
                        .iter()
                        .any(|o| o.models == c.models && o.status == "unknown")
                {
                    cycles.retain(|o| o.models != c.models);
                    cycles.push(c.clone());
                }
            }
            cycles
        },
        // the plan reports the rewrites and refusals of its steps itself
        stand_in_rewrites: Vec::new(),
        stand_in_checks: Vec::new(),
    })
}
