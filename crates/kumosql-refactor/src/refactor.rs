//! Refactor a pipeline while some tables must stay: PROTECTED, EDITABLE and everything else.
//!
//! Each model is in one of three classes (saved like scopes: a class is a list of saved scopes plus
//! explicit model names):
//!
//! * **protected**: the table must keep existing and return the same rows; its SQL may change;
//! * **editable**: may be deleted, merged into another model, inlined into its readers or rewritten;
//! * **frozen** (everything else): read as it is, never modified. A model a frozen model reads is
//!   *exposed*: observable like a protected one, because the frozen model cannot be edited.
//!
//! [`search`] explores moves (drop an unread editable model, inline an editable model into its
//! readers, merge two editable models that return the same columns from the same tables) and keeps
//! a state only when every observable model of the new pipeline is **proved** equal to the original
//! ([`crate::pipeline_equivalence::prove_models`]) **and** the proof is admitted for automatic use
//! under [`SearchOptions::admission`]; a result that is not proved is rejected, so unknown never
//! passes, and a proof that is only scoped or conditional is rejected with its refusal reasons. The kept states are reduced to the Pareto front over total complexity and
//! model count. The result is a set of suggestions: nothing here edits a project file.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Instant;

use kumosql_pipeline::{Model, Pipeline, Target};
use kumosql_prover::ProverSchema;
use serde_json::{json, Value};

use crate::pipeline_equivalence::{
    all_of, prove_models, refusal_of, Admission, AdmissionCode, AdmissionPolicy, AdmissionReason,
    Authority, Equivalence, ProofDecision, ProveModelsOptions,
};
use crate::scopes::{self, ScopeLookup, ValueSource};
use crate::sqltools::{
    inline_into, redirect, replace_tables, select_names, single_query, table_for,
};
use crate::util::{fold, quoted};
use crate::workspace::Workspace;

pub const SECTION: &str = "refactor";
pub const CLASSES: &[&str] = &["protected", "editable"];
pub const MAX_INLINE_CHARS: usize = 200_000;
/// Weights on model count against complexity for the descents.
pub const WEIGHTS: &[f64] = &[0.0, 2.0, 5.0, 10.0, 25.0, 1000.0];
pub const SUFFIX: &str = "__after";

// ---------------------------------------------------------------------------------- classes

/// Saved scopes and explicit model names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    pub scopes: Vec<String>,
    pub models: Vec<String>,
}

impl Selection {
    pub fn to_json(&self) -> Value {
        json!({"scopes": self.scopes, "models": self.models})
    }
}

/// The protected and editable selections.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Classes {
    pub protected: Selection,
    pub editable: Selection,
}

impl Classes {
    pub fn to_json(&self) -> Value {
        json!({"protected": self.protected.to_json(), "editable": self.editable.to_json()})
    }
}

fn selection(data: Option<&Value>, label: &str) -> Result<Selection, String> {
    let Some(data) = data.filter(|d| !d.is_null()) else {
        return Ok(Selection::default());
    };
    let Some(map) = data.as_object() else {
        return Err(format!("{label} must be an object with scopes and models"));
    };
    let mut lists: Vec<Vec<String>> = Vec::new();
    for field in ["scopes", "models"] {
        let items = match map.get(field) {
            None => Vec::new(),
            Some(Value::Array(items)) => items.clone(),
            Some(_) => return Err(format!("{label}.{field} must be a list of names")),
        };
        if items
            .iter()
            .any(|i| i.as_str().is_none_or(|s| s.trim().is_empty()))
        {
            return Err(format!("{label}.{field} must be a list of names"));
        }
        if items.len() > 5000 {
            return Err(format!("{label}.{field} is too long"));
        }
        lists.push(crate::util::dedup_keep_order(
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_string()),
        ));
    }
    Ok(Selection {
        scopes: lists.remove(0),
        models: lists.remove(0),
    })
}

/// Validate classes; every scope named must be saved.
pub fn parse_classes(data: &Value, saved: &ScopeLookup) -> Result<Classes, String> {
    let Some(map) = data.as_object() else {
        return Err("refactor classes must be an object".into());
    };
    let classes = Classes {
        protected: selection(map.get("protected"), "protected")?,
        editable: selection(map.get("editable"), "editable")?,
    };
    for (label, sel) in [
        ("protected", &classes.protected),
        ("editable", &classes.editable),
    ] {
        if let Some(name) = sel.scopes.iter().find(|n| !saved.contains_key(&fold(n))) {
            return Err(format!(
                "{label}: there is no saved scope called {}",
                quoted(name)
            ));
        }
    }
    Ok(classes)
}

/// The saved classes (a deleted scope leaves the model names in force).
pub fn load_classes(ws: &Workspace) -> Classes {
    parse_classes(&ws.section(SECTION, json!({})), &scopes::saved_lookup(ws)).unwrap_or_default()
}

pub fn save_classes(ws: &Workspace, data: &Value) -> Result<Classes, String> {
    let classes = parse_classes(data, &scopes::saved_lookup(ws))?;
    ws.set_section(SECTION, classes.to_json())?;
    Ok(classes)
}

fn matches(
    pipeline: &Pipeline,
    key: &str,
    sel: &Selection,
    lookup: &ScopeLookup,
    values: &dyn ValueSource,
) -> bool {
    let wanted: BTreeSet<String> = sel.models.iter().map(|m| fold(m)).collect();
    let model = &pipeline.models[key];
    if wanted.contains(&fold(key)) || wanted.contains(&fold(&model.target.name)) {
        return true;
    }
    if sel.scopes.is_empty() {
        return false;
    }
    let record = scopes::model_record(pipeline, key, None, &scopes::RecordContext::default());
    sel.scopes.iter().any(|name| {
        lookup
            .get(&fold(name))
            .is_some_and(|scope| scope.matches_with(&record, lookup, values).unwrap_or(false))
    })
}

/// `{model key: protected | editable | frozen}`; protected wins, and models that are not queries
/// (and assertions) are frozen.
pub fn classify(
    pipeline: &Pipeline,
    classes: &Classes,
    lookup: &ScopeLookup,
    values: &dyn ValueSource,
) -> BTreeMap<String, String> {
    pipeline
        .models
        .iter()
        .map(|(key, model)| {
            let role = if !model.is_query() || model.kind == kumosql_pipeline::ModelKind::Assertion
            {
                "frozen"
            } else if matches(pipeline, key, &classes.protected, lookup, values) {
                "protected"
            } else if matches(pipeline, key, &classes.editable, lookup, values) {
                "editable"
            } else {
                "frozen"
            };
            (key.clone(), role.to_string())
        })
        .collect()
}

// ---------------------------------------------------------------------------------- reads

/// Which pipeline models each SQL text reads (cached per text).
pub struct Reads<'p> {
    pipeline: &'p Pipeline,
    // A new immutable pipeline binding (including extra names) starts a new cache scope.
    scope: Arc<()>,
    extra: BTreeSet<String>,
    cache: RefCell<BTreeMap<String, BTreeSet<String>>>,
}

impl<'p> Reads<'p> {
    pub fn new(pipeline: &'p Pipeline) -> Self {
        Reads {
            pipeline,
            scope: Arc::new(()),
            extra: BTreeSet::new(),
            cache: RefCell::default(),
        }
    }

    /// Also count reads of these keys (tables that exist only in a candidate).
    pub fn with_extra(pipeline: &'p Pipeline, extra: BTreeSet<String>) -> Self {
        Reads {
            pipeline,
            scope: Arc::new(()),
            extra,
            cache: RefCell::default(),
        }
    }

    pub fn resolve(&self, name: &str) -> Option<String> {
        let lower = name.to_lowercase();
        if let Some(found) = self.extra.iter().find(|k| k.to_lowercase() == lower) {
            return Some(found.clone());
        }
        self.pipeline.resolve(name)
    }

    pub fn of(&self, sql: &str) -> BTreeSet<String> {
        if let Some(hit) = self.cache.borrow().get(sql) {
            return hit.clone();
        }
        let found: BTreeSet<String> = single_query(sql)
            .map(|q| {
                crate::sqltools::physical_reads(&q)
                    .iter()
                    .filter_map(|r| self.resolve(r))
                    .filter(|k| self.pipeline.models.contains_key(k) || self.extra.contains(k))
                    .collect()
            })
            .unwrap_or_default();
        self.cache
            .borrow_mut()
            .insert(sql.to_string(), found.clone());
        found
    }
}

fn after_target(target: &Target) -> Target {
    Target::new(
        target.database.clone(),
        target.schema.clone(),
        format!("{}{SUFFIX}", target.name),
    )
}

/// The original models plus an `__after` copy of every candidate model that changed or reads one that
/// did, restricted to what `observable` (and their copies) read.
pub fn combined_pipeline(
    pipeline: &Pipeline,
    candidate: &BTreeMap<String, String>,
    reads: &Reads<'_>,
    observable: &[String],
) -> (Pipeline, BTreeMap<String, String>) {
    let changed: BTreeSet<String> = candidate
        .iter()
        .filter(|(k, sql)| pipeline.models.get(*k).is_none_or(|m| m.sql != **sql))
        .map(|(k, _)| k.clone())
        .collect();
    let mut affected = changed.clone();
    loop {
        let before = affected.len();
        for (key, sql) in candidate {
            if !affected.contains(key) && !reads.of(sql).is_disjoint(&affected) {
                affected.insert(key.clone());
            }
        }
        if affected.len() == before {
            break;
        }
    }
    let mut keep: BTreeSet<String> = BTreeSet::new();
    let mut todo: Vec<String> = observable
        .iter()
        .filter(|k| affected.contains(*k))
        .cloned()
        .collect();
    let mut seen_after = BTreeSet::new();
    while let Some(key) = todo.pop() {
        if !seen_after.insert(key.clone()) {
            continue;
        }
        keep.insert(key.clone());
        if let Some(sql) = candidate.get(&key) {
            todo.extend(
                reads
                    .of(sql)
                    .into_iter()
                    .filter(|r| candidate.contains_key(r) && affected.contains(r)),
            );
        }
    }
    let mut todo: Vec<String> = keep.iter().cloned().collect();
    while let Some(key) = todo.pop() {
        let mut all = BTreeSet::new();
        if let Some(model) = pipeline.models.get(&key) {
            all.extend(reads.of(&model.sql));
        }
        if let Some(sql) = candidate.get(&key) {
            all.extend(reads.of(sql));
        }
        for read in all {
            if pipeline.models.contains_key(&read) && keep.insert(read.clone()) {
                todo.push(read);
            }
        }
    }
    let affected: BTreeSet<String> = affected.into_iter().filter(|k| keep.contains(k)).collect();
    let mut models: BTreeMap<String, Model> = pipeline
        .models
        .iter()
        .filter(|(k, _)| keep.contains(*k))
        .map(|(k, m)| (k.clone(), m.clone()))
        .collect();
    let mut renamed: BTreeMap<String, String> = BTreeMap::new();
    for key in &affected {
        let Some(original) = pipeline.models.get(key) else {
            continue;
        };
        let target = after_target(&original.target);
        let mut copy = original.clone();
        copy.name = target.name.clone();
        copy.target = target;
        copy.sql = String::new();
        copy.path = None;
        copy.dependencies = Vec::new();
        let after_key = copy.key();
        renamed.insert(key.clone(), after_key.clone());
        models.insert(after_key, copy);
    }
    for key in &affected {
        let Some(sql) = candidate.get(key) else {
            continue;
        };
        let resolve = |name: &str| reads.resolve(name);
        let mut swap = |_: &kumosql_sql::ast::ObjectName,
                        alias: Option<&kumosql_sql::ast::Ident>,
                        found: &str| {
            Ok(renamed
                .get(found)
                .map(|after| table_for(after, &crate::sqltools::alias_of(alias, found))))
        };
        let new_sql = replace_tables(sql, &resolve, &mut swap).unwrap_or_else(|_| sql.clone());
        if let Some(after) = renamed.get(key) {
            if let Some(model) = models.get_mut(after) {
                model.sql = new_sql.clone();
                model.raw_text = new_sql;
            }
        }
    }
    let mut combined = Pipeline::new(
        models.into_values(),
        pipeline.sources.values().cloned(),
        pipeline.source_schema.clone(),
    );
    combined.default_project = pipeline.default_project.clone();
    combined.default_dataset = pipeline.default_dataset.clone();
    combined.source_unique_keys = pipeline.source_unique_keys.clone();
    (combined, renamed)
}

fn closure_signature(
    candidate: &BTreeMap<String, String>,
    key: &str,
    reads: &Reads<'_>,
) -> Vec<(String, String)> {
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    let mut todo = vec![key.to_string()];
    while let Some(model) = todo.pop() {
        if seen.contains_key(&model) {
            continue;
        }
        let Some(sql) = candidate.get(&model) else {
            continue;
        };
        seen.insert(model.clone(), sql.clone());
        todo.extend(reads.of(sql));
    }
    seen.into_iter().collect()
}

/// Create with `ProofCache::default()`. Reuse is restricted to a single set of proof inputs.
pub type ProofCache = RefCell<CachedProofs>;

#[derive(Default)]
pub struct CachedProofs {
    scope: Option<Arc<()>>,
    schema: Option<ProverSchema>,
    declared: Vec<Equivalence>,
    authority: Authority,
    entries: BTreeMap<(String, Vec<(String, String)>), AdmittedHit>,
}

/// Whether every observable model of a candidate pipeline is proved equal **and** admitted.
#[derive(Debug, Clone, PartialEq)]
pub struct ObservableCheck {
    /// Every changed observable model has an admitted proof.
    pub ok: bool,
    /// The premises the admitted proofs rest on (with the declared equivalences used).
    pub assumptions: Vec<String>,
    /// Why not, when not `ok`: a model that was not proved, or a proof automatic use refuses.
    pub why: String,
    /// The conjunction of the changed observable models' admissions (permitted when nothing
    /// observable changed).
    pub admission: Admission,
    /// Each prover call behind the verdict of the model that was not admitted (empty when `ok`).
    pub proofs: Vec<ProofDecision>,
    /// The facts the unproved model would hold under, with a check query for each (only with
    /// [`Authority::conditional`]).
    pub conditions: Vec<Value>,
}

fn unchanged_admission() -> Admission {
    Admission::permit(AdmissionReason::new(
        AdmissionCode::Unchanged,
        "no observable model or anything upstream of one changed",
    ))
}

/// `(every observable model proved equal and admitted, assumptions, why not)` for a candidate
/// pipeline, under the default (strict) [`AdmissionPolicy`]: see [`check_observable_admitting`].
pub fn check_observable(
    pipeline: &Pipeline,
    candidate: &BTreeMap<String, String>,
    observable: &[String],
    reads: &Reads<'_>,
    schema: Option<&ProverSchema>,
    cache: Option<&ProofCache>,
    declared: &[Equivalence],
) -> (bool, Vec<String>, String) {
    check_observable_within(
        pipeline, candidate, observable, reads, schema, cache, declared, None,
    )
}

/// [`check_observable`] with a time limit for each prover call (`None`: no limit). A call cut
/// short is not a proof, and the reason it leaves says it `timed out`
/// ([`kumosql_prover::deadline::is_timeout_reason`]).
#[allow(clippy::too_many_arguments)]
pub fn check_observable_within(
    pipeline: &Pipeline,
    candidate: &BTreeMap<String, String>,
    observable: &[String],
    reads: &Reads<'_>,
    schema: Option<&ProverSchema>,
    cache: Option<&ProofCache>,
    declared: &[Equivalence],
    timeout: Option<std::time::Duration>,
) -> (bool, Vec<String>, String) {
    let check = check_observable_admitting(
        pipeline,
        candidate,
        observable,
        reads,
        schema,
        cache,
        declared,
        timeout,
        Authority::default(),
    );
    (check.ok, check.assumptions, check.why)
}

/// [`check_observable_within`] under an explicit [`Authority`]: a changed observable model counts
/// only when [`prove_models`] proves it equal to its original **and** the verdict's
/// [`crate::pipeline_equivalence::PipelineResult::admission`] permits the edit. A proof that is
/// found but refused (scoped to successful runs, resting on declared keys or equivalences, ...)
/// rejects the candidate with the refusal as its reason.
#[allow(clippy::too_many_arguments)]
pub fn check_observable_admitting(
    pipeline: &Pipeline,
    candidate: &BTreeMap<String, String>,
    observable: &[String],
    reads: &Reads<'_>,
    schema: Option<&ProverSchema>,
    cache: Option<&ProofCache>,
    declared: &[Equivalence],
    timeout: Option<std::time::Duration>,
    authority: Authority,
) -> ObservableCheck {
    let refused = |why: String| ObservableCheck {
        ok: false,
        assumptions: Vec::new(),
        admission: Admission::refuse(AdmissionReason::new(AdmissionCode::Refused, why.clone())),
        why,
        proofs: Vec::new(),
        conditions: Vec::new(),
    };
    if !std::ptr::eq(pipeline, reads.pipeline) {
        return refused("the read bindings belong to another pipeline".to_string());
    }
    if let Some(cache) = cache {
        let mut c = cache.borrow_mut();
        if !c
            .scope
            .as_ref()
            .is_some_and(|s| Arc::ptr_eq(s, &reads.scope))
            || c.schema.as_ref() != schema
            || c.declared != declared
            || c.authority != authority
        {
            c.entries.clear();
            c.scope = Some(reads.scope.clone());
            c.schema = schema.cloned();
            c.declared = declared.to_vec();
            c.authority = authority;
        }
    }
    if let Some(missing) = observable.iter().find(|k| !candidate.contains_key(*k)) {
        return refused(format!("{missing} no longer exists"));
    }
    let (combined, renamed) = combined_pipeline(pipeline, candidate, reads, observable);
    let mut assumptions: Vec<String> = Vec::new();
    let mut admissions: Vec<Admission> = Vec::new();
    for key in observable {
        let Some(after) = renamed.get(key) else {
            continue; // neither it nor anything upstream changed
        };
        let signature = (key.clone(), closure_signature(candidate, key, reads));
        let hit = cache.and_then(|c| c.borrow().entries.get(&signature).cloned());
        let hit = match hit {
            Some(hit) => hit,
            None => {
                let Authority {
                    policy,
                    stable_selection,
                    congruence,
                    shared_choice,
                    conditional,
                    admit_execution,
                    same_tie_breaking,
                } = authority;
                let options = ProveModelsOptions {
                    declared: declared.to_vec(),
                    schema: schema.cloned(),
                    edited_copy: true,
                    conditional,
                    bounded_check: None,
                    timeout,
                    contracts: None,
                    admission: policy,
                    stable_selection,
                    congruence,
                    shared_choice,
                    admit_execution,
                    same_tie_breaking,
                };
                let outcome = match prove_models(&combined, key, after, &options) {
                    Ok(result) => {
                        let why = if result.proven() && !result.admitted() {
                            format!("{key}: {}", refusal_of(&result.admission))
                        } else {
                            format!("{key}: {}", result.reason)
                        };
                        AdmittedHit {
                            ok: result.admitted(),
                            assumptions: result
                                .assumptions
                                .iter()
                                .chain(&result.equivalences)
                                .cloned()
                                .collect(),
                            why,
                            admission: result.admission,
                            proofs: result.proofs,
                            conditions: result.conditions,
                        }
                    }
                    Err(error) => AdmittedHit {
                        ok: false,
                        assumptions: Vec::new(),
                        why: format!("{key}: {error}"),
                        admission: Admission::refuse(AdmissionReason::new(
                            AdmissionCode::Unsupported,
                            error,
                        )),
                        proofs: Vec::new(),
                        conditions: Vec::new(),
                    },
                };
                if let Some(cache) = cache {
                    cache
                        .borrow_mut()
                        .entries
                        .insert(signature, outcome.clone());
                }
                outcome
            }
        };
        if !hit.ok {
            return ObservableCheck {
                ok: false,
                assumptions: Vec::new(),
                why: hit.why,
                admission: hit.admission,
                proofs: hit.proofs,
                conditions: hit.conditions,
            };
        }
        for a in hit.assumptions {
            crate::util::push_unique(&mut assumptions, a);
        }
        admissions.push(hit.admission);
    }
    ObservableCheck {
        ok: true,
        assumptions,
        why: String::new(),
        admission: all_of(admissions, unchanged_admission()),
        proofs: Vec::new(),
        conditions: Vec::new(),
    }
}

/// A cached answer of [`check_observable_admitting`] for one observable model.
#[derive(Debug, Clone, PartialEq)]
pub struct AdmittedHit {
    pub ok: bool,
    pub assumptions: Vec<String>,
    pub why: String,
    pub admission: Admission,
    pub proofs: Vec<ProofDecision>,
    pub conditions: Vec<Value>,
}

// ---------------------------------------------------------------------------------- costs

/// Structural complexity of SQL, falling back to a size proxy when it cannot be scored.
pub struct Complexity {
    cache: RefCell<BTreeMap<String, f64>>,
    pub unscored: RefCell<usize>,
}

impl Default for Complexity {
    fn default() -> Self {
        Complexity {
            cache: RefCell::default(),
            unscored: RefCell::new(0),
        }
    }
}

impl Complexity {
    pub fn score(&self, sql: &str) -> f64 {
        if let Some(hit) = self.cache.borrow().get(sql) {
            return *hit;
        }
        let value = match kumosql_sql::complexity(sql) {
            Ok(c) => c.score,
            Err(_) => {
                *self.unscored.borrow_mut() += 1;
                crate::util::round_to(sql.len() as f64 / 40.0, 1)
            }
        };
        self.cache.borrow_mut().insert(sql.to_string(), value);
        value
    }
}

/// One proved state of the search.
#[derive(Debug, Clone, PartialEq)]
pub struct RefactorState {
    /// Present models and their SQL.
    pub sql: BTreeMap<String, String>,
    pub moves: Vec<String>,
    pub complexity: f64,
    pub models: usize,
    pub assumptions: Vec<String>,
    /// Why the moves may be applied: the conjunction of every accepted move's admission (the
    /// baseline is `unchanged`).
    pub admission: Admission,
}

impl RefactorState {
    fn cost(&self) -> (f64, usize) {
        (self.complexity, self.models)
    }
}

fn dominates(a: &RefactorState, b: &RefactorState) -> bool {
    a.complexity <= b.complexity && a.models <= b.models && a.cost() != b.cost()
}

struct Setup<'p> {
    roles: BTreeMap<String, String>,
    observable: BTreeSet<String>,
    reads: Reads<'p>,
    score: Complexity,
}

impl Setup<'_> {
    fn modifiable(&self, key: &str) -> bool {
        matches!(
            self.roles.get(key).map(String::as_str),
            Some("protected" | "editable")
        )
    }

    fn state(
        &self,
        sql: BTreeMap<String, String>,
        moves: Vec<String>,
        assumptions: Vec<String>,
    ) -> RefactorState {
        let total: f64 = sql.values().map(|s| self.score.score(s)).sum();
        RefactorState {
            models: sql.len(),
            complexity: crate::util::round_to(total, 2),
            sql,
            moves,
            assumptions,
            admission: Admission::permit(AdmissionReason::new(
                AdmissionCode::Unchanged,
                "the project as given",
            )),
        }
    }

    fn depends_on(&self, current: &BTreeMap<String, String>, model: &str, target: &str) -> bool {
        let mut seen = BTreeSet::new();
        let mut todo = vec![model.to_string()];
        while let Some(key) = todo.pop() {
            if key == target {
                return true;
            }
            if !seen.insert(key.clone()) {
                continue;
            }
            if let Some(sql) = current.get(&key) {
                todo.extend(self.reads.of(sql));
            }
        }
        false
    }

    fn moves(&self, current: &BTreeMap<String, String>) -> Vec<(String, BTreeMap<String, String>)> {
        let resolve = |name: &str| self.reads.resolve(name);
        let mut readers: BTreeMap<&String, BTreeSet<String>> =
            current.keys().map(|k| (k, BTreeSet::new())).collect();
        for (key, sql) in current {
            for read in self.reads.of(sql) {
                if read != *key {
                    if let Some(slot) = readers.get_mut(&read) {
                        slot.insert(key.clone());
                    }
                }
            }
        }
        let mut out = Vec::new();
        for key in current.keys() {
            if self.roles.get(key).map(String::as_str) != Some("editable")
                || self.observable.contains(key)
            {
                continue;
            }
            let users = &readers[key];
            if users.is_empty() {
                let mut next = current.clone();
                next.remove(key);
                out.push((format!("drop {key}"), next));
                continue;
            }
            if users.iter().all(|u| self.modifiable(u)) {
                let changed: Result<BTreeMap<String, String>, _> = users
                    .iter()
                    .map(|u| {
                        inline_into(&current[u], key, &current[key], &resolve)
                            .map(|s| (u.clone(), s))
                    })
                    .collect();
                if let Ok(changed) = changed {
                    if changed.values().all(|s| s.len() <= MAX_INLINE_CHARS) {
                        let mut next = current.clone();
                        next.remove(key);
                        next.extend(changed);
                        out.push((
                            format!(
                                "inline {key} into {}",
                                users.iter().cloned().collect::<Vec<_>>().join(", ")
                            ),
                            next,
                        ));
                    }
                }
            }
        }
        // merge an editable model into another that returns the same columns from the same tables
        let mut groups: BTreeMap<(Vec<String>, BTreeSet<String>), Vec<String>> = BTreeMap::new();
        for (key, sql) in current {
            if let Some(names) = select_names(sql) {
                let names: Vec<String> = names.iter().map(|n| n.to_lowercase()).collect();
                groups
                    .entry((names, self.reads.of(sql)))
                    .or_default()
                    .push(key.clone());
            }
        }
        for members in groups.values() {
            for key in members {
                if self.roles.get(key).map(String::as_str) != Some("editable")
                    || self.observable.contains(key)
                {
                    continue;
                }
                for other in members {
                    if other == key || self.depends_on(current, other, key) {
                        continue;
                    }
                    let users = &readers[key];
                    if !users.iter().all(|u| self.modifiable(u)) {
                        continue;
                    }
                    let changed: Result<BTreeMap<String, String>, _> = users
                        .iter()
                        .map(|u| {
                            redirect(&current[u], key, other, &resolve).map(|s| (u.clone(), s))
                        })
                        .collect();
                    let Ok(changed) = changed else {
                        continue;
                    };
                    let mut next = current.clone();
                    next.remove(key);
                    next.extend(changed);
                    out.push((format!("merge {key} into {other}"), next));
                    break; // one target per model: the others are equivalent copies
                }
            }
        }
        out
    }
}

/// The search's answer.
#[derive(Debug, Clone, PartialEq)]
pub struct RefactorResult {
    pub roles: BTreeMap<String, String>,
    pub observable: Vec<String>,
    pub baseline: RefactorState,
    pub front: Vec<RefactorState>,
    pub tried: usize,
    pub rejected: usize,
    pub reasons: BTreeMap<String, usize>,
    pub rejected_moves: Vec<Value>,
    pub stopped: String,
    pub seconds: f64,
    pub unscored: usize,
}

impl RefactorResult {
    pub fn to_json(&self, pipeline: &Pipeline) -> Value {
        let item = |entry: &RefactorState| {
            let changed: BTreeMap<&String, &String> = entry
                .sql
                .iter()
                .filter(|(k, v)| pipeline.models.get(*k).is_some_and(|m| m.sql != **v))
                .collect();
            json!({
                "moves": entry.moves, "complexity": entry.complexity, "models": entry.models,
                "deleted": self.baseline.sql.keys().filter(|k| !entry.sql.contains_key(*k)).collect::<Vec<_>>(),
                "changed": changed, "assumptions": entry.assumptions,
                "admission": entry.admission,
            })
        };
        let count = |label: &str| self.roles.values().filter(|r| *r == label).count();
        let mut reasons: Vec<(&String, &usize)> = self.reasons.iter().collect();
        reasons.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        json!({
            "classes": {"protected": count("protected"), "editable": count("editable"), "frozen": count("frozen")},
            "observable": self.observable,
            "baseline": {"complexity": self.baseline.complexity, "models": self.baseline.models},
            "front": self.front.iter().map(item).collect::<Vec<_>>(),
            "tried": self.tried, "rejected": self.rejected, "rejected_moves": self.rejected_moves,
            "rejected_reasons": reasons.into_iter().take(5).map(|(k, v)| (k.clone(), json!(v))).collect::<serde_json::Map<_, _>>(),
            "stopped": self.stopped, "seconds": crate::util::round_to(self.seconds, 1),
            "complexity_unscored_models": self.unscored,
            "evidence": "proof: every observable model is proved equal to its original by prove_models, and the proof is admitted for automatic use",
        })
    }
}

/// Limits of [`search`].
#[derive(Clone)]
pub struct SearchOptions {
    pub schema: Option<ProverSchema>,
    pub max_states: usize,
    pub max_seconds: f64,
    pub cancelled: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
    pub progress: Option<std::sync::Arc<dyn Fn(&str) + Send + Sync>>,
    /// What a kept move may rest on beyond an unconditional proof. The default admits only
    /// unconditional proofs: a move proved only for inputs on which both pipelines succeed, or
    /// only with the declared keys and NOT NULL columns, is rejected with that reason.
    pub admission: AdmissionPolicy,
}

impl Default for SearchOptions {
    fn default() -> Self {
        SearchOptions {
            schema: None,
            max_states: 40,
            max_seconds: 300.0,
            cancelled: None,
            progress: None,
            admission: AdmissionPolicy::default(),
        }
    }
}

/// Explore proved-safe moves and return the Pareto front over (complexity, model count).
pub fn search(
    pipeline: &Pipeline,
    roles: &BTreeMap<String, String>,
    options: &SearchOptions,
) -> RefactorResult {
    let started = Instant::now();
    let reads = Reads::new(pipeline);
    let candidate_models: BTreeMap<String, String> = pipeline
        .models
        .iter()
        .filter(|(_, m)| m.is_query())
        .map(|(k, m)| (k.clone(), m.sql.clone()))
        .collect();
    let mut exposed = BTreeSet::new();
    for (key, role) in roles {
        if role == "frozen" {
            if let Some(model) = pipeline.models.get(key).filter(|m| m.is_query()) {
                exposed.extend(reads.of(&model.sql));
            }
        }
    }
    let mut observable: BTreeSet<String> = roles
        .iter()
        .filter(|(_, r)| *r == "protected")
        .map(|(k, _)| k.clone())
        .collect();
    observable.extend(
        exposed
            .into_iter()
            .filter(|k| candidate_models.contains_key(k)),
    );
    let observable_list: Vec<String> = observable.iter().cloned().collect();
    let setup = Setup {
        roles: roles.clone(),
        observable,
        reads,
        score: Complexity::default(),
    };
    let baseline = setup.state(candidate_models, Vec::new(), Vec::new());
    let cache: ProofCache = RefCell::default();
    let mut result = RefactorResult {
        roles: roles.clone(),
        observable: observable_list.clone(),
        baseline: baseline.clone(),
        front: vec![baseline.clone()],
        tried: 0,
        rejected: 0,
        reasons: BTreeMap::new(),
        rejected_moves: Vec::new(),
        stopped: String::new(),
        seconds: 0.0,
        unscored: 0,
    };
    let mut verified = 0usize;
    let mut stop = String::new();
    let out_of_budget = |verified: usize| -> String {
        if options.cancelled.as_ref().is_some_and(|c| c()) {
            return "cancel".into();
        }
        if started.elapsed().as_secs_f64() > options.max_seconds {
            return "time limit".into();
        }
        if verified >= options.max_states {
            return "state limit".into();
        }
        String::new()
    };
    'weights: for weight in WEIGHTS {
        let mut current = baseline.clone();
        loop {
            stop = out_of_budget(verified);
            if !stop.is_empty() {
                break 'weights;
            }
            let mut options_list: Vec<(f64, String, RefactorState)> = Vec::new();
            for (label, sql) in setup.moves(&current.sql) {
                let mut moves = current.moves.clone();
                moves.push(label.clone());
                let child = setup.state(sql, moves, current.assumptions.clone());
                let gain = (current.complexity - child.complexity)
                    + weight * (current.models as f64 - child.models as f64);
                if gain > 0.0 {
                    options_list.push((-gain, label, child));
                }
            }
            options_list.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
            let mut taken: Option<RefactorState> = None;
            for (_, label, child) in options_list {
                stop = out_of_budget(verified);
                if !stop.is_empty() {
                    break 'weights;
                }
                result.tried += 1;
                let check = check_observable_admitting(
                    pipeline,
                    &child.sql,
                    &observable_list,
                    &setup.reads,
                    options.schema.as_ref(),
                    Some(&cache),
                    &[],
                    None,
                    Authority::from(options.admission),
                );
                let (ok, assumptions, why) = (check.ok, check.assumptions, check.why);
                if !ok {
                    result.rejected += 1;
                    let reason: String = why
                        .split_once(':')
                        .map(|(_, r)| r)
                        .unwrap_or(&why)
                        .trim()
                        .chars()
                        .take(80)
                        .collect();
                    *result.reasons.entry(reason).or_default() += 1;
                    if result.rejected_moves.len() < 20
                        && !result.rejected_moves.iter().any(|m| m["move"] == label)
                    {
                        result.rejected_moves.push(json!({"move": label, "why": why.chars().take(200).collect::<String>()}));
                    }
                    continue;
                }
                verified += 1;
                let mut state = child;
                state.assumptions = crate::util::dedup_keep_order(
                    current.assumptions.iter().cloned().chain(assumptions),
                );
                state.admission = current.admission.clone().and(check.admission);
                if let Some(progress) = &options.progress {
                    progress(&format!(
                        "{label}: proved ({} models, complexity {})",
                        state.models, state.complexity
                    ));
                }
                taken = Some(state);
                break;
            }
            let Some(next) = taken else {
                break;
            };
            current = next;
            if !result
                .front
                .iter()
                .any(|o| dominates(o, &current) || o.cost() == current.cost())
            {
                result.front.retain(|e| !dominates(&current, e));
                result.front.push(current.clone());
            }
        }
    }
    result.stopped = stop;
    result.front.sort_by(|a, b| {
        a.models
            .cmp(&b.models)
            .then(a.complexity.total_cmp(&b.complexity))
    });
    result.seconds = started.elapsed().as_secs_f64();
    result.unscored = *setup.score.unscored.borrow();
    result
}

/// The models of a pipeline with their roles, for the Refactor page.
pub fn classes_view(
    ws: &Workspace,
    pipeline: Option<&Pipeline>,
    values: &dyn ValueSource,
) -> Value {
    let classes = load_classes(ws);
    let lookup = scopes::saved_lookup(ws);
    let models: Vec<Value> = pipeline
        .map(|p| {
            let roles = classify(p, &classes, &lookup, values);
            p.models
                .iter()
                .map(|(k, m)| json!({"key": k, "kind": m.kind.as_str(), "role": roles.get(k).cloned().unwrap_or_else(|| "frozen".into())}))
                .collect()
        })
        .unwrap_or_default();
    json!({
        "classes": classes.to_json(),
        "scopes": scopes::list_scopes(ws).iter().map(|s| s.name.clone()).collect::<Vec<_>>(),
        "models": models,
    })
}
