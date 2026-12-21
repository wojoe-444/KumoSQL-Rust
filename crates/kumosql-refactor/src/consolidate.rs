//! Fold a chain of intermediate tables into the table that ends it, and prove nothing changed.
//!
//! [`consolidate_tables`] rewrites `target` so it reads straight from what the folded tables read:
//! each folded table becomes a `WITH` table of the target's own query, named after the table it
//! replaces and ordered sources first, and every reference to it points at that name. The result is
//! a **read-only preview**: the new SQL and a verdict. `equivalent` means the pipeline prover proved
//! the new target returns the rows the original target did; anything else is `unknown` and nothing
//! is claimed. No file is ever written.
//!
//! A folded table that something outside the set still reads is never folded: the call is refused
//! naming every such reader ([`ConsolidationError::readers`], [`blocking_readers`]), because
//! dropping the table would break it.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::{ModelKind, Pipeline};
use kumosql_prover::{ProverSchema, Resolution, ResolutionKind, UnknownReasonCode, VerdictReason};
use kumosql_sql::ast::*;
use serde_json::{json, Value};

use crate::pipeline_equivalence::{
    opaque, resolve_model, Admission, AdmissionCode, AdmissionPolicy, AdmissionReason, Authority,
};
use crate::proof_tiers::{
    self, normalize_unlockers, ProvedBy, Tier, Unlocker, FLAG_STABLE_SELECTION,
};
use crate::refactor::{check_observable_admitting, Reads};
use crate::sqltools::{cte_names, print, query_or_error, replace_in_query};

/// Kinds that can be folded.
pub const FOLDABLE: &[ModelKind] = &[ModelKind::Table, ModelKind::View, ModelKind::Sql];

/// Category of a [`ConsolidationError`], suitable for sanitized diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsolidationErrorKind {
    UnresolvedTarget,
    UnresolvedTable,
    NoFoldableTables,
    Generated,
    UnsupportedModelKind,
    OpaqueQuery,
    HasOperations,
    StillReadOutside,
    UnreferencedTable,
    UnsupportedQueryShape,
    RewriteFailed,
}

impl ConsolidationErrorKind {
    /// Stable snake-case code for diagnostics.
    pub fn code(self) -> &'static str {
        match self {
            Self::UnresolvedTarget => "unresolved_target",
            Self::UnresolvedTable => "unresolved_table",
            Self::NoFoldableTables => "no_foldable_tables",
            Self::Generated => "generated_model",
            Self::UnsupportedModelKind => "unsupported_model_kind",
            Self::OpaqueQuery => "opaque_query",
            Self::HasOperations => "has_operations",
            Self::StillReadOutside => "still_read_outside",
            Self::UnreferencedTable => "unreferenced_table",
            Self::UnsupportedQueryShape => "unsupported_query_shape",
            Self::RewriteFailed => "rewrite_failed",
        }
    }

    /// A sanitized explanation that never echoes raw SQL or private identifiers.
    pub fn sanitized_message(self) -> &'static str {
        match self {
            Self::UnresolvedTarget => {
                "the target model could not be resolved uniquely in the project"
            }
            Self::UnresolvedTable => {
                "one or more tables to fold could not be resolved uniquely in the project"
            }
            Self::NoFoldableTables => {
                "name at least one table distinct from the target to fold into it"
            }
            Self::Generated => "a model in the fold is generated from a spec",
            Self::UnsupportedModelKind => "only table, view, and sql models can be folded",
            Self::OpaqueQuery => "a model could not be read as a plain SQL query",
            Self::HasOperations => "a model runs pre or post operations that folding would drop",
            Self::StillReadOutside => "a table to fold is still read by a model outside the fold",
            Self::UnreferencedTable => {
                "nothing reads one of the tables to fold, so there is nothing to fold it into"
            }
            Self::UnsupportedQueryShape => "a model is not a single non-recursive SELECT query",
            Self::RewriteFailed => "the target query could not be rewritten safely",
        }
    }
}

/// Why a fold is refused; `readers` maps a folded table to the models outside the set that read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsolidationError {
    pub kind: ConsolidationErrorKind,
    pub message: String,
    pub readers: BTreeMap<String, Vec<String>>,
    /// The fold was refused because a table it edits is a generated file (see
    /// [`ConsolidateOptions::include_generated`]); the message names the table and its spec.
    pub generated: bool,
}

impl ConsolidationError {
    fn new(kind: ConsolidationErrorKind, message: impl Into<String>) -> Self {
        ConsolidationError {
            kind,
            message: message.into(),
            readers: BTreeMap::new(),
            generated: kind == ConsolidationErrorKind::Generated,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({"status": "refused", "reason": self.message, "readers": self.readers})
    }
}

impl std::fmt::Display for ConsolidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ConsolidationError {}

/// The most readers [`blocking_readers`] names before it counts the rest.
pub const MAX_NAMED_READERS: usize = 20;

/// One line naming, for each folded table, the models outside the fold that still read it
/// (`a is still read by x, y; b is still read by z`), in key order. Past
/// [`MAX_NAMED_READERS`] readers the rest are counted (`and 3 more`). Model keys only: no SQL.
pub fn blocking_readers(readers: &BTreeMap<String, Vec<String>>) -> String {
    let mut named = 0usize;
    let mut parts = Vec::new();
    for (table, found) in readers {
        let room = MAX_NAMED_READERS.saturating_sub(named);
        if room == 0 {
            break;
        }
        let shown: Vec<&str> = found.iter().take(room).map(String::as_str).collect();
        named += shown.len();
        parts.push(format!("{table} is still read by {}", shown.join(", ")));
    }
    let total: usize = readers.values().map(Vec::len).sum();
    let mut line = parts.join("; ");
    if total > named {
        line.push_str(&format!(" (and {} more)", total - named));
    }
    line
}

/// The preview.
#[derive(Debug, Clone, PartialEq)]
pub struct ConsolidationResult {
    /// `equivalent` or `unknown`.
    pub status: String,
    pub reason: String,
    pub target: String,
    /// The tables folded away, sources first.
    pub folded: Vec<String>,
    /// The new SQL of the target.
    pub sql: String,
    pub original_sql: String,
    pub assumptions: Vec<String>,
    pub notes: Vec<String>,
    /// A proof attempt reached [`ConsolidateOptions::timeout`] and counted as not proved, so an
    /// `unknown` status may only mean "not decided in time".
    pub timed_out: bool,
    /// Whether the fold may be applied: permitted only with `equivalent`; refused with the
    /// reasons when the proof was found but not admitted, or nothing was proved.
    pub admission: Admission,
    /// Where the fold stands: `proved` (proved and admitted), `conditional` (provable only under
    /// the [`unlockers`](Self::unlockers), or proved but not admitted) or `unknown`. A
    /// conditional fold is never applied: its `admission` stays refused.
    pub tier: Tier,
    /// The route that proved the fold (`None` when it is not proved).
    pub proved_by: Option<ProvedBy>,
    /// Why the fold is not proved, in the prover's vocabulary (`None` when proved, or when a proof
    /// was found but its admission refused it).
    pub unknown_reason: Option<VerdictReason>,
    /// For a conditional fold: everything that would settle it, cheapest first. All are needed.
    pub unlockers: Vec<Unlocker>,
}

impl ConsolidationResult {
    pub fn proven(&self) -> bool {
        self.status == "equivalent"
    }

    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "status": self.status, "reason": self.reason, "target": self.target, "folded": self.folded,
            "sql": self.sql, "original_sql": self.original_sql, "assumptions": self.assumptions,
            "notes": self.notes, "admission": self.admission, "tier": self.tier,
        });
        if self.timed_out {
            out["timed_out"] = json!(true);
        }
        if let Some(route) = self.proved_by {
            out["proved_by"] = json!(route);
        }
        if let Some(reason) = &self.unknown_reason {
            out["unknown_reason"] = json!(reason);
        }
        if !self.unlockers.is_empty() {
            out["unlockers"] = json!(self.unlockers);
        }
        out
    }
}

fn check_models(
    pipeline: &Pipeline,
    members: &[String],
    target: &str,
) -> Result<(), ConsolidationError> {
    for key in members
        .iter()
        .map(String::as_str)
        .chain(std::iter::once(target))
    {
        let model = &pipeline.models[key];
        if !FOLDABLE.contains(&model.kind) {
            return Err(ConsolidationError::new(
                ConsolidationErrorKind::UnsupportedModelKind,
                format!(
                    "{key} is a {}, and only tables and views can be folded",
                    model.kind.as_str()
                ),
            ));
        }
        if opaque(model) {
            return Err(ConsolidationError::new(
                ConsolidationErrorKind::OpaqueQuery,
                format!("{key} could not be read as a plain query"),
            ));
        }
        if !model.pre_operations.is_empty() || !model.post_operations.is_empty() {
            return Err(ConsolidationError::new(
                ConsolidationErrorKind::HasOperations,
                format!("{key} runs pre or post operations, which folding would drop"),
            ));
        }
    }
    let readers = pipeline.downstream();
    let mut outside: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for key in members {
        let found: Vec<String> = readers
            .get(key)
            .into_iter()
            .flatten()
            .filter(|r| r.as_str() != target && !members.contains(r))
            .cloned()
            .collect();
        if !found.is_empty() {
            outside.insert(key.clone(), found);
        }
    }
    if !outside.is_empty() {
        return Err(ConsolidationError {
            kind: ConsolidationErrorKind::StillReadOutside,
            message: format!(
                "{}, which {} not part of the fold",
                blocking_readers(&outside),
                if outside.values().map(Vec::len).sum::<usize>() == 1 {
                    "is"
                } else {
                    "are"
                }
            ),
            readers: outside.clone(),
            generated: false,
        });
    }
    for key in members {
        if readers.get(key).is_none_or(BTreeSet::is_empty) {
            return Err(ConsolidationError::new(
                ConsolidationErrorKind::UnreferencedTable,
                format!("nothing reads {key}, so there is nothing to fold it into"),
            ));
        }
    }
    Ok(())
}

fn unique(base: &str, taken: &mut BTreeSet<String>) -> String {
    let mut name = base.to_string();
    let mut count = 1;
    while taken.contains(&name.to_lowercase()) {
        count += 1;
        name = format!("{base}_{count}");
    }
    taken.insert(name.to_lowercase());
    name
}

/// The SQL of `target` with every table of `members` (in pipeline order) turned into a WITH table.
pub fn fold_sql(
    pipeline: &Pipeline,
    members: &[String],
    target: &str,
) -> Result<String, ConsolidationError> {
    let mut trees: BTreeMap<&str, Query> = BTreeMap::new();
    for key in members
        .iter()
        .map(String::as_str)
        .chain(std::iter::once(target))
    {
        let query = query_or_error(&pipeline.models[key].sql).map_err(|_| {
            ConsolidationError::new(
                ConsolidationErrorKind::UnsupportedQueryShape,
                format!("{key} is not a single SELECT"),
            )
        })?;
        if query.with.as_ref().is_some_and(|w| w.recursive) {
            return Err(ConsolidationError::new(
                ConsolidationErrorKind::UnsupportedQueryShape,
                format!("{key} uses a recursive WITH"),
            ));
        }
        trees.insert(key, query);
    }
    let mut taken: BTreeSet<String> = BTreeSet::new();
    for tree in trees.values() {
        taken.extend(cte_names(tree));
        taken.extend(crate::sqltools::bare_reads(tree));
    }
    let names: BTreeMap<String, String> = members
        .iter()
        .map(|key| {
            (
                key.clone(),
                unique(key.rsplit('.').next().unwrap_or(key), &mut taken),
            )
        })
        .collect();
    let resolve = |name: &str| pipeline.resolve(name);
    let rewritten = |key: &str| -> Result<Query, ConsolidationError> {
        let mut query = trees[key].clone();
        let mut swap = |_: &ObjectName, alias: Option<&Ident>, found: &str| {
            Ok(names.get(found).map(|cte| {
                let alias = crate::sqltools::alias_of(alias, found);
                TableFactor::table(
                    ObjectName(vec![Ident::new(cte.clone())]),
                    (alias != *cte).then(|| Ident::new(alias)),
                )
            }))
        };
        replace_in_query(&mut query, &resolve, &mut swap).map_err(|e| {
            ConsolidationError::new(
                ConsolidationErrorKind::RewriteFailed,
                format!("could not rewrite {key}: {e}"),
            )
        })?;
        Ok(query)
    };
    let mut final_query = rewritten(target)?;
    let mut ctes: Vec<Cte> = Vec::new();
    for key in members {
        ctes.push(Cte {
            name: Ident::new(names[key].clone()),
            query: Box::new(rewritten(key)?),
        });
    }
    let own = final_query.with.take().map(|w| w.ctes).unwrap_or_default();
    ctes.extend(own);
    final_query.with = Some(With {
        recursive: false,
        ctes,
    });
    Ok(print(&final_query))
}

/// [`fold_sql`] over plain `(name, sql)` models without requiring a Dataform project.
pub fn fold_sql_queries(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    members: &[String],
    target: &str,
) -> Result<String, ConsolidationError> {
    let pipeline = Pipeline::from_queries(models, None);
    let target_key = resolve_model(&pipeline, target)
        .map_err(|e| ConsolidationError::new(ConsolidationErrorKind::UnresolvedTarget, e))?;
    let mut resolved_members = Vec::new();
    for name in members {
        let key = resolve_model(&pipeline, name)
            .map_err(|e| ConsolidationError::new(ConsolidationErrorKind::UnresolvedTable, e))?;
        if key != target_key && !resolved_members.contains(&key) {
            resolved_members.push(key);
        }
    }
    if resolved_members.is_empty() {
        return Err(ConsolidationError::new(
            ConsolidationErrorKind::NoFoldableTables,
            "name at least one table to fold into the target",
        ));
    }
    let ordered: Vec<String> = pipeline
        .topological_order()
        .iter()
        .filter(|k| resolved_members.contains(k))
        .cloned()
        .collect();
    fold_sql(&pipeline, &ordered, &target_key)
}

/// Options of [`consolidate_tables`].
#[derive(Debug, Clone, Default)]
pub struct ConsolidateOptions {
    pub schema: Option<ProverSchema>,
    /// Accept proofs that assume a LIMIT picks the same rows from a stored or a recomputed table.
    pub stable_selection: bool,
    /// Allow folding a generated file (see [`kumosql_pipeline::generated_files`]): by default a
    /// target or member whose file is marked as generated from a spec is refused.
    pub include_generated: bool,
    /// Stop each prover call after this long (`None`, the default, is no limit). A call that is
    /// cut short is not a proof: the result is `unknown` with `timed_out` set.
    pub timeout: Option<std::time::Duration>,
    /// What the fold may rest on beyond an unconditional proof (the default admits only an
    /// unconditional proof; see [`crate::pipeline_equivalence::ProveModelsOptions::admission`]).
    pub admission: AdmissionPolicy,
}

fn selection_assumption(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("limit") || lower.contains("tie")
}

/// [`consolidate_tables`] over plain `(name, sql)` models and an optional
/// [`kumosql_pipeline::SourceSchema`], without requiring a Dataform project.
pub fn consolidate_sql(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    source_schema: Option<kumosql_pipeline::SourceSchema>,
    tables: &[String],
    target: &str,
    options: &ConsolidateOptions,
) -> Result<ConsolidationResult, ConsolidationError> {
    let pipeline = Pipeline::from_queries(models, source_schema);
    consolidate_tables(&pipeline, tables, target, options)
}

/// Fold `tables` into `target` and prove the new target returns the rows the old one did.
pub fn consolidate_tables(
    pipeline: &Pipeline,
    tables: &[String],
    target: &str,
    options: &ConsolidateOptions,
) -> Result<ConsolidationResult, ConsolidationError> {
    let target_key = resolve_model(pipeline, target)
        .map_err(|e| ConsolidationError::new(ConsolidationErrorKind::UnresolvedTarget, e))?;
    let mut members: Vec<String> = Vec::new();
    for name in tables {
        let key = resolve_model(pipeline, name)
            .map_err(|e| ConsolidationError::new(ConsolidationErrorKind::UnresolvedTable, e))?;
        if key != target_key && !members.contains(&key) {
            members.push(key);
        }
    }
    if members.is_empty() {
        return Err(ConsolidationError::new(
            ConsolidationErrorKind::NoFoldableTables,
            "name at least one table to fold into the target",
        ));
    }
    if !options.include_generated {
        for key in members.iter().chain(std::iter::once(&target_key)) {
            if let Some(file) = pipeline
                .generated_files
                .iter()
                .find(|g| g.action.as_deref() == Some(key.as_str()))
            {
                let origin = file
                    .spec
                    .as_deref()
                    .map_or("a spec".to_string(), |spec| format!("spec {spec}"));
                return Err(ConsolidationError::new(
                    ConsolidationErrorKind::Generated,
                    format!(
                        "{key} is generated from {origin}, so folding it would be overwritten by the next generation run; edit the spec, or allow edits with include_generated"
                    ),
                ));
            }
        }
    }
    check_models(pipeline, &members, &target_key)?;
    let members: Vec<String> = pipeline
        .topological_order()
        .iter()
        .filter(|k| members.contains(k))
        .cloned()
        .collect();
    let sql = fold_sql(pipeline, &members, &target_key)?;
    if crate::sqltools::single_query(&sql).is_none() {
        return Err(ConsolidationError::new(
            ConsolidationErrorKind::RewriteFailed,
            format!("could not rewrite {target_key}"),
        ));
    }
    let original = pipeline.models[&target_key].sql.clone();
    let mut notes = Vec::new();
    for key in &members {
        let model = &pipeline.models[key];
        if !model.non_null.is_empty() || !model.unique_keys.is_empty() {
            notes.push(format!(
                "{key} declared assertions that are dropped with it"
            ));
        }
    }
    // the cheap route: the same query once the tables are inlined and aliases renamed
    if congruent_fold(pipeline, &members, &target_key, &sql) {
        return Ok(ConsolidationResult {
            status: "equivalent".into(),
            reason: "the folded target is the same query as the original once its tables are inlined and aliases are renamed (congruence)".into(),
            target: target_key,
            folded: members,
            sql,
            original_sql: original,
            assumptions: Vec::new(),
            notes,
            timed_out: false,
            admission: Admission::permit(AdmissionReason::new(
                AdmissionCode::Proven,
                "the same query once aliases are renamed: nothing is assumed",
            )),
            tier: Tier::Proved,
            proved_by: Some(ProvedBy::Congruence),
            unknown_reason: None,
            unlockers: Vec::new(),
        });
    }
    let mut candidate: BTreeMap<String, String> = pipeline
        .models
        .iter()
        .filter(|(k, m)| m.is_query() && !members.contains(k))
        .map(|(k, m)| (k.clone(), m.sql.clone()))
        .collect();
    candidate.insert(target_key.clone(), sql.clone());
    let reads = Reads::new(pipeline);
    let check = check_observable_admitting(
        pipeline,
        &candidate,
        std::slice::from_ref(&target_key),
        &reads,
        options.schema.as_ref(),
        None,
        &[],
        options.timeout,
        Authority {
            policy: options.admission,
            stable_selection: options.stable_selection,
            conditional: true,
            ..Authority::default()
        },
    );
    let (ok, assumptions, why, admission) = (
        check.ok,
        check.assumptions,
        check.why,
        check.admission.clone(),
    );
    if ok {
        let unstable: Vec<&String> = assumptions
            .iter()
            .filter(|a| selection_assumption(a))
            .collect();
        if let Some(first) = unstable.first() {
            if !options.stable_selection {
                return Ok(ConsolidationResult {
                    status: "unknown".into(),
                    reason: format!(
                        "the proof assumes that {first}; folding replaces a stored table with a recomputed query, so a LIMIT can pick other rows when the physical or tie order differs (state a stable-selection contract to accept this)"
                    ),
                    target: target_key,
                    folded: members,
                    sql,
                    original_sql: original,
                    assumptions: Vec::new(),
                    notes,
                    timed_out: false,
                    admission: Admission::refuse(AdmissionReason::new(
                        AdmissionCode::ExternalPremise,
                        first.to_string(),
                    )),
                    tier: Tier::Conditional,
                    proved_by: Some(ProvedBy::Prover),
                    unknown_reason: None,
                    unlockers: vec![Unlocker::flag(FLAG_STABLE_SELECTION)],
                });
            }
            notes.push("accepted on your stable-selection contract: a LIMIT picks the same rows from a stored or a recomputed table".into());
        }
        return Ok(ConsolidationResult {
            status: "equivalent".into(),
            reason: "proved equal to the original by the pipeline prover".into(),
            target: target_key,
            folded: members,
            sql,
            original_sql: original,
            assumptions,
            notes,
            timed_out: false,
            tier: Tier::Proved,
            proved_by: Some(ProvedBy::Prover),
            unknown_reason: None,
            unlockers: Vec::new(),
            admission,
        });
    }
    let timed_out = kumosql_prover::deadline::is_timeout_reason(&why);
    let mut why = if why.is_empty() {
        "not proved".to_string()
    } else {
        why
    };
    let tie_refused = !options.stable_selection
        && admission.reasons.iter().any(|r| {
            matches!(
                r.code,
                AdmissionCode::ExternalPremise | AdmissionCode::OutOfScope
            ) && selection_assumption(&r.detail)
        });
    if tie_refused {
        why = format!(
            "{why}; folding replaces a stored table with a recomputed query, so a LIMIT can pick other rows when the physical or tie order differs (state a stable-selection contract to accept this)"
        );
    }
    let hidden = star_without_columns(
        pipeline,
        members.iter().chain(std::iter::once(&target_key)),
        options.schema.as_ref(),
    );
    if !hidden.is_empty() {
        why = format!(
            "{why}; SELECT * reads {}, whose columns are not declared (declare them or load the BigQuery catalog)",
            hidden.join(", ")
        );
    }
    // what would settle it: the options and premises behind each proof the prover found or
    // nearly found, the facts a conditional proof holds under, the inputs a typed reason names
    let mut unlockers = proof_tiers::unlockers_from_decisions(&check.proofs);
    unlockers.extend(proof_tiers::unlockers_from_condition_values(
        &check.conditions,
    ));
    if tie_refused {
        unlockers.push(Unlocker::flag(FLAG_STABLE_SELECTION));
    }
    if !hidden.is_empty() {
        unlockers.push(Unlocker::missing(proof_tiers::MissingInput::Schema));
    }
    let found = check.proofs.iter().any(|d| {
        matches!(
            d.outcome,
            kumosql_prover::admission::ProofOutcome::Unconditional
                | kumosql_prover::admission::ProofOutcome::Scoped
                | kumosql_prover::admission::ProofOutcome::Conditional
        ) && d.unresolved.is_none()
    });
    let unknown_reason = (!found).then(|| {
        if timed_out {
            VerdictReason::new(
                UnknownReasonCode::Timeout,
                "fold",
                Resolution {
                    kind: ResolutionKind::RaiseLimit,
                    detail: "raise the time limit of each proof (--timeout-seconds)".into(),
                    rule_family: None,
                },
            )
        } else if !check.conditions.is_empty() {
            VerdictReason::new(
                UnknownReasonCode::MissingDeclaration,
                "fold",
                Resolution {
                    kind: ResolutionKind::Declaration,
                    detail: "declare, or confirm with the generated checks, the facts the fold holds under".into(),
                    rule_family: None,
                },
            )
        } else {
            proof_tiers::unknown_reason_of(&why, "fold")
        }
    });
    if check.conditions.is_empty() && !found {
        if let Some(reason) = &unknown_reason {
            unlockers.extend(proof_tiers::unlockers_from_reason(reason));
        }
    }
    let unlockers = normalize_unlockers(unlockers);
    Ok(ConsolidationResult {
        status: "unknown".into(),
        reason: why,
        target: target_key,
        folded: members,
        sql,
        original_sql: original,
        assumptions: Vec::new(),
        notes,
        timed_out,
        admission,
        tier: if unlockers.is_empty() {
            Tier::Unknown
        } else {
            Tier::Conditional
        },
        proved_by: None,
        unknown_reason,
        unlockers,
    })
}

/// The congruence route of a fold: the original target and the folded one, each with every table
/// it reads inlined, are the same query once aliases are renamed (see [`proof_tiers::congruent`]).
fn congruent_fold(pipeline: &Pipeline, members: &[String], target: &str, folded_sql: &str) -> bool {
    use crate::pipeline_equivalence::inlined;
    let Some((left, _)) = inlined(pipeline, target, &[]) else {
        return false;
    };
    let mut folded = pipeline.clone();
    for member in members {
        folded.models.remove(member);
    }
    let Some(model) = folded.models.get_mut(target) else {
        return false;
    };
    model.sql = folded_sql.to_string();
    model.raw_text = folded_sql.to_string();
    folded.invalidate();
    let Some((right, _)) = inlined(&folded, target, &[]) else {
        return false;
    };
    match (
        crate::sqltools::single_query(&left),
        crate::sqltools::single_query(&right),
    ) {
        (Some(l), Some(r)) => proof_tiers::congruent(&l, &r),
        _ => false,
    }
}

/// Tables read by a `SELECT *` in the given models whose columns the prover does not know.
fn star_without_columns<'a>(
    pipeline: &Pipeline,
    keys: impl Iterator<Item = &'a String>,
    schema: Option<&ProverSchema>,
) -> Vec<String> {
    let fallback = crate::pipeline_equivalence::prover_schema(pipeline);
    let schema = schema.unwrap_or(&fallback);
    let mut found: Vec<String> = Vec::new();
    for key in keys {
        let Some(query) = crate::sqltools::single_query(&pipeline.models[key].sql) else {
            continue;
        };
        let mut star = false;
        query.walk_selects(|s| star |= s.projection.iter().any(SelectItem::is_star));
        if !star {
            continue;
        }
        for table in crate::sqltools::physical_reads(&query) {
            let name = pipeline.resolve(&table).unwrap_or(table);
            let known = schema.table(&name).is_some_and(|t| !t.columns.is_empty());
            if !known && !found.contains(&name) {
                found.push(name);
            }
        }
    }
    found
}
