//! Prove two tables of a Dataform pipeline equivalent, layer by layer.
//!
//! Comparing `E` (A -> B -> C -> D -> E) with `E2` (A -> G -> H -> I -> E2) does not need the
//! pipelines flattened first. Models are visited from the sources upward; each model's SQL is read
//! with every table already shown equal to another replaced by that table (declared equivalences
//! and layer lemmas alike), and it is compared only with models that now read the same tables. Each
//! match is one prover call and becomes a lemma for the layers above.
//!
//! When layer matching cannot connect the two, the fallback inlines every upstream model as a
//! derived table and proves the flat queries, within a size limit. A verdict of `equivalent` needs
//! every step proven; anything else is `unknown` (or `conditional`, which is never counted as
//! proven), never wrong.
//!
//! A model is read as its query only when its stored rows are what that query returns: an
//! incremental model, one with pre or post operations, a script, or one whose values change from run
//! to run (a clock, RAND, a UUID) is never matched with another model nor inlined into a reader. Two
//! models with the same SQL are matched without the prover only when nothing in it depends on row
//! order or ties.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use kumosql_pipeline::{Model, ModelKind, Pipeline};
use kumosql_prover::{
    prove_equivalent, EquivalenceStatus, ProveOptions, ProverSchema, TableSchema,
};
use kumosql_sql::ast::*;
use serde_json::{json, Value};

use crate::sqltools::{
    bare_reads, cte_names, nondeterministic, print, query_or_error, replace_in_query,
    run_dependent, single_query, table_for, ReplaceError,
};

pub const MAX_INLINE_CHARS: usize = 400_000;
pub const MAX_SOLVER_CALLS: usize = 300;

/// The verdict of [`prove_models`].
#[derive(Debug, Clone, PartialEq)]
pub struct PipelineResult {
    /// `equivalent`, `conditional` or `unknown`.
    pub status: String,
    pub reason: String,
    /// `same`, `layers` or `inlined`.
    pub method: String,
    pub lemmas: Vec<String>,
    pub equivalences: Vec<String>,
    pub assumptions: Vec<String>,
    /// The bounded check of the two flat queries, when nothing was proven.
    pub bounded: Option<Value>,
    /// The facts a `conditional` verdict holds under.
    pub conditions: Vec<Value>,
    /// Some proof attempt reached [`ProveModelsOptions::timeout`] and counted as not proven, so
    /// an `unknown` or `conditional` verdict may only mean "not decided in time".
    pub timed_out: bool,
    /// Contract facts ([`ProveModelsOptions::contracts`]) that did not reach the prover as schema
    /// facts, each with the reason: not admitted under the policy, admitted but not expressible
    /// in a schema, or not applicable to this project. Empty without contracts.
    pub excluded_contracts: Vec<String>,
}

impl PipelineResult {
    fn unknown(reason: impl Into<String>) -> Self {
        PipelineResult {
            status: "unknown".into(),
            reason: reason.into(),
            method: String::new(),
            lemmas: Vec::new(),
            equivalences: Vec::new(),
            assumptions: Vec::new(),
            bounded: None,
            conditions: Vec::new(),
            timed_out: false,
            excluded_contracts: Vec::new(),
        }
    }

    pub fn proven(&self) -> bool {
        self.status == "equivalent"
    }

    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "status": self.status, "reason": self.reason, "method": self.method,
            "lemmas": self.lemmas, "equivalences": self.equivalences, "assumptions": self.assumptions,
        });
        if let Some(bounded) = &self.bounded {
            out["bounded"] = bounded.clone();
        }
        if !self.conditions.is_empty() {
            out["conditions"] = json!(self.conditions);
        }
        if self.timed_out {
            out["timed_out"] = json!(true);
        }
        out
    }
}

/// A declared fact: two tables hold the same rows with the same column names. Proofs that use it
/// list it in their assumptions.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Equivalence {
    /// The table reads are rewritten to (lower case).
    pub representative: String,
    /// The table whose reads are rewritten (lower case).
    pub member: String,
}

impl Equivalence {
    pub fn new(representative: &str, member: &str) -> Self {
        Equivalence {
            representative: representative.to_lowercase(),
            member: member.to_lowercase(),
        }
    }

    pub fn label(&self) -> String {
        format!("{} ≡ {}", self.member, self.representative)
    }
}

/// Options of [`prove_models`].
#[derive(Clone, Default)]
pub struct ProveModelsOptions {
    pub declared: Vec<Equivalence>,
    /// Facts the prover may use (default: what the pipeline declares).
    pub schema: Option<ProverSchema>,
    /// `second` is `first` with its SQL edited and run the same way (the refactor check), so an
    /// incremental or operations model may be compared with it.
    pub edited_copy: bool,
    /// Try facts taken from the queries when nothing is proven outright (`conditional`).
    pub conditional: bool,
    /// Run when nothing was proven; its JSON is kept as its own evidence level.
    pub bounded_check: Option<std::sync::Arc<dyn Fn(&str, &str) -> Option<Value> + Send + Sync>>,
    /// Stop each prover call after this long (`None`, the default, is no limit). A call that is
    /// cut short counts as not proven, and the verdict then reports `timed_out`.
    pub timeout: Option<Duration>,
    /// Admitted contract facts to give the prover besides what the pipeline declares (see
    /// [`kumosql_contracts::ProverBridge`]). They are written into the schema (the pipeline's, or
    /// [`schema`](Self::schema) when set) by [`kumosql_contracts::ProverBridge::apply`], so only
    /// facts the bridge's policy admitted take part. A proof that rests on a fact the policy left
    /// conditional lists it in `assumptions`; what was left out is in
    /// [`PipelineResult::excluded_contracts`].
    pub contracts: Option<std::sync::Arc<kumosql_contracts::ProverBridge>>,
}

/// The text is not one query the prover can read.
pub fn opaque(model: &Model) -> bool {
    !model.is_query()
        || model.sql.contains("__sqlx_token_")
        || model.sql.contains("${")
        || single_query(&model.sql).is_none()
}

/// Why the table a model writes may hold other rows than its query returns, or `""`.
pub fn stored_rows_differ(model: &Model) -> &'static str {
    match model.kind {
        ModelKind::Incremental => "is incremental, so its rows depend on its run history",
        ModelKind::Unknown => {
            "has a config type that cannot be read without running the project, so it may be incremental"
        }
        _ if !model.pre_operations.is_empty() || !model.post_operations.is_empty() => {
            "runs pre or post operations, which can change its rows"
        }
        _ => "",
    }
}

/// The model `name` names: its exact key (ignoring case), or the one key ending with `.name`.
pub fn resolve_model(pipeline: &Pipeline, name: &str) -> Result<String, String> {
    let wanted = name.trim_matches('`').to_lowercase();
    if let Some(key) = pipeline.models.keys().find(|k| k.to_lowercase() == wanted) {
        return Ok(key.clone());
    }
    let matches: Vec<&String> = pipeline
        .models
        .keys()
        .filter(|k| k.to_lowercase().ends_with(&format!(".{wanted}")))
        .collect();
    if matches.len() == 1 {
        return Ok(matches[0].clone());
    }
    Err(format!("{wanted} is not a model of the loaded project"))
}

/// The prover facts a pipeline declares: source columns and types, model output columns, and the
/// NOT NULL columns and unique keys of assertions and declarations.
pub fn prover_schema(pipeline: &Pipeline) -> ProverSchema {
    let mut schema = ProverSchema::new();
    for (key, columns) in &pipeline.source_schema {
        let table = TableSchema::new(columns.keys().map(|c| c.to_lowercase())).with_types(
            columns
                .iter()
                .filter(|(_, t)| !t.is_empty())
                .map(|(c, t)| (c.to_lowercase(), t.to_uppercase())),
        );
        schema.add_table(key, table);
    }
    for (key, keys) in &pipeline.source_unique_keys {
        let mut table = TableSchema::default();
        for k in keys {
            table = table.with_unique_key(k.iter().map(|c| c.to_lowercase()));
        }
        schema.add_table(key, table);
    }
    for (key, model) in &pipeline.models {
        let columns = pipeline.output_columns(key);
        let mut table = TableSchema::new(columns.iter().map(|c| c.to_lowercase()));
        table = table.with_not_null(model.non_null.iter().map(|c| c.to_lowercase()));
        for k in &model.unique_keys {
            table = table.with_unique_key(k.iter().map(|c| c.to_lowercase()));
        }
        if !table.columns.is_empty() || !table.unique_keys.is_empty() || !table.not_null.is_empty()
        {
            schema.add_table(key, table);
        }
    }
    schema
}

/// [`prover_schema`] plus the facts of `contracts` that the bridge's policy admitted and a schema
/// can state exactly (`not_null`, `unique_keys`, `foreign_keys`), written by
/// [`kumosql_contracts::ProverBridge::apply`]. The report says what was written and what could
/// not be; [`kumosql_contracts::ProverBridge::notes`] turns it into proof text. The pipeline's
/// own facts are unchanged and are not subject to the bridge's policy.
pub fn prover_schema_with_contracts(
    pipeline: &Pipeline,
    contracts: &kumosql_contracts::ProverBridge,
) -> (ProverSchema, kumosql_contracts::ApplyReport) {
    let mut schema = prover_schema(pipeline);
    let report = contracts.apply(&mut schema);
    (schema, report)
}

/// One prover call: columns compared by position, no counterexample search.
pub fn prove_pair(
    left: &str,
    right: &str,
    schema: &ProverSchema,
    conditional: bool,
) -> kumosql_prover::EquivalenceResult {
    prove_pair_within(left, right, schema, conditional, None)
}

/// [`prove_pair`] with a time limit for this one call (`None`: no limit). A call cut short is
/// `Unknown` with `timed_out` set.
pub fn prove_pair_within(
    left: &str,
    right: &str,
    schema: &ProverSchema,
    conditional: bool,
    timeout: Option<Duration>,
) -> kumosql_prover::EquivalenceResult {
    let options = ProveOptions {
        compare_names: false,
        schema: Some(schema.clone()),
        counterexamples: false,
        conditional,
        timeout,
        ..ProveOptions::default()
    };
    prove_equivalent(left, right, &options)
}

fn resolver(pipeline: &Pipeline) -> impl Fn(&str) -> Option<String> + '_ {
    move |name: &str| pipeline.resolve(name)
}

/// `query` with every read of a rewritten table pointed at its representative; the rules used.
fn rewrite_reads(
    pipeline: &Pipeline,
    query: &mut Query,
    rules: &[Equivalence],
) -> Vec<Equivalence> {
    if rules.is_empty() {
        return Vec::new();
    }
    let mut used = Vec::new();
    let resolve = resolver(pipeline);
    let resolve_any = |name: &str| resolve(name).or_else(|| Some(name.to_lowercase()));
    let mut swap = |_: &ObjectName, alias: Option<&Ident>, key: &str| {
        let lower = key.to_lowercase();
        match rules.iter().find(|r| r.member == lower) {
            Some(rule) => {
                if !used.contains(rule) {
                    used.push(rule.clone());
                }
                let target = pipeline
                    .models
                    .keys()
                    .chain(pipeline.sources.keys())
                    .find(|k| k.to_lowercase() == rule.representative)
                    .cloned()
                    .unwrap_or_else(|| rule.representative.clone());
                Ok(Some(table_for(
                    &target,
                    &crate::sqltools::alias_of(alias, key),
                )))
            }
            None => Ok(None),
        }
    };
    let _ = replace_in_query(query, &resolve_any, &mut swap);
    used
}

fn reads_of(pipeline: &Pipeline, query: &Query) -> BTreeSet<String> {
    crate::sqltools::physical_reads(query)
        .iter()
        .map(|r| pipeline.resolve(r).unwrap_or_else(|| r.to_lowercase()))
        .collect()
}

/// Prove two models of `pipeline` return the same rows (columns compared by position).
pub fn prove_models(
    pipeline: &Pipeline,
    first: &str,
    second: &str,
    options: &ProveModelsOptions,
) -> Result<PipelineResult, String> {
    let a = resolve_model(pipeline, first)?;
    let b = resolve_model(pipeline, second)?;
    if a == b {
        let mut same = PipelineResult::unknown("the same table");
        same.status = "equivalent".into();
        same.method = "same".into();
        return Ok(same);
    }
    for key in [&a, &b] {
        if opaque(&pipeline.models[key]) {
            return Ok(PipelineResult::unknown(format!(
                "{key} could not be read as a plain query"
            )));
        }
    }
    if !options.edited_copy {
        for key in [&a, &b] {
            let why = stored_rows_differ(&pipeline.models[key]);
            if !why.is_empty() {
                return Ok(PipelineResult::unknown(format!("{key} {why}")));
            }
        }
    }
    let mut schema = options
        .schema
        .clone()
        .unwrap_or_else(|| prover_schema(pipeline));
    // Only facts the bridge's policy admitted, and only those a schema states exactly.
    let contract_notes = options
        .contracts
        .as_ref()
        .map(|bridge| {
            let applied = bridge.apply(&mut schema);
            bridge.notes(&applied)
        })
        .unwrap_or_default();
    let mut calls = 0usize;
    // whether some prover call was cut short by `options.timeout`
    let mut timed_out = false;
    let prove = |left: &str, right: &str, conditional: bool| {
        prove_pair_within(left, right, &schema, conditional, options.timeout)
    };

    // upstream of both targets, sources first
    let upstream = pipeline.upstream();
    let mut needed: BTreeSet<String> = BTreeSet::new();
    let mut todo = vec![a.clone(), b.clone()];
    while let Some(key) = todo.pop() {
        if !pipeline.models.contains_key(&key) || !needed.insert(key.clone()) {
            continue;
        }
        todo.extend(upstream.get(&key).into_iter().flatten().cloned());
    }
    let order: Vec<String> = pipeline
        .topological_order()
        .iter()
        .filter(|k| needed.contains(*k))
        .cloned()
        .collect();

    let mut lemmas: Vec<Equivalence> = Vec::new();
    let mut used_declared: Vec<Equivalence> = Vec::new();
    let mut processed: Vec<(String, String, BTreeSet<String>, Vec<String>)> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let mut lemma_assumptions: Vec<String> = Vec::new();

    let substituted = |key: &str,
                       lemmas: &[Equivalence],
                       used: &mut Vec<Equivalence>|
     -> Result<(String, BTreeSet<String>), String> {
        let mut query = query_or_error(&pipeline.models[key].sql)?;
        for rule in rewrite_reads(pipeline, &mut query, &options.declared) {
            crate::util::push_unique(used, rule);
        }
        rewrite_reads(pipeline, &mut query, lemmas);
        let reads = reads_of(pipeline, &query);
        Ok((print(&query), reads))
    };

    for key in &order {
        let model = &pipeline.models[key];
        if *key == a || *key == b || opaque(model) || !stored_rows_differ(model).is_empty() {
            continue;
        }
        let Ok((sql, reads)) = substituted(key, &lemmas, &mut used_declared) else {
            continue;
        };
        let Some(parsed) = single_query(&sql) else {
            continue;
        };
        if !run_dependent(&parsed).is_empty() {
            continue; // two runs of it differ, even when another model has the same SQL
        }
        let shortcut = nondeterministic(&parsed).is_empty();
        let Some(names) = parsed.output_names() else {
            continue; // a model with unknown columns stays out of the lemma search
        };
        let names: Vec<String> = names.iter().map(|n| n.to_lowercase()).collect();
        let mut matched_with: Option<String> = None;
        for (other, other_sql, other_reads, other_names) in &processed {
            if *other_reads != reads || calls >= MAX_SOLVER_CALLS || *other_names != names {
                continue;
            }
            let mut matched = shortcut && sql == *other_sql;
            if !matched {
                calls += 1;
                let proof = prove(&sql, other_sql, false);
                timed_out |= proof.timed_out;
                matched = proof.status == EquivalenceStatus::Proven;
                if matched {
                    lemma_assumptions.extend(proof.assumptions);
                }
            }
            if matched {
                matched_with = Some(other.clone());
                break;
            }
        }
        match matched_with {
            Some(other) => {
                lemmas.push(Equivalence::new(&other, key));
                notes.push(format!("{key} ≡ {other}"));
            }
            None => processed.push((key.clone(), sql, reads, names)),
        }
    }

    let (left_sql, _) =
        substituted(&a, &lemmas, &mut used_declared).map_err(|e| format!("parse error: {e}"))?;
    let (right_sql, _) = match substituted(&b, &lemmas, &mut used_declared) {
        Ok(x) => x,
        Err(e) => return Ok(PipelineResult::unknown(format!("parse error: {e}"))),
    };

    let finish = |method: &str,
                  result: &kumosql_prover::EquivalenceResult,
                  used: &[Equivalence],
                  extra_lemmas: &[String]| {
        let mut extra: Vec<String> = schema.notes();
        if method == "layers" {
            extra.extend(extra_lemmas.iter().cloned());
        }
        if !used.is_empty() {
            extra.push(format!(
                "declared equivalences hold in the data: {}",
                used.iter()
                    .map(Equivalence::label)
                    .collect::<Vec<_>>()
                    .join("; ")
            ));
        }
        extra.extend(contract_notes.assumptions.iter().cloned());
        extra.extend(result.assumptions.iter().cloned());
        PipelineResult {
            status: "equivalent".into(),
            reason: result.reason.clone(),
            method: method.into(),
            lemmas: notes.clone(),
            equivalences: used.iter().map(Equivalence::label).collect(),
            assumptions: crate::util::dedup_keep_order(extra),
            bounded: None,
            conditions: Vec::new(),
            timed_out: false,
            excluded_contracts: contract_notes.exclusions.clone(),
        }
    };

    let layered = prove(&left_sql, &right_sql, false);
    timed_out |= layered.timed_out;
    if layered.status == EquivalenceStatus::Proven {
        return Ok(finish(
            "layers",
            &layered,
            &used_declared,
            &lemma_assumptions,
        ));
    }
    let flat_a = inlined(pipeline, &a, &options.declared);
    let flat_b = inlined(pipeline, &b, &options.declared);
    let mut direct_reason = None;
    if let (Some((fa, ua)), Some((fb, ub))) = (&flat_a, &flat_b) {
        let direct = prove(fa, fb, false);
        timed_out |= direct.timed_out;
        if direct.status == EquivalenceStatus::Proven {
            let used: Vec<Equivalence> =
                crate::util::dedup_keep_order(ua.iter().chain(ub).cloned());
            return Ok(finish("inlined", &direct, &used, &[]));
        }
        direct_reason = Some(direct.reason);
    }
    if options.conditional {
        let mut pairs: Vec<(&str, String, String)> =
            vec![("layers", left_sql.clone(), right_sql.clone())];
        if let (Some((fa, _)), Some((fb, _))) = (&flat_a, &flat_b) {
            pairs.push(("inlined", fa.clone(), fb.clone()));
        }
        for (method, left, right) in pairs {
            let attempt = prove(&left, &right, true);
            timed_out |= attempt.timed_out;
            if attempt.status == EquivalenceStatus::Unknown && !attempt.conditions.is_empty() {
                let mut extra = schema.notes();
                extra.extend(contract_notes.assumptions.iter().cloned());
                extra.extend(attempt.assumptions.iter().cloned());
                return Ok(PipelineResult {
                    status: "conditional".into(),
                    reason: attempt.reason.clone(),
                    method: method.into(),
                    lemmas: notes.clone(),
                    equivalences: if method == "layers" {
                        used_declared.iter().map(Equivalence::label).collect()
                    } else {
                        Vec::new()
                    },
                    assumptions: crate::util::dedup_keep_order(extra),
                    bounded: None,
                    conditions: attempt
                        .conditions
                        .iter()
                        .map(|c| serde_json::to_value(c).unwrap_or(Value::Null))
                        .collect(),
                    timed_out,
                    excluded_contracts: contract_notes.exclusions.clone(),
                });
            }
        }
    }
    let mut reason = direct_reason.unwrap_or(layered.reason);
    if timed_out && !kumosql_prover::deadline::is_timeout_reason(&reason) {
        // the reason is from a call that finished; say that another one did not
        let limit = options.timeout.map(|t| t.as_millis()).unwrap_or_default();
        reason = format!(
            "{reason}; another proof attempt {}the {limit} ms time limit was reached",
            kumosql_prover::deadline::TIMED_OUT_PREFIX
        );
    }
    let mut outcome = PipelineResult::unknown(reason);
    outcome.timed_out = timed_out;
    outcome.excluded_contracts = contract_notes.exclusions.clone();
    outcome.lemmas = notes;
    if let Some(check) = &options.bounded_check {
        let (left, right) = match (&flat_a, &flat_b) {
            (Some((fa, _)), Some((fb, _))) => (fa.clone(), fb.clone()),
            _ => (left_sql, right_sql),
        };
        outcome.bounded = check(&left, &right);
    }
    Ok(outcome)
}

/// `(sql, declarations used)` with every upstream model inlined as a derived table, or `None`.
pub fn inlined(
    pipeline: &Pipeline,
    key: &str,
    declared: &[Equivalence],
) -> Option<(String, Vec<Equivalence>)> {
    let mut used = Vec::new();
    let query = expand(pipeline, key, &[], declared, &mut used)?;
    let sql = print(&query);
    (sql.len() <= MAX_INLINE_CHARS).then_some((sql, used))
}

fn expand(
    pipeline: &Pipeline,
    key: &str,
    trail: &[String],
    declared: &[Equivalence],
    used: &mut Vec<Equivalence>,
) -> Option<Query> {
    let model = pipeline.models.get(key)?;
    if opaque(model) || trail.iter().any(|t| t == key) {
        return None;
    }
    let mut query = single_query(&model.sql)?;
    if !trail.is_empty()
        && (!stored_rows_differ(model).is_empty() || !run_dependent(&query).is_empty())
    {
        return None; // its stored rows are not what a fresh run of its query returns
    }
    let ctes = cte_names(&query);
    let mut deeper = trail.to_vec();
    deeper.push(key.to_string());
    let resolve = |name: &str| -> Option<String> {
        let found = pipeline.resolve(name)?;
        pipeline.models.contains_key(&found).then_some(found)
    };
    let mut failed = false;
    let mut swap = |_: &ObjectName, alias: Option<&Ident>, found: &str| {
        let Some(body) = expand(pipeline, found, &deeper, declared, used) else {
            failed = true;
            return Err(ReplaceError::Parse("cannot inline".into()));
        };
        if !ctes.is_disjoint(&bare_reads(&body)) {
            failed = true;
            return Err(ReplaceError::Captured(found.to_string()));
        }
        Ok(Some(TableFactor::Derived {
            subquery: Box::new(body),
            alias: Some(Ident::new(crate::sqltools::alias_of(alias, found))),
            sample: None,
        }))
    };
    if replace_in_query(&mut query, &resolve, &mut swap).is_err() || failed {
        return None;
    }
    if print(&query).len() > MAX_INLINE_CHARS {
        return None;
    }
    for rule in rewrite_reads(pipeline, &mut query, declared) {
        crate::util::push_unique(used, rule);
    }
    Some(query)
}

/// Prove two pasted queries return the same rows, with the pipeline's declared facts.
pub fn prove_queries(
    left: &str,
    right: &str,
    schema: Option<&ProverSchema>,
) -> Result<Value, String> {
    if left.trim().is_empty() || right.trim().is_empty() {
        return Err("paste both queries".into());
    }
    let options = ProveOptions {
        schema: schema.cloned(),
        ..ProveOptions::default()
    };
    let result = prove_equivalent(left, right, &options);
    let status = match result.status {
        EquivalenceStatus::Proven => "proven_equivalent",
        EquivalenceStatus::NotEquivalent => "not_equivalent",
        EquivalenceStatus::Unknown if !result.conditions.is_empty() => "proven_conditionally",
        EquivalenceStatus::Unknown => "unknown",
    };
    let mut data =
        json!({"status": status, "reason": result.reason, "assumptions": result.assumptions});
    if status == "proven_conditionally" {
        data["conditions"] = serde_json::to_value(&result.conditions).unwrap_or(Value::Null);
    }
    if let Some(example) = &result.counterexample {
        data["counterexample"] = serde_json::to_value(example).unwrap_or(Value::Null);
    }
    Ok(data)
}

/// Prove two models in a plain `(name, sql)` pipeline equivalent, layer by layer, with an
/// optional [`kumosql_pipeline::SourceSchema`].
pub fn prove_sql_models(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    source_schema: Option<kumosql_pipeline::SourceSchema>,
    first: &str,
    second: &str,
    options: &ProveModelsOptions,
) -> Result<PipelineResult, String> {
    let pipeline = Pipeline::from_queries(models, source_schema);
    prove_models(&pipeline, first, second, options)
}

/// The models of a pipeline by key (for building copies).
pub fn model_map(pipeline: &Pipeline) -> BTreeMap<String, Model> {
    pipeline.models.clone()
}

// ------------------------------------------------------------------ saved equivalences and the crosswalk

/// The saved `equal` declarations (in the data folder `dir`, as
/// [`kumosql_analysis::equivalences`] keeps them) that a layer proof can assume, and why each
/// other one is left out.
///
/// A [`Equivalence`] says two tables hold the same rows under the same column names, so only a
/// whole-table declaration whose listed pairs keep their names (or that lists none) becomes one:
/// its `left` is the representative, and reads of `right` are rewritten to it. A declaration of
/// renamed or of only some columns needs a column-level rewrite this prover does not do, so it is
/// left out (the proof may stay unknown, never wrong). `differs` and `missing` records are never
/// read: [`kumosql_analysis::equivalences::load`] returns `equal` entries only.
pub fn saved_declarations(dir: &std::path::Path) -> (Vec<Equivalence>, Vec<String>) {
    let mut usable = Vec::new();
    let mut skipped = Vec::new();
    for item in kumosql_analysis::equivalences::load(dir) {
        let (Some(left), Some(right)) = (&item.left, &item.right) else {
            continue;
        };
        let same_names = item.columns.iter().all(|(a, b)| a == b);
        if item.whole && same_names {
            usable.push(Equivalence::new(left, right));
        } else {
            skipped.push(format!(
                "{} is not assumed by layer proofs: only a whole-table declaration with unchanged column names is",
                item.label()
            ));
        }
    }
    (usable, skipped)
}

/// `equivalence list`: the saved entries as JSON, each with its `label`; with `table` or `column`
/// the matching entries as [`kumosql_analysis::equivalences::lookup`] lists them.
pub fn equivalence_list(
    dir: &std::path::Path,
    status: Option<&str>,
    table: Option<&str>,
    column: Option<&str>,
) -> Result<Value, String> {
    use kumosql_analysis::equivalences as saved;
    if table.is_some() || column.is_some() {
        return saved::lookup_saved(dir, table, column, status)
            .map(Value::Array)
            .map_err(|e| e.to_string());
    }
    if let Some(s) = status {
        saved::status(&json!(s)).map_err(|e| e.to_string())?;
    }
    Ok(Value::Array(
        saved::load_all(dir)
            .iter()
            .filter(|e| status.is_none_or(|s| e.status.eq_ignore_ascii_case(s)))
            .map(|e| {
                let mut v = e.to_json();
                v["label"] = json!(e.label());
                v
            })
            .collect(),
    ))
}

/// `equivalence add LEFT RIGHT [LEFTCOL=RIGHTCOL ...]`: save one entry. `-` names no table (with
/// `status` `missing`), and `LEFTCOL=` or `=RIGHTCOL` a column with no counterpart.
#[allow(clippy::too_many_arguments)]
pub fn equivalence_add(
    dir: &std::path::Path,
    left: &str,
    right: &str,
    columns: &[String],
    whole: bool,
    status: &str,
    explanation: Option<&str>,
    evidence: Option<&str>,
    verified_at: Option<&str>,
) -> Result<kumosql_analysis::equivalences::Equivalence, String> {
    let mut pairs = Vec::new();
    for pair in columns {
        let (a, b) = pair
            .split_once('=')
            .ok_or("write column pairs as LEFTCOL=RIGHTCOL")?;
        pairs.push(json!([a.trim(), b.trim()]));
    }
    let item = json!({
        "left": left, "right": right, "columns": pairs, "whole": whole, "status": status,
        "explanation": explanation, "evidence": evidence, "verified_at": verified_at,
    });
    kumosql_analysis::equivalences::add(dir, &item).map_err(|e| e.to_string())
}

/// `equivalence remove RIGHT [--left LEFT] [--status S]`: without `status`, every status.
pub fn equivalence_remove(
    dir: &std::path::Path,
    right: &str,
    left: Option<&str>,
    status: Option<&str>,
) -> Result<bool, String> {
    kumosql_analysis::equivalences::remove(dir, right, left, status).map_err(|e| e.to_string())
}

/// `equivalence suggest --left SPEC --right SPEC`: ranked crosswalk candidates between two sets
/// of tables of `pipeline`, with how each spec was matched (`selection`). Reads only: nothing is
/// saved, and the saved entries of `dir` only inform the meanings and `already_declared`.
pub fn equivalence_suggest(
    pipeline: &Pipeline,
    left_specs: &[String],
    right_specs: &[String],
    dir: &std::path::Path,
    top: Option<usize>,
    min_score: f64,
) -> Result<Value, String> {
    use kumosql_analysis::crosswalk;
    let (lefts, left_how) = crosswalk::select_tables(pipeline, left_specs)?;
    let (rights, right_how) = crosswalk::select_tables(pipeline, right_specs)?;
    let options = crosswalk::SuggestOptions {
        top,
        min_score,
        ..crosswalk::SuggestOptions::saved(dir)
    };
    let mut result = crosswalk::suggest_crosswalk(pipeline, &lefts, &rights, &options)?;
    result["selection"] = json!({"left": left_how, "right": right_how});
    Ok(result)
}
