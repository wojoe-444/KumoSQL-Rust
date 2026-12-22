//! Re-prove the kept outputs of any edited state of a project against its base.
//!
//! [`verify_states`] takes two states of a Dataform project (the base, and the head: a reduction
//! patch with a hunk removed, a hand-edited copy, another branch) and the outputs to keep. It
//! reloads both in memory, and with the same machinery the reduction uses to re-prove its own
//! patch it proves every kept output of the head equal to the base: the same columns in the same
//! order and the same rows. A model the head edited is proved against its previous version with
//! every model both sides agree on left as an opaque table (composition, see
//! [`crate::table_minimizer::Provenance`]); a model that is the same text over equal inputs joins by
//! congruence.
//!
//! The answer is one verdict per kept output: `proven`, `proven_with_assumptions` (the proof
//! rests on something the report names), `unchanged`, `unknown` (nothing is claimed; the reason
//! says what was missing or why the proof failed), or `missing` (the head has no such action).
//! Nothing here reads the file system or writes; the caller supplies the files.

use super::*;
use kumosql_pipeline::Model;

/// Why one output got the verdict it did.
#[derive(Debug, Clone, PartialEq)]
pub struct OutputVerdict {
    pub model: String,
    /// `kept` (a requested output), `checked` (a surviving table with assertions) or
    /// `read_as_written` (a table an action kept as written reads; listed only when it fails) or
    /// `retained_assertion` (an assertion that guards a kept input; listed only when the head lacks it).
    pub role: &'static str,
    /// `proven`, `proven_with_assumptions`, `unchanged`, `unknown` or `missing`.
    pub label: &'static str,
    pub reason: String,
    pub assumptions: Vec<String>,
    /// `direct` or `composed`, for a proved output.
    pub proof: Option<String>,
    pub chain: Vec<Value>,
    /// For a proved output: what produced the proof and the fingerprints of the base and head
    /// SQL it relates (see [`kumosql_prover::output_record`]).
    pub record: Option<Value>,
    /// See [`crate::table_minimizer::ProtectedProof::tie_check_sql`].
    pub tie_check_sql: Vec<String>,
}

impl OutputVerdict {
    pub fn to_json(&self) -> Value {
        let mut out = json!({"model": self.model, "role": self.role, "label": self.label,
                             "reason": self.reason, "assumptions": self.assumptions});
        if let Some(proof) = &self.proof {
            out["proof"] = json!(proof);
            out["chain"] = json!(self.chain);
        }
        if let Some(record) = &self.record {
            out["record"] = record.clone();
        }
        if !self.tie_check_sql.is_empty() {
            out["tie_check_sql"] = json!(self.tie_check_sql);
        }
        out
    }

    pub(super) fn holds(&self) -> bool {
        matches!(
            self.label,
            "proven" | "proven_with_assumptions" | "unchanged"
        )
    }

    fn of(model: &str, role: &'static str, proof: &crate::table_minimizer::ProtectedProof) -> Self {
        let label = if proof.status == "missing" {
            "missing"
        } else if !proof.holds() {
            "unknown"
        } else if proof.status == "unchanged" {
            "unchanged"
        } else if proof.assumptions.is_empty() {
            "proven"
        } else {
            "proven_with_assumptions"
        };
        let json = proof.to_json();
        OutputVerdict {
            model: model.to_string(),
            role,
            label,
            reason: proof.reason.clone(),
            assumptions: proof.assumptions.clone(),
            proof: json["proof"].as_str().map(str::to_string),
            chain: json["chain"].as_array().cloned().unwrap_or_default(),
            record: json.get("record").cloned(),
            tie_check_sql: proof.tie_check_sql.clone(),
        }
    }

    fn plain(model: &str, role: &'static str, label: &'static str, reason: &str) -> Self {
        OutputVerdict {
            model: model.to_string(),
            role,
            label,
            reason: reason.to_string(),
            assumptions: Vec::new(),
            proof: None,
            chain: Vec::new(),
            record: None,
            tie_check_sql: Vec::new(),
        }
    }
}

/// A dependency cycle that no kept output reads. There is no output of it to prove and the
/// prover does not read cycles, so it is left out of the proofs and reported here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedCycle {
    /// The actions on the cycle, as project keys.
    pub models: Vec<String>,
    /// `unchanged`, `removed` (the head has none of these actions) or `unknown` (the head changes
    /// what the cycle runs or reads, which nothing proves: the run is not verified).
    pub status: &'static str,
    /// The actions on the cycle, or upstream of it, that differ between the two states.
    pub changed: Vec<String>,
    pub reason: String,
}

impl SkippedCycle {
    pub fn to_json(&self) -> Value {
        json!({"models": self.models, "status": self.status, "changed": self.changed,
               "reason": self.reason})
    }
}

/// The result of proving a head state against a base state.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Verification {
    /// The kept outputs, as project keys (what `auto` and a keep file expanded to).
    pub keep: Vec<String>,
    /// One verdict per kept output, then per checked table and per table read as written.
    pub outputs: Vec<OutputVerdict>,
    /// What turns the base into the head.
    pub files: Vec<FileChange>,
    /// Why nothing could be proved, when the head does not load.
    pub diagnostics: Vec<String>,
    pub actions_base: usize,
    pub actions_head: usize,
    pub timed_out: bool,
    /// Each declared key and NOT NULL column the proofs may rest on, as for
    /// [`ProjectReduction::fact_dependencies`].
    pub fact_dependencies: Vec<Value>,
    /// What the proofs were allowed to rest on, as for [`ProjectReduction::fact_admission`].
    pub fact_admission: Value,
    /// Why declared facts were left out of the proofs.
    pub notes: Vec<String>,
    /// With stand-in contracts ([`ReduceOptions::stand_ins`]) the head was proved against: the
    /// rewrites of the base those proofs rest on (see [`ProjectReduction::stand_in_rewrites`]).
    pub stand_in_rewrites: Vec<Value>,
    /// The stand-in rewrites of the base refused or left unverified, with the check SQL.
    pub stand_in_checks: Vec<Value>,
    /// Dependency cycles no kept output reads (see [`SkippedCycle`]).
    pub skipped_cycles: Vec<SkippedCycle>,
    /// The tables of the usage exports ([`super::keep_set::KeepPolicy::usage`]) that are no action
    /// of the base: nothing is kept or proved for their readers.
    pub usage_unmatched: Vec<String>,
}

impl Verification {
    /// The weakest verdict: `proven`, `proven_with_assumptions` or `unknown`.
    pub fn verdict(&self) -> &'static str {
        if !self.diagnostics.is_empty()
            || self.outputs.is_empty()
            || self.outputs.iter().any(|o| !o.holds())
            || self.skipped_cycles.iter().any(|c| c.status == "unknown")
        {
            return "unknown";
        }
        if self
            .outputs
            .iter()
            .any(|o| o.label == "proven_with_assumptions")
        {
            "proven_with_assumptions"
        } else {
            "proven"
        }
    }

    /// Whether every output holds (the verdict is not `unknown`).
    pub fn verified(&self) -> bool {
        self.verdict() != "unknown"
    }

    /// Every assumption of a proof, then one line per assertion a proof rested on by assuming
    /// it passes.
    pub fn assumptions(&self) -> Vec<String> {
        crate::util::dedup_keep_order(
            self.outputs
                .iter()
                .flat_map(|o| o.assumptions.clone())
                .chain(assumed_assertions(&self.fact_dependencies)),
        )
    }

    /// `unconditional`, `scoped` (only inputs on which the queries succeed), `conditional` (a
    /// proof rests on a declared fact or an assumed assertion) or `unresolved` (the verdict is
    /// `unknown`).
    pub fn proof_outcome(&self) -> &'static str {
        if !self.verified() {
            return "unresolved";
        }
        let assumptions = self.assumptions();
        let rests_on_fact = self.fact_dependencies.iter().any(|f| {
            f["stripped"] != json!(true)
                && f["used_by_proofs"]
                    .as_array()
                    .is_some_and(|users| !users.is_empty())
        });
        if rests_on_fact {
            "conditional"
        } else if self.fact_admission["accept_error_scope"] == json!(true)
            && assumptions
                .iter()
                .any(|a| a == kumosql_prover::canonical::ERRORS_ASSUMPTION)
        {
            "scoped"
        } else {
            "unconditional"
        }
    }

    /// The patch that turns the base into the head, as one unified diff.
    pub fn patch(&self) -> String {
        self.files.iter().map(FileChange::diff).collect()
    }
}

/// The additions, modifications and deletions that turn `base` into `head`.
pub fn file_changes(
    base: &BTreeMap<String, String>,
    head: &BTreeMap<String, String>,
) -> Vec<FileChange> {
    let mut out = Vec::new();
    for (path, before) in base {
        match head.get(path) {
            None => out.push(FileChange {
                path: path.clone(),
                action: "delete".into(),
                before: before.clone(),
                after: String::new(),
            }),
            Some(after) if after != before => out.push(FileChange {
                path: path.clone(),
                action: "modify".into(),
                before: before.clone(),
                after: after.clone(),
            }),
            Some(_) => {}
        }
    }
    for (path, after) in head {
        if !base.contains_key(path) {
            out.push(FileChange {
                path: path.clone(),
                action: "add".into(),
                before: String::new(),
                after: after.clone(),
            });
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// Prove every kept output of `head` equal to `base`. `keep` and `options` are those of
/// [`reduce_files`]; only the keep rules, the assertion mode, the source columns, the admission
/// policy, the time limit, the proof cache and the two compiled graphs matter here.
///
/// The base's graph alone adds to what its files say it reads. With the head's graph
/// ([`ReduceOptions::head_compiled_graph`]), each side given a graph is compared as the graph
/// compiles it, so what its files leave unevaluated is known; a side without one keeps it unknown.
/// Stand-in contracts are not applied then.
pub fn verify_states(
    base: BTreeMap<String, String>,
    head: BTreeMap<String, String>,
    keep: &[String],
    options: &ReduceOptions,
) -> Result<Verification, ReductionError> {
    let project = match (&options.compiled_graph, &options.head_compiled_graph) {
        (Some(graph), Some(_)) => load_compiled(base, graph, options)?,
        _ => load_project_as(base, None, options)?,
    };
    verify_against(&project, head, keep, options, Head::Supplied)
}

/// A state whose actions are those its compiled graph lists, with the SQL the graph gives them,
/// and whatever only the files define.
fn load_compiled(
    files: BTreeMap<String, String>,
    graph: &Value,
    options: &ReduceOptions,
) -> Result<Project, ReductionError> {
    let pipeline = kumosql_pipeline::loader::load_from_files_with(
        &files,
        &kumosql_pipeline::LoadOptions {
            compiled_graph: Some(graph.clone()),
            generated_marker: options.generated_marker.clone(),
            generated_header_lines: options.generated_header_lines,
            ..Default::default()
        },
    )
    .map_err(|e| ReductionError(e.to_string()))?;
    load_project(files, Some(pipeline))
}

/// [`verify_states`] on a loaded base. With stand-in contracts, an output that does not hold
/// against the base is proved again against the base with every admitted stand-in rewrite applied
/// (see [`ReduceOptions::stand_ins`]); a verdict that holds there rests on the contracts its
/// output reads through, listed as `data` assumptions. Without data admission nothing is
/// rewritten and the refusals come back with their check SQL.
pub(super) fn verify_loaded(
    project: &Project,
    head: BTreeMap<String, String>,
    keep: &[String],
    options: &ReduceOptions,
) -> Result<Verification, ReductionError> {
    verify_against(project, head, keep, options, Head::OwnPatch)
}

/// Where the head comes from: a patch this crate wrote to the base's own `.sqlx` files, or a
/// state the caller supplies.
#[derive(Clone, Copy, PartialEq)]
enum Head {
    OwnPatch,
    Supplied,
}

/// The head's compiled graph, which only a head the caller supplies can have.
fn head_graph(options: &ReduceOptions, from: Head) -> Option<&Value> {
    (from == Head::Supplied)
        .then_some(options.head_compiled_graph.as_ref())
        .flatten()
}

/// Whether the two sides' compiled graphs, when both are given, are the same. Different ones are a
/// change even between identical files.
fn same_graphs(options: &ReduceOptions, from: Head) -> bool {
    match (&options.compiled_graph, head_graph(options, from)) {
        (Some(base), Some(head)) => base == head,
        _ => true,
    }
}

fn verify_against(
    project: &Project,
    head: BTreeMap<String, String>,
    keep: &[String],
    options: &ReduceOptions,
    from: Head,
) -> Result<Verification, ReductionError> {
    let _budget = options.deadline_scope();
    // against the given base, also for the verdicts proved against its stand-in rewrite
    let identical = same_graphs(options, from) && file_changes(&project.files, &head).is_empty();
    let mut direct = verify_base(project, head.clone(), keep, options, from, identical)?;
    if options.stand_ins.is_empty() {
        return Ok(direct);
    }
    if head_graph(options, from).is_some() {
        direct
            .notes
            .push("stand-in contracts are not applied when the head has a compiled graph".into());
        return Ok(direct);
    }
    let pass = stand_in::run(project, &options.stand_ins, options);
    direct.stand_in_checks = pass.checks.clone();
    if !pass.changed() || direct.verified() {
        return Ok(direct);
    }
    let Ok(rewritten) = stand_in::load_rewritten(&pass, options) else {
        return Ok(direct);
    };
    let mut alt = verify_base(&rewritten, head, keep, options, from, identical)?;
    let by_model = stand_in::assumptions_by_model(project, &pass);
    for verdict in &mut alt.outputs {
        let Some(extra) = by_model.get(&verdict.model) else {
            continue;
        };
        if !verdict.holds() {
            continue;
        }
        for a in extra {
            if !verdict.assumptions.contains(a) {
                verdict.assumptions.push(a.clone());
            }
        }
        if verdict.label == "unchanged" {
            verdict.reason =
                "the same as the base with its stand-in reads rewritten onto the canonical table"
                    .into();
        }
        verdict.label = "proven_with_assumptions";
    }
    let rewrites = pass.rewrites_json();
    // a cycle is compared with the base as the caller gave it, not the rewritten one
    alt.skipped_cycles = direct.skipped_cycles.clone();
    if alt.verified() {
        alt.files = direct.files;
        alt.actions_base = direct.actions_base;
        alt.stand_in_rewrites = rewrites;
        alt.stand_in_checks = pass.checks;
        return Ok(alt);
    }
    // per output: what holds against the base, else what holds against the rewritten base
    let mut used = false;
    for verdict in &mut direct.outputs {
        if verdict.holds() {
            continue;
        }
        if let Some(better) = alt
            .outputs
            .iter()
            .find(|o| o.model == verdict.model && o.role == verdict.role && o.holds())
        {
            *verdict = better.clone();
            used = true;
        }
    }
    if used {
        direct.stand_in_rewrites = rewrites;
    }
    Ok(direct)
}

fn verify_base(
    project: &Project,
    head: BTreeMap<String, String>,
    keep: &[String],
    options: &ReduceOptions,
    from: Head,
    identical: bool,
) -> Result<Verification, ReductionError> {
    let files = file_changes(&project.files, &head);
    let head_graph = head_graph(options, from);
    let unchanged_project =
        !project.files.is_empty() && files.is_empty() && same_graphs(options, from);
    let loaded = if unchanged_project {
        None
    } else {
        Some(match head_graph {
            Some(graph) => load_compiled(head, graph, options),
            None => load_project(head, None),
        })
    };
    // a fact is assumed only when an assertion that states it also runs in the head
    let head_assertions = if unchanged_project {
        assertions::enabled_suppliers(&project.pipeline)
    } else {
        match loaded.as_ref().expect("loaded") {
            Ok(p) => assertions::enabled_suppliers(&p.pipeline),
            Err(_) => BTreeSet::new(),
        }
    };
    // Every table with inline assertions the head may have removed is a candidate: whether its
    // checks went is checked against the head below, whatever the run that made the head allowed.
    let planning = ReduceOptions {
        migrate_assertions: true,
        rewrite: true,
        resume: None,
        ..options.clone()
    };
    let plan = plan_in(project, keep, &planning, Some(&head_assertions))?;
    let mut out = Verification {
        keep: plan.kept.clone(),
        files,
        actions_base: project.pipeline.models.len(),
        fact_admission: fact_admission_json(&plan),
        usage_unmatched: plan.derived.unmatched.clone(),
        notes: plan
            .stripped_facts
            .iter()
            .map(|(fact, why)| why.note(fact))
            .collect(),
        ..Verification::default()
    };
    let fail_all = |out: &mut Verification, why: String| {
        out.outputs = plan
            .kept
            .iter()
            .map(|k| OutputVerdict::plain(k, "kept", "unknown", &why))
            .collect();
        out.diagnostics.push(why);
    };
    let owned_reloaded;
    let reloaded: &Project = if unchanged_project {
        project
    } else {
        match loaded.expect("loaded") {
            Ok(p) => {
                owned_reloaded = p;
                &owned_reloaded
            }
            Err(error) => {
                fail_all(&mut out, format!("the head project does not load: {error}"));
                return Ok(out);
            }
        }
    };
    out.actions_head = reloaded.pipeline.models.len();
    if !unchanged_project {
        let before_codes: BTreeSet<(String, String)> = project
            .pipeline
            .diagnostics
            .iter()
            .map(|d| (d.code.clone(), d.model.clone()))
            .collect();
        if let Some(d) = reloaded.pipeline.diagnostics.iter().find(|d| {
            !before_codes.contains(&(d.code.clone(), d.model.clone()))
                && d.code != "duplicate_model"
                && d.code != "compiled_graph_read"
        }) {
            fail_all(
                &mut out,
                format!(
                    "the head project has new load problems: {} in {}",
                    d.code, d.model
                ),
            );
            return Ok(out);
        }
    }
    // a compiled graph gives the base more than its files say: compare file with file
    let base_files =
        (!unchanged_project && head_graph.is_none() && !project.pipeline.compiled_keys.is_empty())
            .then(|| load_project(project.files.clone(), None).ok())
            .flatten();
    let base_view = base_files.as_ref().unwrap_or(project);
    out.skipped_cycles = skipped_cycles(project, base_view, reloaded, &plan.needed);
    if unchanged_project && unchanged_fast_path(project, &plan, &mut out) {
        let proof_notes: BTreeMap<String, Vec<String>> = out
            .outputs
            .iter()
            .filter(|o| o.holds())
            .map(|o| (o.model.clone(), o.assumptions.clone()))
            .collect();
        out.fact_dependencies = fact_dependencies(project, &plan, &proof_notes);
        withdraw_unread(project, reloaded, identical, from, &mut out);
        return Ok(out);
    }
    let skipped: BTreeSet<&String> = out.skipped_cycles.iter().flat_map(|c| &c.models).collect();
    let after: Vec<(String, String)> = reloaded
        .pipeline
        .models
        .keys()
        .filter(|k| !skipped.contains(k))
        .map(|k| (k.clone(), reloaded.sql[k].clone()))
        .collect();
    let after_keys: BTreeSet<String> = reloaded.pipeline.models.keys().cloned().collect();
    let protected: Vec<String> = plan
        .protected
        .iter()
        .filter(|p| after_keys.contains(*p))
        .cloned()
        .collect();
    let mut minimize = plan.check_options(&after_keys, options.timeout);
    // the kept outputs of a head are read under the default cap, whatever cap the search had
    minimize.max_sql_bytes = None;
    // An action kept as written that the head changed or removed cannot be proved, and neither can
    // what reads it. Every other output still gets its own verdict, so the prover is given the
    // base's text for the kept actions and the outputs that read a changed one are failed below.
    let tables: BTreeMap<&String, &String> = plan.tables.iter().map(|(k, v)| (k, v)).collect();
    let after_map: BTreeMap<&String, &String> = after.iter().map(|(k, v)| (k, v)).collect();
    let mut stale: BTreeMap<&String, String> = plan
        .fixed
        .keys()
        .filter(|k| !same_sql_opt(after_map.get(k).copied(), tables.get(k).copied()))
        .map(|k| {
            let kept = plan.fixed_why.get(k).map_or("", String::as_str);
            let why = format!("{k} is kept as written ({kept}) but the head changed or removed it");
            (k, why)
        })
        .collect();
    // nor can one whose query reads the same but that a run now executes differently
    for key in &plan.needed {
        let pair = (
            base_view.pipeline.models.get(key),
            reloaded.pipeline.models.get(key),
        );
        if let (Some(a), Some(b)) = pair {
            if !same_execution(a, b) {
                stale.entry(key).or_insert_with(|| {
                    format!(
                        "the head changes how {key} runs (kind, disabled, pre or post operations, \
                         or what an incremental run executes), which is not proved"
                    )
                });
            }
        }
    }
    let candidate: Vec<(String, String)> = after
        .iter()
        .filter(|(k, _)| !plan.fixed.contains_key(k))
        .cloned()
        .chain(
            plan.tables
                .iter()
                .filter(|(k, _)| plan.fixed.contains_key(k))
                .cloned(),
        )
        .collect();
    let verdicts = match verify_tables(&plan.tables, &candidate, &protected, &minimize) {
        Ok(v) => v,
        Err(error) => {
            fail_all(
                &mut out,
                format!("the head project could not be checked: {error}"),
            );
            return Ok(out);
        }
    };
    out.timed_out = verdicts
        .values()
        .any(|v| kumosql_prover::deadline::is_timeout_reason(&v.reason));
    for name in &plan.kept {
        let verdict = if !after_keys.contains(name) {
            OutputVerdict::plain(
                name,
                "kept",
                "missing",
                "the head project has no such action",
            )
        } else {
            let own = match verdicts.get(name) {
                Some(proof) => Some(OutputVerdict::of(name, "kept", proof)),
                None if plan.fixed.contains_key(name)
                    && same_sql_opt(after_map.get(name).copied(), tables.get(name).copied()) =>
                {
                    Some(OutputVerdict::plain(name, "kept", "unchanged", ""))
                }
                None => None,
            };
            match own {
                // `unchanged` says the output and everything it reads are as given. A kept
                // action is checked as an opaque table, so what it reads is checked here.
                Some(v) if v.label == "unchanged" => {
                    upstream_checked(name, v, project, reloaded, &verdicts)
                }
                Some(v) => v,
                None => OutputVerdict::plain(
                    name,
                    "kept",
                    "unknown",
                    "the proof of this output was not attempted",
                ),
            }
        };
        out.outputs.push(verdict);
    }
    for name in &plan.checked {
        if plan.kept.contains(name) || !after_keys.contains(name) {
            continue;
        }
        if let Some(proof) = verdicts.get(name) {
            out.outputs.push(OutputVerdict::of(name, "checked", proof));
        }
    }
    for (name, proof) in &verdicts {
        if plan.kept.contains(name) || plan.checked.contains(name) {
            continue;
        }
        let verdict = OutputVerdict::of(name, "read_as_written", proof);
        // only a failure matters: the tables kept as written that still hold are not outputs
        if !verdict.holds() {
            out.outputs.push(verdict);
        }
    }
    // an assertion that guards a kept input is part of the contract: the head must still have it
    for entry in &plan.retained_assertions {
        let Some(model) = entry["model"].as_str() else {
            continue;
        };
        if !after_keys.contains(model) {
            out.outputs.push(OutputVerdict::plain(
                model,
                "retained_assertion",
                "missing",
                "an assertion that guards a kept input is missing from the head",
            ));
        }
    }
    // a table with inline assertions the head removed: its checks must still run in the head
    for (source, checks) in &plan.config_candidates {
        if after_keys.contains(source) {
            continue;
        }
        if let Err(why) = migration::head_carries(
            project,
            &plan,
            source,
            checks,
            reloaded,
            &after,
            options.timeout,
        ) {
            out.outputs.push(OutputVerdict::plain(
                source,
                "retained_assertion",
                "missing",
                &format!("the inline assertions of a table the head removed do not run: {why}"),
            ));
        }
    }
    fail_readers_of(&mut out, &stale, project, reloaded);
    fail_new_readers_of_cycles(&mut out, reloaded);
    withdraw_unread(project, reloaded, identical, from, &mut out);
    let proof_notes: BTreeMap<String, Vec<String>> = out
        .outputs
        .iter()
        .filter(|o| o.holds())
        .map(|o| (o.model.clone(), o.assumptions.clone()))
        .collect();
    out.fact_dependencies = fact_dependencies(project, &plan, &proof_notes);
    Ok(out)
}

/// Withdraw the verdict of every output that is, or reads, one of the `stale` actions (each with
/// why nothing about it is proved). One no output covers is listed on its own.
fn fail_readers_of(
    out: &mut Verification,
    stale: &BTreeMap<&String, String>,
    base: &Project,
    head: &Project,
) {
    for verdict in &mut out.outputs {
        if verdict.label == "missing" {
            continue;
        }
        let reason = match stale.get(&verdict.model) {
            Some(why) => why.clone(),
            None => {
                let mut reads = upstream(base, &verdict.model);
                reads.extend(upstream(head, &verdict.model));
                let Some((read, why)) = reads.iter().find_map(|m| Some((m, stale.get(m)?))) else {
                    continue;
                };
                format!("it reads {read}: {why}")
            }
        };
        *verdict = OutputVerdict::plain(&verdict.model, verdict.role, "unknown", &reason);
    }
    for (model, why) in stale {
        if !out.outputs.iter().any(|o| o.model == **model) {
            out.outputs.push(OutputVerdict::plain(
                model,
                "read_as_written",
                "unknown",
                why,
            ));
        }
    }
}

/// Withdraw the verdict of every output that reads an action on a skipped cycle. No output of the
/// base does, so the head added the read, and nothing was established about what it reads.
fn fail_new_readers_of_cycles(out: &mut Verification, head: &Project) {
    let skipped: BTreeSet<&String> = out.skipped_cycles.iter().flat_map(|c| &c.models).collect();
    for verdict in &mut out.outputs {
        if !verdict.holds() {
            continue;
        }
        if let Some(read) = upstream(head, &verdict.model)
            .iter()
            .find(|m| skipped.contains(m))
        {
            let why = format!("it now reads {read}, on a dependency cycle that is not proved");
            *verdict = OutputVerdict::plain(&verdict.model, verdict.role, "unknown", &why);
        }
    }
}

/// Whether an action differs between the two states, in its query or in how it runs.
fn differs(base: &Project, head: &Project, key: &str) -> bool {
    match (base.pipeline.models.get(key), head.pipeline.models.get(key)) {
        (Some(a), Some(b)) => {
            !same_sql_opt(base.sql.get(key), head.sql.get(key)) || !same_execution(a, b)
        }
        (None, None) => false,
        _ => true,
    }
}

/// Whether a run of the action does the same apart from its query (see [`same_sql`]): the
/// statements around it, and for an incremental table what a later run executes and merges on.
fn same_execution(a: &Model, b: &Model) -> bool {
    let stateful = |kind| matches!(kind, ModelKind::Incremental | ModelKind::Operations);
    let same_statements = |x: &[String], y: &[String]| {
        x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same_sql(x, y))
    };
    (a.kind == b.kind || !(stateful(a.kind) || stateful(b.kind)))
        && a.disabled == b.disabled
        && same_statements(&a.pre_operations, &b.pre_operations)
        && same_statements(&a.post_operations, &b.post_operations)
        && (a.kind != ModelKind::Incremental
            || (a.masked_expressions == b.masked_expressions
                && match (&a.incremental_execution, &b.incremental_execution) {
                    (Some(x), Some(y)) => {
                        same_sql(&x.query, &y.query)
                            && same_statements(&x.pre_operations, &y.pre_operations)
                            && same_statements(&x.post_operations, &y.post_operations)
                            && x.merge_key == y.merge_key
                            && x.update_partition_filter == y.update_partition_filter
                            && x.unread == y.unread
                            // settings that were not read may differ without showing here
                            && (x.unread.is_empty() || a.raw_text == b.raw_text)
                    }
                    (x, y) => x == y,
                }))
}

/// The cycles of either state that no action in `needed` is on (`needed` is closed upstream, so no
/// kept output reads one), each with whether the head changes what it runs or reads. `graph` is
/// the base as loaded, `base` the base as its files alone say it.
fn skipped_cycles(
    graph: &Project,
    base: &Project,
    head: &Project,
    needed: &BTreeSet<String>,
) -> Vec<SkippedCycle> {
    let cycles = |project: &Project| {
        let all = project.pipeline.models.keys().cloned().collect();
        model_cycles(&all, &project.reads, &project.sql)
    };
    // one entry for actions that share a cycle in either state
    let mut groups: Vec<BTreeSet<String>> = Vec::new();
    for cycle in cycles(graph).into_iter().chain(cycles(head)) {
        if cycle.iter().any(|m| needed.contains(m)) {
            continue;
        }
        let mut members: BTreeSet<String> = cycle.into_iter().collect();
        let (shared, mut rest): (Vec<_>, Vec<_>) =
            groups.into_iter().partition(|g| !g.is_disjoint(&members));
        members.extend(shared.into_iter().flatten());
        rest.push(members);
        groups = rest;
    }
    groups.sort();
    groups
        .into_iter()
        .map(|members| {
            let mut read = members.clone();
            for m in &members {
                read.extend(upstream(base, m));
                read.extend(upstream(head, m));
            }
            let changed: Vec<String> = read
                .into_iter()
                .filter(|m| differs(base, head, m))
                .collect();
            let gone = members
                .iter()
                .all(|m| !head.pipeline.models.contains_key(m));
            let (status, reason) = if gone {
                ("removed", "the head has none of these actions".to_string())
            } else if changed.is_empty() {
                (
                    "unchanged",
                    "a dependency cycle no kept output reads; the head changes nothing it runs or reads"
                        .to_string(),
                )
            } else {
                let mut reason = format!(
                    "a dependency cycle cannot be proved, and the head changes what it runs or \
                     reads: {}",
                    changed.join(", ")
                );
                if !changed.iter().any(|m| members.contains(m)) {
                    reason.push_str("; --keep one of its actions to prove the changes it reads");
                }
                ("unknown", reason)
            };
            SkippedCycle {
                models: members.into_iter().collect(),
                status,
                changed,
                reason,
            }
        })
        .collect()
}

/// An output that holds something not evaluated, or reads such an action, is `unknown`: what the
/// verdicts above compared is the text around the expression, not what it stands for. Only two
/// states whose files are byte for byte the same are known to be unchanged without it.
fn withdraw_unread(
    base: &Project,
    head: &Project,
    identical_files: bool,
    from: Head,
    out: &mut Verification,
) {
    if identical_files && !head.pipeline.reads_unlisted_files {
        return;
    }
    let before = base.pipeline.unread_closure(&|_| false);
    // In a patch of the base's own `.sqlx` files, an action whose file it left alone means what
    // it did when the graph gave the base: the includes and settings are the base's too.
    let support_unchanged = from == Head::OwnPatch
        && file_changes(&base.files, &head.files)
            .iter()
            .all(|change| change.path.ends_with(".sqlx"));
    let after = head.pipeline.unread_closure(&|key| {
        support_unchanged
            && base.pipeline.compiled_keys.contains(key)
            && base
                .pipeline
                .models
                .get(key)
                .is_some_and(|m| m.unread.is_empty())
            && head
                .pipeline
                .models
                .get(key)
                .and_then(|m| m.path.as_ref())
                .is_some_and(|path| base.files.get(path) == head.files.get(path))
    });
    let mut said: BTreeSet<String> = BTreeSet::new();
    for verdict in &mut out.outputs {
        if verdict.label == "missing" {
            continue;
        }
        let Some(why) = before
            .get(&verdict.model)
            .or_else(|| after.get(&verdict.model))
        else {
            continue;
        };
        let reason = format!(
            "{why}, so what it computes and reads is not known; supply a compiled graph \
             (--compiled) to check it"
        );
        said.insert(reason.clone());
        // what the comparison of the masked text found stays, after the cause
        let reason = if verdict.label == "unknown" && !verdict.reason.is_empty() {
            format!("{reason} ({})", verdict.reason)
        } else {
            reason
        };
        *verdict = OutputVerdict::plain(&verdict.model, verdict.role, "unknown", &reason);
    }
    out.diagnostics.extend(said);
}

/// Fast path when `base` and `head` have byte-for-byte identical files: every kept and checked
/// output is `unchanged` without reloading or invoking `verify_tables`, as long as every table in
/// `plan.kept` and `plan.checked` exists and parses cleanly (or is fixed/opaque without unreadable
/// non-opaque dependencies). Returns `false` to fall back to `verify_tables` on any edge case.
fn unchanged_fast_path(project: &Project, plan: &Plan, out: &mut Verification) -> bool {
    let models = &project.pipeline.models;
    let table_map: BTreeMap<&str, &str> = plan
        .tables
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let mut single_cache: BTreeMap<String, bool> = BTreeMap::new();
    let mut is_single = |k: &str| -> bool {
        if let Some(&ok) = single_cache.get(k) {
            return ok;
        }
        let ok = table_map
            .get(k)
            .is_some_and(|sql| crate::sqltools::single_query(sql).is_some());
        single_cache.insert(k.to_string(), ok);
        ok
    };
    for name in plan.kept.iter().chain(plan.checked.iter()) {
        if !models.contains_key(name) {
            return false;
        }
        // Check that no non-fixed entry is unreadable; fixed/opaque entries are unchanged verbatim.
        if !plan.fixed.contains_key(name) && !is_single(name) {
            return false;
        }
    }
    // Also ensure no model read transitively by a kept/checked model is non-fixed & unreadable.
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut todo: Vec<&str> = plan
        .kept
        .iter()
        .chain(plan.checked.iter())
        .filter(|n| !plan.fixed.contains_key(*n))
        .map(String::as_str)
        .collect();
    while let Some(node) = todo.pop() {
        if !seen.insert(node) {
            continue;
        }
        if !table_map.contains_key(node) {
            continue;
        }
        if !plan.fixed.contains_key(node) && !is_single(node) {
            return false;
        }
        if let Some(parents) = project.reads.get(node) {
            for parent in parents {
                if !plan.fixed.contains_key(parent) && table_map.contains_key(parent.as_str()) {
                    todo.push(parent.as_str());
                }
            }
        }
    }
    for name in &plan.kept {
        out.outputs.push(OutputVerdict::plain(
            name,
            "kept",
            "unchanged",
            "its SQL and every table it reads are as given",
        ));
    }
    for name in &plan.checked {
        if plan.kept.contains(name) {
            continue;
        }
        let reason = if is_single(name) {
            "its SQL and every table it reads are as given"
        } else {
            "not a single query: the candidate has it exactly as given"
        };
        out.outputs
            .push(OutputVerdict::plain(name, "checked", "unchanged", reason));
    }
    true
}

/// The models `name` reads, through the project's graph, down to the declared sources.
pub(super) fn upstream(project: &Project, name: &str) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut todo: Vec<String> = project
        .reads
        .get(name)
        .into_iter()
        .flatten()
        .cloned()
        .collect();
    while let Some(model) = todo.pop() {
        if !project.sql.contains_key(&model) || model == name || !seen.insert(model.clone()) {
            continue;
        }
        todo.extend(project.reads.get(&model).into_iter().flatten().cloned());
    }
    seen
}

fn same_sql(a: &str, b: &str) -> bool {
    if a == b || kumosql_rewrite::layout_only_change(a, b) {
        return true;
    }
    match (kumosql_sql::parse_script(a), kumosql_sql::parse_script(b)) {
        (Ok(left), Ok(right)) if !left.statements.is_empty() => left.statements == right.statements,
        _ => false,
    }
}

fn same_sql_opt(a: Option<&String>, b: Option<&String>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => same_sql(x, y),
        (None, None) => true,
        _ => false,
    }
}

/// `unchanged` holds only when the output's SQL and every model it reads, transitively, are the
/// same query in both states (ignoring comments, whitespace, and keyword case). Otherwise the
/// output is proved only if every model that changed has a holding proof against the base, and
/// the verdict is composed from those proofs.
fn upstream_checked(
    name: &str,
    own: OutputVerdict,
    base: &Project,
    head: &Project,
    verdicts: &BTreeMap<String, crate::table_minimizer::ProtectedProof>,
) -> OutputVerdict {
    let unknown = |why: String| OutputVerdict::plain(name, "kept", "unknown", &why);
    if !same_sql_opt(base.sql.get(name), head.sql.get(name)) {
        return unknown("its own SQL differs and is kept as written".into());
    }
    let changed: Vec<String> = upstream(base, name)
        .into_iter()
        .filter(|m| !same_sql_opt(head.sql.get(m), base.sql.get(m)))
        .collect();
    if changed.is_empty() {
        return OutputVerdict {
            reason: "its SQL and every table it reads are as given".into(),
            ..own
        };
    }
    let mut assumptions = Vec::new();
    for model in &changed {
        match verdicts.get(model) {
            Some(proof) if proof.holds() => assumptions.extend(proof.assumptions.clone()),
            Some(proof) => {
                return unknown(format!(
                    "it reads {model}, which changed and is not proved the same: {}",
                    proof.reason
                ))
            }
            None => {
                return unknown(format!(
                    "it reads {model}, which changed and has no proof against the base"
                ))
            }
        }
    }
    let assumptions = crate::util::dedup_keep_order(assumptions);
    OutputVerdict {
        model: name.to_string(),
        role: "kept",
        label: if assumptions.is_empty() {
            "proven"
        } else {
            "proven_with_assumptions"
        },
        reason: format!(
            "kept as written; composed from the proofs of the models it reads that changed: {}",
            changed.join(", ")
        ),
        assumptions,
        proof: Some("composed".into()),
        chain: Vec::new(),
        record: None,
        tie_check_sql: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::same_sql;

    #[test]
    fn same_sql_ignores_comments_and_whitespace() {
        assert!(same_sql(
            "SELECT id, amount\nFROM proj.ds.orders\nWHERE amount > 0",
            "-- header note\nselect   id, amount /* inline */ from proj.ds.orders where amount > 0\n"
        ));
        assert!(!same_sql(
            "SELECT id, amount FROM proj.ds.orders WHERE amount > 0",
            "SELECT id, amount FROM proj.ds.orders WHERE amount > 1"
        ));
        assert!(!same_sql(
            "SELECT 'a  b' FROM proj.ds.orders",
            "SELECT 'a b' FROM proj.ds.orders"
        ));
        assert!(!same_sql("not valid sql {{{", "not valid sql } } }"));
    }
}
