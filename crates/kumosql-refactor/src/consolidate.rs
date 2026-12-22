//! Fold a chain of intermediate tables into the table that ends it, and prove nothing changed.
//!
//! [`consolidate_tables`] rewrites `target` so it reads straight from what the folded tables read:
//! each folded table becomes a `WITH` table of the target's own query, named after the table it
//! replaces and ordered sources first, and every reference to it points at that name. The result is
//! a **read-only preview**: the new SQL and a verdict. `equivalent` means the pipeline prover proved
//! the new target returns the rows the original target did; anything else is `unknown` and nothing
//! is claimed. No file is ever written.
//!
//! A folded table that a model outside the set still reads is never folded: the call is refused
//! naming every such reader ([`ConsolidationError::readers`], [`blocking_readers`]), because
//! dropping the table would break it. A standalone assertion is not such a reader: it checks the
//! table rather than building on it, so it is reported in [`FoldFollowUp::assertion_readers`]
//! instead, and with [`ConsolidateOptions::migrate_assertions`] rewritten to read what the folded
//! tables read. The inline `assertions` of a folded table are listed in
//! [`FoldFollowUp::dropped_assertions`], or settled like `reduce` settles them
//! ([`FoldFollowUp::migrated_assertions`]). A folded table that a usage export names
//! ([`ConsolidateOptions::usage`]) is refused unless [`ConsolidateOptions::allow_delete`] names it.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::{Model, ModelKind, Pipeline, Target};
use kumosql_prover::{ProverSchema, Resolution, ResolutionKind, UnknownReasonCode, VerdictReason};
use kumosql_sql::ast::*;
use serde_json::{json, Value};

use crate::pipeline_equivalence::{
    may_be_off, opaque, prove_models, resolve_model, Admission, AdmissionCode, AdmissionPolicy,
    AdmissionReason, Authority, ProveModelsOptions,
};
use crate::project_reduction::keep_set::{usage_matches, UsageRef};
use crate::project_reduction::migration::{self, Check, Decision, Destination, Probe};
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
    ExternallyConsumed,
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
            Self::ExternallyConsumed => "externally_consumed",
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
            Self::UnsupportedModelKind => "only enabled table, view, and sql models can be folded",
            Self::OpaqueQuery => "a model could not be read as a plain SQL query",
            Self::HasOperations => "a model runs pre or post operations that folding would drop",
            Self::StillReadOutside => "a table to fold is still read by a model outside the fold",
            Self::ExternallyConsumed => {
                "a table to fold is named by a usage export, so a reader outside the project still reads it"
            }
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
    /// For a fold left unknown only because rows can tie (see
    /// [`ConsolidateOptions::same_tie_breaking`]): one read-only query per tie-dependent window of
    /// the folded tables and the target, counting the groups of rows that tie.
    pub tie_check_sql: Vec<String>,
    /// What else the fold touches: assertions on the folded tables, and folded tables a usage
    /// export names.
    pub follow_up: FoldFollowUp,
}

/// What a fold does to the assertions on the tables it folds away, and which of those tables a
/// usage export names. Every list is empty when nothing applies. Model keys and check text only:
/// the SQL given is the proposal's own.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FoldFollowUp {
    /// [`ConsolidateOptions::migrate_assertions`] was in effect.
    pub migrate_assertions: bool,
    /// Each standalone assertion (`type: "assertion"`) that reads a folded table:
    /// `{model, path, reads, status, why, sql?}`. `status` is `migrated` (`sql` is the assertion's
    /// query with the folded tables it reads inlined as WITH tables, proved to return the rows it
    /// returned) or `dropped` (it would read a table that is gone).
    pub assertion_readers: Vec<Value>,
    /// Each check of a folded table's inline `assertions` that is settled, as `reduce` reports it:
    /// `{model, path, check, status, target, why}`, `status` being `subsumed` (the target is proved
    /// to return the same rows on the columns the check reads and already states it) or
    /// `migrated` (to the target's config, or to a new standalone assertion over the folded
    /// table's own query, listed in [`Self::assertion_files`]).
    pub migrated_assertions: Vec<Value>,
    /// Each check of a folded table's inline `assertions` that goes with it: `{model, path, check,
    /// why}`.
    pub dropped_assertions: Vec<Value>,
    /// The standalone assertion files the migration proposes: `{model, path, migrated_from,
    /// text}`. Nothing is written; tables are named by key in `text`.
    pub assertion_files: Vec<Value>,
    /// Each folded table that a usage export names and [`ConsolidateOptions::allow_delete`]
    /// allowed: `{model, usage_exports}`.
    pub externally_consumed: Vec<Value>,
}

impl FoldFollowUp {
    fn extend_json(&self, out: &mut Value) {
        if self.migrate_assertions {
            out["migrate_assertions"] = json!(true);
        }
        for (name, list) in [
            ("assertion_readers", &self.assertion_readers),
            ("migrated_assertions", &self.migrated_assertions),
            ("dropped_assertions", &self.dropped_assertions),
            ("assertion_files", &self.assertion_files),
            ("externally_consumed", &self.externally_consumed),
        ] {
            if !list.is_empty() {
                out[name] = json!(list);
            }
        }
    }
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
        if !self.tie_check_sql.is_empty() {
            out["tie_check_sql"] = json!(self.tie_check_sql);
        }
        self.follow_up.extend_json(&mut out);
        out
    }
}

/// Check the fold's models. Returns, for each standalone assertion that reads a folded table,
/// the folded tables it reads: an assertion checks a table rather than building on it, so it never
/// blocks the fold.
fn check_models(
    pipeline: &Pipeline,
    members: &[String],
    target: &str,
) -> Result<BTreeMap<String, Vec<String>>, ConsolidationError> {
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
        if may_be_off(model) {
            return Err(ConsolidationError::new(
                ConsolidationErrorKind::UnsupportedModelKind,
                format!("{key} is disabled, or may be: Dataform does not rebuild its table"),
            ));
        }
    }
    let readers = pipeline.downstream();
    let is_assertion = |key: &str| {
        pipeline
            .models
            .get(key)
            .is_some_and(|m| m.kind == ModelKind::Assertion)
    };
    let mut outside: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut assertions: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for key in members {
        let found: Vec<String> = readers
            .get(key)
            .into_iter()
            .flatten()
            .filter(|r| r.as_str() != target && !members.contains(r))
            .cloned()
            .collect();
        let (checks, models): (Vec<String>, Vec<String>) =
            found.into_iter().partition(|r| is_assertion(r));
        for assertion in checks {
            assertions.entry(assertion).or_default().push(key.clone());
        }
        if !models.is_empty() {
            outside.insert(key.clone(), models);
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
        // an assertion that checks it is not something to fold it into
        if !readers
            .get(key)
            .is_some_and(|found| found.iter().any(|r| !is_assertion(r)))
        {
            return Err(ConsolidationError::new(
                ConsolidationErrorKind::UnreferencedTable,
                format!("nothing reads {key}, so there is nothing to fold it into"),
            ));
        }
    }
    Ok(assertions)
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
    /// Admit execution assumptions (`--admit execution`), as `reduce` and `minimize` do (see
    /// [`Authority::admit_execution`]): a fold whose proof rests on stable-per-query calls
    /// (`CURRENT_DATE()`, `CURRENT_TIMESTAMP()`, ...) or on float aggregation order is admitted,
    /// and the premise is listed in `assumptions` and as an `authorized_premise` reason of
    /// `admission`. Off by default.
    pub admit_execution: bool,
    /// `--same-tie-breaking` (see [`Authority::same_tie_breaking`]): the fold may assume tied
    /// rows are broken alike, when it leaves every tie-dependent window as it was.
    pub same_tie_breaking: bool,
    /// Settle the inline `assertions` (`uniqueKey`, `nonNull`, `rowConditions`) of each folded
    /// table as `reduce --migrate-assertions` does, and rewrite each standalone assertion that
    /// reads a folded table to read what the folded tables read. Every move is proved; what cannot
    /// be settled is listed as dropped. Nothing is written: the result proposes it (see
    /// [`FoldFollowUp`]). Off by default: the inline checks are listed as dropped.
    pub migrate_assertions: bool,
    /// Tables named by usage exports (`--usage`): a folded table one of them names is read by
    /// something outside the project, so the fold is refused unless
    /// [`allow_delete`](Self::allow_delete) names it.
    pub usage: Vec<UsageRef>,
    /// Folded tables that may go although a usage export names them (`--allow-delete`).
    pub allow_delete: Vec<String>,
}

impl ConsolidateOptions {
    /// What the fold check may rest on, and the refactor-check options of each assertion it moves.
    /// Every field of the three structs is listed: a new one does not compile until it is placed.
    fn proof_options(&self) -> (Authority, ProveModelsOptions) {
        let ConsolidateOptions {
            schema,
            stable_selection,
            include_generated: _,
            timeout,
            admission,
            admit_execution,
            same_tie_breaking,
            migrate_assertions: _,
            usage: _,
            allow_delete: _,
        } = self;
        let authority = Authority {
            policy: *admission,
            stable_selection: *stable_selection,
            // a fold adds WITH tables, so the two queries never share the identical context
            // congruence needs
            congruence: false,
            shared_choice: false,
            conditional: true,
            admit_execution: *admit_execution,
            same_tie_breaking: *same_tie_breaking,
        };
        let models = ProveModelsOptions {
            declared: Vec::new(),
            schema: schema.clone(),
            edited_copy: false,
            conditional: false,
            bounded_check: None,
            timeout: *timeout,
            contracts: None,
            admission: *admission,
            stable_selection: *stable_selection,
            congruence: false,
            shared_choice: false,
            admit_execution: *admit_execution,
            same_tie_breaking: *same_tie_breaking,
        };
        (authority, models)
    }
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
    let externally_consumed = consumed_check(pipeline, &members, options)?;
    let assertion_readers = check_models(pipeline, &members, &target_key)?;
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
    let mut follow_up = FoldFollowUp {
        migrate_assertions: options.migrate_assertions,
        externally_consumed,
        ..FoldFollowUp::default()
    };
    settle_assertions(
        pipeline,
        &members,
        &target_key,
        &assertion_readers,
        options,
        &mut follow_up,
        &mut notes,
    );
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
            follow_up,
            tie_check_sql: Vec::new(),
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
        options.proof_options().0,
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
            // the caller already assumes tied rows are broken alike, and decide_proof
            // admitted this only for windows the fold leaves as they were
            .filter(|a| {
                selection_assumption(a)
                    && !((options.same_tie_breaking || options.admit_execution)
                        && a.starts_with(kumosql_prover::smt::SAME_TIE_BREAKING_ASSUMPTION))
            })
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
                    follow_up,
                    tie_check_sql: Vec::new(),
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
            follow_up,
            tie_check_sql: Vec::new(),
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
    let about_ties = why.contains(kumosql_prover::smt::UNSTABLE_SELECTION_REASON)
        || why.contains(kumosql_prover::admission::TIE_REFUSAL);
    let mut tie_check_sql = Vec::new();
    if about_ties && !(options.same_tie_breaking || options.admit_execution) {
        // a fold inlines the folded tables' own queries, so their windows stay as they are
        for key in members.iter().chain(std::iter::once(&target_key)) {
            let query = pipeline
                .models
                .get(key)
                .and_then(|m| kumosql_sql::parse_query(&m.sql).ok());
            for check in query.iter().flat_map(kumosql_prover::tie_check_sql) {
                crate::util::push_unique(&mut tie_check_sql, check);
            }
        }
    }
    if !tie_check_sql.is_empty() {
        why.push_str("; --same-tie-breaking assumes tied rows are broken alike (tie_check_sql counts the tied groups)");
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
        follow_up,
        tie_check_sql,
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

/// The folded tables a usage export names: refused unless [`ConsolidateOptions::allow_delete`]
/// names them, and then listed (`{model, usage_exports}`).
fn consumed_check(
    pipeline: &Pipeline,
    members: &[String],
    options: &ConsolidateOptions,
) -> Result<Vec<Value>, ConsolidationError> {
    if options.usage.is_empty() {
        return Ok(Vec::new());
    }
    let mut allowed: Vec<String> = Vec::new();
    for name in &options.allow_delete {
        let key = resolve_model(pipeline, name)
            .map_err(|e| ConsolidationError::new(ConsolidationErrorKind::UnresolvedTable, e))?;
        allowed.push(key);
    }
    let mut named: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for reference in &options.usage {
        for key in usage_matches(pipeline, &reference.table) {
            if members.contains(&key) {
                let exports = named.entry(key).or_default();
                if !exports.contains(&reference.source) {
                    exports.push(reference.source.clone());
                }
            }
        }
    }
    let (allow, refuse): (Vec<_>, Vec<_>) = named
        .into_iter()
        .partition(|(key, _)| allowed.contains(key));
    if !refuse.is_empty() {
        let line = refuse
            .iter()
            .map(|(key, exports)| format!("{key} is named by usage export {}", exports.join(", ")))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(ConsolidationError::new(
            ConsolidationErrorKind::ExternallyConsumed,
            format!(
                "{line}, so a reader outside the project still reads it and folding it away would break that reader; allow it with allow_delete (--allow-delete)"
            ),
        ));
    }
    Ok(allow
        .into_iter()
        .map(|(model, exports)| json!({"model": model, "usage_exports": exports}))
        .collect())
}

/// The checks of `model`'s inline `assertions` and whether they are all known (none is when the
/// model is switched off).
fn inline_checks(model: &Model) -> (Vec<Check>, bool) {
    if let Some(checks) = migration::checks_of(model) {
        return (checks, true);
    }
    if model.disabled {
        return (Vec::new(), true);
    }
    let mut out: Vec<Check> = model
        .assertion_unique_keys
        .iter()
        .filter(|k| !k.is_empty())
        .cloned()
        .map(Check::UniqueKey)
        .collect();
    out.extend(model.non_null.iter().cloned().map(Check::NonNull));
    out.extend(
        model
            .row_conditions
            .iter()
            .cloned()
            .map(Check::RowCondition),
    );
    out.dedup();
    (out, false)
}

/// The folded tables `key` reads, directly or through other folded tables, in fold order.
fn members_upstream(pipeline: &Pipeline, members: &[String], key: &str) -> Vec<String> {
    let upstream = pipeline.upstream();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut todo: Vec<String> = upstream.get(key).into_iter().flatten().cloned().collect();
    while let Some(next) = todo.pop() {
        if members.contains(&next) && seen.insert(next.clone()) {
            todo.extend(upstream.get(&next).into_iter().flatten().cloned());
        }
    }
    members
        .iter()
        .filter(|m| seen.contains(*m))
        .cloned()
        .collect()
}

/// Prove that `after` returns the rows `before` does, both read against the original project,
/// under the fold's own options. `Err` carries why not.
fn probe_holds(
    pipeline: &Pipeline,
    before: &str,
    after: &str,
    options: &ConsolidateOptions,
) -> Result<(), String> {
    let mut probe = pipeline.clone();
    let mut keys: Vec<String> = Vec::new();
    for (name, sql) in [
        ("kumosql_probe.fold_rows_before", before),
        ("kumosql_probe.fold_rows_after", after),
    ] {
        let model = Model::new(Target::from_key(name), ModelKind::Sql, sql);
        keys.push(model.key());
        probe.models.insert(model.key(), model);
    }
    probe.invalidate();
    let result = prove_models(&probe, &keys[0], &keys[1], &options.proof_options().1)?;
    if result.admitted() {
        Ok(())
    } else {
        Err(result.reason)
    }
}

/// Where the inline checks of the folded table `source` can go, as `reduce` settles them: the
/// target, when it is proved to return `source`'s rows on the columns the checks read and its
/// config states them or can take them, else a standalone assertion over `source`'s own query
/// (the folded tables it reads inlined), proved to return those rows. `None` when neither is
/// proved.
fn settle_member(
    pipeline: &Pipeline,
    members: &[String],
    target: &str,
    source: &str,
    checks: &[Check],
    options: &ConsolidateOptions,
) -> Option<Decision> {
    let source_columns: Option<BTreeSet<String>> =
        crate::sqltools::select_names(&pipeline.models[source].sql).map(|c| migration::lower(&c));
    let has_conditions = checks.iter().any(|c| matches!(c, Check::RowCondition(_)));
    let target_model = &pipeline.models[target];
    if let Some(target_columns) =
        crate::sqltools::select_names(&target_model.sql).map(|c| migration::lower(&c))
    {
        let mut known = target_columns.clone();
        known.extend(source_columns.iter().flatten().cloned());
        let read: BTreeSet<String> = checks.iter().flat_map(|c| c.reads(&known)).collect();
        let fits = (source_columns.is_some() || !has_conditions)
            && read.is_subset(&target_columns)
            && source_columns
                .as_ref()
                .is_none_or(|columns| read.is_subset(columns));
        if fits {
            let existing = migration::checks_of(target_model).unwrap_or_default();
            let marked: Vec<(Check, bool)> = checks
                .iter()
                .map(|c| (c.clone(), c.covered_by(&existing)))
                .collect();
            let add: Vec<Check> = marked
                .iter()
                .filter(|(_, covered)| !covered)
                .map(|(c, _)| c.clone())
                .collect();
            let editable = add.is_empty()
                || (target_model.path.is_some()
                    && migration::checks_of(target_model).is_some()
                    && migration::add_config_assertions(&target_model.raw_text, &existing, &add)
                        .is_some());
            if editable {
                let cols = migration::projection(&read);
                let probe = Probe {
                    name: migration::probe_name(source),
                    original: format!("SELECT {cols} FROM {}", migration::table_sql(source)),
                    candidate: format!("SELECT {cols} FROM {}", migration::table_sql(target)),
                };
                if probe_holds(pipeline, &probe.original, &probe.candidate, options).is_ok() {
                    return Some(Decision {
                        source: source.to_string(),
                        checks: marked,
                        destination: Destination::Table {
                            model: target.to_string(),
                            add,
                        },
                        probe,
                    });
                }
            }
        }
    }
    // a standalone assertion over the source's own query, the folded tables it reads inlined
    let upstream = members_upstream(pipeline, members, source);
    let expanded = if upstream.is_empty() {
        pipeline.models[source].sql.clone()
    } else {
        fold_sql(pipeline, &upstream, source).ok()?
    };
    let read: BTreeSet<String> = match &source_columns {
        Some(columns) => checks.iter().flat_map(|c| c.reads(columns)).collect(),
        None if !has_conditions => checks
            .iter()
            .flat_map(|c| c.reads(&BTreeSet::new()))
            .collect(),
        None => return None,
    };
    let files =
        migration::standalone_queries(&pipeline.models[source].target.name, checks, &expanded)?;
    let cols = migration::projection(&read);
    let probe = Probe {
        name: migration::probe_name(source),
        original: format!("SELECT {cols} FROM {}", migration::table_sql(source)),
        candidate: format!("SELECT {cols} FROM ({expanded}) AS {}", migration::ROWS),
    };
    probe_holds(pipeline, &probe.original, &probe.candidate, options).ok()?;
    Some(Decision {
        source: source.to_string(),
        checks: checks.iter().map(|c| (c.clone(), false)).collect(),
        destination: Destination::Standalone { files },
        probe,
    })
}

fn dropped(model: &str, path: Option<&str>, checks: &[Check], why: &str) -> Vec<Value> {
    checks
        .iter()
        .map(|check| json!({"model": model, "path": path, "check": check.to_json(), "why": why}))
        .collect()
}

/// What the fold does to the assertions on the folded tables (see [`FoldFollowUp`]).
fn settle_assertions(
    pipeline: &Pipeline,
    members: &[String],
    target: &str,
    readers: &BTreeMap<String, Vec<String>>,
    options: &ConsolidateOptions,
    follow_up: &mut FoldFollowUp,
    notes: &mut Vec<String>,
) {
    let mut taken: BTreeSet<String> = pipeline
        .models
        .values()
        .map(|m| m.target.name.to_lowercase())
        .collect();
    let mut paths: BTreeSet<String> = pipeline
        .models
        .values()
        .filter_map(|m| m.path.clone())
        .collect();
    for key in members {
        let model = &pipeline.models[key];
        let path = model.path.as_deref();
        let (checks, complete) = inline_checks(model);
        if !options.migrate_assertions {
            if !model.non_null.is_empty() || !model.unique_keys.is_empty() {
                notes.push(format!(
                    "{key} declared assertions that are dropped with it"
                ));
            }
            follow_up.dropped_assertions.extend(dropped(
                key,
                path,
                &checks,
                "it goes with the folded table (--migrate-assertions moves it to the target's config or to a standalone assertion)",
            ));
            continue;
        }
        if checks.is_empty() {
            continue;
        }
        let decision = if complete {
            settle_member(pipeline, members, target, key, &checks, options)
        } else {
            None
        };
        let Some(decision) = decision else {
            notes.push(format!(
                "{key} declared assertions that are dropped with it"
            ));
            follow_up.dropped_assertions.extend(dropped(
                key,
                path,
                &checks,
                if complete {
                    "neither the target nor a standalone assertion over the folded table's own query is proved to return its rows on the columns the check reads"
                } else {
                    "part of the table's assertions is computed, so they cannot be moved"
                },
            ));
            continue;
        };
        let mut written: Vec<(String, String)> = Vec::new();
        if let Destination::Standalone { files } = &decision.destination {
            let directory = path
                .and_then(|p| p.rsplit_once('/'))
                .map(|(d, _)| format!("{d}/"))
                .unwrap_or_default();
            for (stem, sql) in files {
                let mut name = stem.clone();
                let mut n = 2;
                while taken.contains(&name.to_lowercase())
                    || paths.contains(&format!("{directory}{name}.sqlx"))
                {
                    name = format!("{stem}_{n}");
                    n += 1;
                }
                taken.insert(name.to_lowercase());
                let file = path.map(|_| format!("{directory}{name}.sqlx"));
                if let Some(file) = &file {
                    paths.insert(file.clone());
                }
                follow_up.assertion_files.push(json!({
                    "model": name, "path": file, "migrated_from": key,
                    "text": migration::standalone_file_for(
                        &model.target.name, &model.tags, sql, "the consolidation",
                    ),
                }));
                written.push((name, file.unwrap_or_default()));
            }
        }
        follow_up.migrated_assertions.extend(migration::entries(
            &decision,
            path,
            pipeline.models[target].path.as_deref(),
            &written,
        ));
    }
    for (assertion, reads) in readers {
        let model = &pipeline.models[assertion];
        let outcome: Result<String, String> = if !options.migrate_assertions {
            Err("it reads a table the fold removes, so it would stop running (--migrate-assertions rewrites it to read what the folded tables read)".into())
        } else if opaque(model) {
            Err("its query could not be read as a plain query, so it cannot be rewritten".into())
        } else {
            match fold_sql(pipeline, &members_upstream(pipeline, members, assertion), assertion) {
                Err(e) => Err(format!("its query could not be rewritten ({})", e.kind.code())),
                Ok(sql) => probe_holds(pipeline, &model.sql, &sql, options)
                    .map(|()| sql)
                    .map_err(|why| {
                        format!(
                            "the rewritten query is not proved to return the rows it returned ({why})"
                        )
                    }),
            }
        };
        let mut entry = json!({"model": assertion, "path": model.path, "reads": reads});
        match outcome {
            Ok(sql) => {
                entry["status"] = json!("migrated");
                entry["why"] = json!("rewritten to read what the folded tables read, with them inlined as WITH tables; proved to return the rows it returned");
                entry["sql"] = json!(sql);
            }
            Err(why) => {
                notes.push(format!(
                    "the assertion {assertion} reads {} and is dropped with the fold",
                    reads.join(", ")
                ));
                entry["status"] = json!("dropped");
                entry["why"] = json!(why);
            }
        }
        follow_up.assertion_readers.push(entry);
    }
}
