//! Reduce a Dataform project around the outputs you keep.
//!
//! Use [`reduce_queries`] for inline SQL or [`reduce_sqlx`] for inline SQLX. Both return
//! reviewable changes without reading or writing project files.
//!
//! [`reduce_project`] loads a Dataform project (or a folder of `.sql` files) and the actions whose
//! output must stay: the **kept outputs** keep their name and their exact output (the same columns in
//! the same order, proved to return the same rows). It returns the smallest project it can prove still
//! produces them, **as a patch**: actions no kept output needs are dropped, single-use intermediates
//! folded into their readers, equal tables merged, unread columns pruned, repeated queries moved into
//! one shared table, and each remaining query simplified ([`crate::table_minimizer`]). Every step is
//! kept only when each kept output (and each surviving table with assertions) is proved equal.
//!
//! The patch keeps every `config`, `js` and operations block of a changed file byte for byte and
//! rewrites only its SQL, with `ref()` written as the project already writes it. Before it is
//! returned, the patched project is loaded again (in memory) and every kept output re-proved.
//!
//! Assertions are guards and are not dropped lightly: one that checks a table a kept action reads
//! stays (see [`AssertionMode`]), and the output names what keeps it or why it went.
//!
//! **Nothing is written**: [`ProjectReduction::apply`] is the only function that edits files, and only
//! when the caller asks for it explicitly (and the reduction verified).
//!
//! Never rewritten: incremental tables, operations, models with pre or post operations, and models
//! whose `${...}` expressions depend on the file they are written in. They stay as written and every
//! table they read is kept and proved unchanged.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use kumosql_pipeline::cycles::cyclic_components;
use kumosql_pipeline::sqlx_config::Val;
use kumosql_pipeline::{Model, ModelKind, Pipeline, Target};
use kumosql_sql::ast::*;
use kumosql_sql::split_sqlx_sections;
use kumosql_sql::sqlx::SqlxSectionKind;
use regex::Regex;
use serde_json::{json, Map, Value};

mod architect;
mod assertions;
mod cube_step;
pub mod keep_set;
pub(crate) mod migration;
pub mod resume;
mod salvage;
pub mod stack;
mod stand_in;
mod stand_ins;
mod unproven;
pub mod verify;

pub use architect::{plan_refactor, PlanRefactor, PlanRefactorInputs};
pub use cube_step::cube_request_from_models;

pub use assertions::AssertionMode;
pub use kumosql_contracts::stand_in::StandInContract;
pub use stand_in::{
    codes as stand_in_codes, merge_stand_in_contracts, stand_in_assumption, STAND_IN_CATEGORY,
};

use crate::pipeline_equivalence::may_be_off;
use crate::sqltools::{cte_names, print, single_query};
use crate::table_minimizer::{
    effective_max_sql_bytes, minimize_tables, verify_tables, MinimizeOptions, Rejections,
    TableMinimization,
};

const QUERY_KINDS: &[ModelKind] = &[ModelKind::Table, ModelKind::View, ModelKind::Sql];
const CONTEXT: &[&str] = &[
    "ctx",
    "self",
    "ref",
    "resolve",
    "name",
    "schema",
    "database",
    "when",
    "incremental",
    "dataform",
];

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("regex"))
}

fn global_token() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"__kumo_x_[0-9a-f]{12}__")
}

fn word_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"[A-Za-z_][A-Za-z0-9_]*")
}

/// The project cannot be reduced as asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReductionError(pub String);

impl std::fmt::Display for ReductionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ReductionError {}

// ---------------------------------------------------------------------------------- patch

/// One file of the patch: `add`, `modify` or `delete`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    pub path: String,
    pub action: String,
    pub before: String,
    pub after: String,
}

impl FileChange {
    /// A unified diff of this file that `git apply` accepts.
    pub fn diff(&self) -> String {
        crate::util::unified_diff(
            &self.path,
            (self.action != "add").then_some(self.before.as_str()),
            (self.action != "delete").then_some(self.after.as_str()),
        )
    }

    pub fn to_json(&self) -> Value {
        json!({"path": self.path, "action": self.action, "before": self.before, "after": self.after, "diff": self.diff()})
    }
}

/// One assumption line per fact a kept output's proof rested on by assuming the enabled,
/// retained assertions that state it pass (`admitted_as: assumed_passing_assertion`).
pub fn assumed_assertions(fact_dependencies: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    for f in fact_dependencies {
        let used = f["used_by_proofs"]
            .as_array()
            .is_some_and(|users| !users.is_empty());
        if !used || f["admitted_as"] != json!("assumed_passing_assertion") {
            continue;
        }
        let models: Vec<&str> = f["supplied_by"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s["model"].as_str())
            .collect();
        out.push(format!(
            "assumed to pass: the enabled assertion{} {} that state{} {} of {} (not checked by KumoSQL)",
            if models.len() == 1 { "" } else { "s" },
            models.join(", "),
            if models.len() == 1 { "s" } else { "" },
            f["fact"].as_str().unwrap_or_default(),
            f["table"].as_str().unwrap_or_default(),
        ));
    }
    out
}

pub use crate::assumed_facts::WithheldFact;

/// The reduction: a patch and its proofs.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ProjectReduction {
    pub keep: Vec<String>,
    pub files: Vec<FileChange>,
    /// Kept output -> `{status: unchanged | proved, reason, assumptions}`.
    pub proofs: BTreeMap<String, Value>,
    pub removed: Vec<Value>,
    pub changed: Vec<String>,
    pub added: Vec<Value>,
    pub fixed: Vec<Value>,
    pub checks: BTreeMap<String, Value>,
    pub dropped_assertions: Vec<Value>,
    /// Every assertion that stays, with the dependency that keeps it:
    /// `{model, path, kind, kept_by, handling}`.
    pub retained_assertions: Vec<Value>,
    /// `guarding` or `strict` (see [`AssertionMode`]).
    pub assertion_mode: String,
    /// What became of each check of the inline `assertions` of a table the reduction removed:
    /// `{model, path, check, status, target, why, reproved}`, `status` being `subsumed` (a table
    /// that stays is proved to return the same rows and already states the check) or `migrated`
    /// (written into the config of such a table, or into a new standalone assertion; see
    /// [`ReduceOptions::migrate_assertions`]).
    pub migrated_assertions: Vec<Value>,
    /// [`ReduceOptions::migrate_assertions`].
    pub migrate_assertions: bool,
    /// Each declared key and NOT NULL column the reduction may prove with, who supplies it (an
    /// assertion or the declaration) and which kept outputs' proofs may rest on it.
    pub fact_dependencies: Vec<Value>,
    /// What the proofs were allowed to rest on beyond an unconditional proof (see
    /// [`ReduceOptions::assume_assertions`]): `{assume_assertions, authorized_facts,
    /// accept_error_scope, assumed, withheld, check_sql}`.
    pub fact_admission: Value,
    pub moves: Vec<String>,
    pub rejected_moves: Vec<Value>,
    pub tried: usize,
    pub rejected: usize,
    /// Every rejected move by reason code, over all moves the search checked (`rejected_moves`
    /// keeps only a few examples with their text).
    pub rejections: Rejections,
    /// See [`crate::table_minimizer::TableMinimization::tie_check_sql`].
    pub tie_check_sql: Vec<String>,
    /// The cap on one table's SQL the rewrite search and the final proof ran under, in bytes (see
    /// [`ReduceOptions::max_sql_bytes`]).
    pub max_sql_bytes: usize,
    /// How many tables the search read without rewriting had their columns declared, taken from
    /// the compiled graph, inferred from the project's SQL, or not known (see
    /// [`crate::column_origins`]).
    pub column_sources: crate::column_origins::ColumnSources,
    pub score_before: f64,
    pub score_after: f64,
    pub actions_before: usize,
    pub actions_after: usize,
    pub verified: bool,
    pub stopped: String,
    pub seconds: f64,
    pub notes: Vec<String>,
    /// Some prover call reached [`ReduceOptions::timeout`] or [`ReduceOptions::work_budget`] and
    /// counted as not proved.
    pub timed_out: bool,
    /// [`ReduceOptions::work_budget`], when one was given.
    pub work_budget: Option<u64>,
    /// Units of prover work the search used. Meaningful with a work budget.
    pub work_units: u64,
    /// What the proof cache did during this reduction, when one was given.
    pub proof_cache: Option<kumosql_prover::CacheStats>,
    /// How many actions were resolved from a compiled graph and how many from raw files.
    pub resolution: kumosql_pipeline::InputResolution,
    /// Every generated file of the project (see [`kumosql_pipeline::generated_files`]) and whether
    /// the patch edits it: `{file, spec, action, reasons, edited}`.
    pub generated: Vec<Value>,
    /// The keep-set, refusals and grouped deletions (see [`keep_set`]); `Null` until planned.
    pub keep_report: Value,
    /// [`ReduceOptions::max_attempts`], when one was given.
    pub max_attempts: Option<u64>,
    /// With [`ReduceOptions::resume`]: `{resumed, complete}` (whether an earlier state was
    /// continued, and whether the search ended on its own rather than at a limit).
    pub resume: Option<Value>,
    /// Every move with its stable id: `{id, move}` (see [`crate::table_minimizer::move_id`]).
    pub move_ids: Vec<Value>,
    /// What became of each move the caller excluded: `{id, move, status}`.
    pub excluded_moves: Vec<Value>,
    /// The actions the caller pinned, as project keys.
    pub pinned: Vec<String>,
    /// Axes, flags, rank and score of each move, the moves refused for their axes and the project
    /// totals (see [`crate::table_minimizer::RankingConfig`]); `Null` when nothing was ranked.
    pub move_ranking: Value,
    /// The readers rewritten onto a canonical table under a stand-in contract (see
    /// [`ReduceOptions::stand_ins`]): `{contract, stand_in, canonical, reader, file, columns, id,
    /// move, category, assumption}`.
    pub stand_in_rewrites: Vec<Value>,
    /// The stand-in rewrites refused or left unverified, each with its reason and the contract's
    /// read-only check SQL: `{contract, stand_in, canonical, mode, key_coverage, reader, file,
    /// status, code, reason, category, check_sql, ...}`.
    pub stand_in_checks: Vec<Value>,
    /// The rewrites left out because the patched project did not re-prove with them:
    /// `{moves, unproved, files, diff, checks}`, each check a query whose `violations` is 0 when
    /// that output's rows are unchanged. `files` apply on top of this result's patch.
    pub unproven: Vec<Value>,
}

impl ProjectReduction {
    pub fn improved(&self) -> bool {
        self.score_after < self.score_before
    }

    /// Every file change as one unified diff.
    pub fn patch(&self) -> String {
        self.files.iter().map(FileChange::diff).collect()
    }

    /// Write the reduced project into `root` (a copy of the original project). This is the only
    /// function that edits files; it refuses a reduction that did not verify, and checks every
    /// target path before modifying or deleting any file: `modify` and `delete` targets must still
    /// match `before`, and `add` targets must not already exist.
    pub fn apply(&self, root: &Path) -> Result<(), ReductionError> {
        if !self.verified {
            return Err(ReductionError(
                "the reduction did not verify; nothing was written".into(),
            ));
        }
        let mut planned = Vec::with_capacity(self.files.len());
        let mut seen = BTreeSet::new();
        for change in &self.files {
            let relative = kumosql_core::paths::validate_relative_project_path(&change.path)
                .map_err(|e| ReductionError(e.to_string()))?;
            if !seen.insert(relative.clone()) {
                return Err(ReductionError(format!(
                    "{}: duplicate patch entry for the same path; nothing was written",
                    change.path
                )));
            }
            let path = kumosql_core::paths::ensure_within_root(root, &relative)
                .map_err(|e| ReductionError(e.to_string()))?;
            match change.action.as_str() {
                "add" => {
                    if kumosql_core::fs_paths::symlink_metadata(&path).is_ok() {
                        return Err(ReductionError(format!(
                            "{}: file already exists at planned addition path; nothing was written",
                            change.path
                        )));
                    }
                }
                "modify" | "delete" => {
                    let current = kumosql_core::fs_paths::read_to_string(&path).map_err(|e| {
                        ReductionError(format!(
                            "{}: could not read file before {} ({e}); nothing was written",
                            change.path, change.action
                        ))
                    })?;
                    if current != change.before {
                        return Err(ReductionError(format!(
                            "{}: file changed since the reduction was generated; nothing was written",
                            change.path
                        )));
                    }
                }
                other => {
                    return Err(ReductionError(format!(
                        "{}: unsupported patch action '{other}'; nothing was written",
                        change.path
                    )));
                }
            }
            planned.push((path, change));
        }
        for (path, change) in planned {
            if change.action == "delete" {
                kumosql_core::fs_paths::remove_file(&path).map_err(|e| {
                    ReductionError(format!("{}: could not delete file ({e})", change.path))
                })?;
                continue;
            }
            if let Some(parent) = path.parent() {
                kumosql_core::fs_paths::create_dir_all(parent).map_err(|e| {
                    ReductionError(format!(
                        "{}: could not create its folder ({e})",
                        change.path
                    ))
                })?;
            }
            kumosql_core::fs_paths::write(&path, &change.after).map_err(|e| {
                ReductionError(format!("{}: could not write file ({e})", change.path))
            })?;
        }
        Ok(())
    }

    /// One result per kept output (`kept`) and surviving table with assertions (`checked`).
    pub fn check_list(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for (role, results) in [("kept", &self.proofs), ("checked", &self.checks)] {
            for (model, proof) in results {
                let status = proof["status"].as_str().unwrap_or("");
                let assumptions: Vec<Value> =
                    proof["assumptions"].as_array().cloned().unwrap_or_default();
                let label = match status {
                    "unchanged" => "unchanged",
                    "proved" if assumptions.is_empty() => "proven",
                    "proved" => "proven_with_assumptions",
                    _ => "unknown",
                };
                let mut check = json!({"model": model, "role": role, "label": label,
                                "reason": proof["reason"].as_str().unwrap_or(""), "assumptions": assumptions});
                if let Some(method) = proof.get("proof") {
                    check["proof"] = method.clone();
                    check["chain"] = proof["chain"].clone();
                }
                if let Some(record) = proof.get("record") {
                    check["record"] = record.clone();
                }
                out.push(check);
            }
        }
        out
    }

    /// The weakest result: `proven`, `proven_with_assumptions` or `unknown`.
    pub fn verdict(&self) -> &'static str {
        let labels: BTreeSet<String> = self
            .check_list()
            .iter()
            .filter_map(|c| c["label"].as_str().map(str::to_string))
            .collect();
        if !self.verified || labels.is_empty() || labels.contains("unknown") {
            return "unknown";
        }
        if labels.contains("proven_with_assumptions") {
            "proven_with_assumptions"
        } else {
            "proven"
        }
    }

    pub fn to_json(&self) -> Value {
        let checks = self.check_list();
        let assumptions = crate::util::dedup_keep_order(
            checks
                .iter()
                .flat_map(|c| c["assumptions"].as_array().cloned().unwrap_or_default())
                .filter_map(|a| a.as_str().map(str::to_string)),
        );
        let mut assumptions = assumptions;
        // every assertion a proof rested on by assuming it passes is an assumption of the patch
        let relied = assumed_assertions(&self.fact_dependencies);
        for line in &relied {
            if !assumptions.contains(line) {
                assumptions.push(line.clone());
            }
        }
        let proof_outcome = if !self.verified {
            "unresolved"
        } else if !relied.is_empty()
            || self.fact_dependencies.iter().any(|f| {
                f["stripped"] != json!(true)
                    && f["used_by_proofs"]
                        .as_array()
                        .is_some_and(|users| !users.is_empty())
            })
        {
            "conditional"
        } else if self.fact_admission["accept_error_scope"] == json!(true)
            && assumptions
                .iter()
                .any(|a| a == kumosql_prover::canonical::ERRORS_ASSUMPTION)
        {
            "scoped"
        } else {
            "unconditional"
        };
        let mut out = json!({
            "keep": self.keep, "verified": self.verified, "verdict": self.verdict(), "checks": checks,
            "proof_outcome": proof_outcome,
            "assumptions": assumptions,
            "diagnostics": if self.verified { Vec::new() } else { self.notes.clone() },
            "score": {"before": self.score_before, "after": self.score_after},
            "actions": {"before": self.actions_before, "after": self.actions_after},
            "removed": self.removed, "changed": self.changed, "added": self.added, "fixed": self.fixed,
            "dropped_assertions": self.dropped_assertions,
            "retained_assertions": self.retained_assertions,
            "assertion_mode": self.assertion_mode,
            "migrated_assertions": self.migrated_assertions,
            "migrate_assertions": self.migrate_assertions, "moves": self.moves,
            "rejected_moves": self.rejected_moves, "tried": self.tried, "rejected": self.rejected,
            "rejections": self.rejections, "max_sql_bytes": self.max_sql_bytes,
            "column_sources": self.column_sources.to_json(),
            "files": self.files.iter().map(|f| json!({"path": f.path, "action": f.action})).collect::<Vec<_>>(),
            "changed_files": self.files.iter().map(|f| f.path.clone()).collect::<Vec<_>>(),
            "diff": self.patch(), "stopped": self.stopped, "seconds": crate::util::round_to(self.seconds, 2),
            "notes": self.notes,
            "resolution": {
                "from_compiled_graph": self.resolution.from_compiled_graph,
                "from_sqlx": self.resolution.from_sqlx,
                "assertions": {
                    "from_compiled_graph": self.resolution.assertions.from_compiled_graph,
                    "from_sqlx": self.resolution.assertions.from_sqlx,
                },
            },
            "evidence": "proof: every kept output of the patched project is re-proved equal to the original",
        });
        if let (Some(extra), Some(target)) = (self.keep_report.as_object(), out.as_object_mut()) {
            for (name, value) in extra {
                target.insert(name.clone(), value.clone());
            }
        }
        if !self.fact_dependencies.is_empty() {
            out["fact_dependencies"] = json!(self.fact_dependencies);
        }
        if !self.fact_admission.is_null() {
            out["fact_admission"] = self.fact_admission.clone();
        }
        if !self.generated.is_empty() {
            out["generated"] = json!(self.generated);
        }
        if !self.tie_check_sql.is_empty() {
            out["tie_check_sql"] = json!(self.tie_check_sql);
        }
        if self.timed_out {
            out["timed_out"] = json!(true);
        }
        if let Some(limit) = self.max_attempts {
            out["attempt_budget"] = json!(limit);
        }
        if !self.move_ids.is_empty() {
            out["move_details"] = json!(self.move_ids);
        }
        if !self.excluded_moves.is_empty() {
            out["excluded_moves"] = json!(self.excluded_moves);
        }
        if !self.pinned.is_empty() {
            out["pinned"] = json!(self.pinned);
        }
        if !self.move_ranking.is_null() {
            out["move_ranking"] = self.move_ranking.clone();
        }
        if !self.stand_in_rewrites.is_empty() {
            out["stand_in_rewrites"] = json!(self.stand_in_rewrites);
        }
        if !self.stand_in_checks.is_empty() {
            out["stand_in_checks"] = json!(self.stand_in_checks);
        }
        if !self.unproven.is_empty() {
            out["unproven"] = json!(self.unproven);
        }
        if let Some(resume) = &self.resume {
            out["resume"] = resume.clone();
        }
        if let Some(budget) = self.work_budget {
            out["work_budget"] = json!(budget);
            out["work_units"] = json!(self.work_units);
        }
        if let Some(cache) = &self.proof_cache {
            out["proof_cache"] = json!({
                "lookups": cache.lookups, "hits": cache.hits, "misses": cache.misses,
                "stored": cache.stored, "hit_rate": cache.hit_rate(),
            });
        }
        out
    }
}

// ---------------------------------------------------------------------------------- the project

struct Project {
    files: BTreeMap<String, String>,
    pipeline: Pipeline,
    texts: BTreeMap<String, String>,
    sql: BTreeMap<String, String>,
    tokens: BTreeMap<String, String>,
    movable: BTreeMap<String, bool>,
    reads: BTreeMap<String, BTreeSet<String>>,
    ref_text: BTreeMap<String, String>,
    declarations: BTreeMap<String, String>,
    js_words: BTreeSet<String>,
    include_words: BTreeSet<String>,
    /// Models and sources read by actions that only the compiled graph lists.
    outside_reads: BTreeSet<String>,
}

fn config_block(text: &str) -> String {
    split_sqlx_sections(text)
        .ok()
        .and_then(|sections| {
            sections
                .into_iter()
                .find(|s| s.kind == SqlxSectionKind::Config)
                .map(|s| s.text)
        })
        .unwrap_or_default()
}

fn config_of(text: &str) -> kumosql_sql::SqlxConfig {
    let block = config_block(text);
    if block.is_empty() {
        return kumosql_sql::SqlxConfig::default();
    }
    kumosql_sql::parse_sqlx_config(&block).unwrap_or_default()
}

fn js_locals(text: &str) -> BTreeSet<String> {
    static R: OnceLock<Regex> = OnceLock::new();
    let local = re(&R, r"\b(?:const|let|var|function)\s+([A-Za-z_$][\w$]*)");
    split_sqlx_sections(text)
        .map(|sections| {
            sections
                .iter()
                .filter(|s| s.kind == SqlxSectionKind::Js)
                .flat_map(|s| {
                    local
                        .captures_iter(&s.text)
                        .map(|c| c[1].to_string())
                        .collect::<Vec<_>>()
                })
                .collect()
        })
        .unwrap_or_default()
}

fn token_for(expression: &str) -> String {
    let normal: String = expression.chars().filter(|c| !c.is_whitespace()).collect();
    format!("__kumo_x_{}__", &crate::util::sha256_hex(&normal)[..12])
}

fn movable(expression: &str, includes: &BTreeSet<String>, local: &BTreeSet<String>) -> bool {
    static VARS: OnceLock<Regex> = OnceLock::new();
    static PATH: OnceLock<Regex> = OnceLock::new();
    if re(
        &VARS,
        r"^\$\{\s*dataform\.projectConfig\.vars\.[A-Za-z_$][\w$]*\s*\}$",
    )
    .is_match(expression)
    {
        return true;
    }
    let Some(caps) = re(
        &PATH,
        r"^\$\{\s*(?P<root>[A-Za-z_$][\w$]*)(?:\s*\.\s*[A-Za-z_$][\w$]*)+\s*\}$",
    )
    .captures(expression) else {
        return false;
    };
    if expression.contains('(') {
        return false;
    }
    let root = &caps["root"];
    includes.contains(root) && !local.contains(root) && !CONTEXT.contains(&root)
}

fn words_of(text: &str) -> BTreeSet<String> {
    word_re()
        .find_iter(text)
        .map(|m| m.as_str().to_lowercase())
        .collect()
}

/// The table a `ref()` call names, as written: its name and the schema and database it states.
struct RefParts {
    name: String,
    schema: Option<String>,
    database: Option<String>,
}

/// The parts of a `ref()` call's arguments: one to three string literals (name; schema, name;
/// database, schema, name), or an object with `name` and optionally `schema` (`dataset`) and
/// `database` (`project`), in any order and any combination. `None` when the arguments do not
/// name a table by literal.
fn ref_parts(args: &str) -> Option<RefParts> {
    static ARG: OnceLock<Regex> = OnceLock::new();
    static ENTRY: OnceLock<Regex> = OnceLock::new();
    let text = args.trim();
    if text.starts_with('{') {
        let entry = re(
            &ENTRY,
            r#"\b(name|schema|dataset|database|project)\s*:\s*(?:"([^"\\]*)"|'([^'\\]*)')?"#,
        );
        let mut parts = RefParts {
            name: String::new(),
            schema: None,
            database: None,
        };
        // a key whose value is not a literal (computed) makes the whole call unreadable
        for caps in entry.captures_iter(text) {
            let value = caps.get(2).or(caps.get(3))?.as_str().to_string();
            match &caps[1] {
                "name" => parts.name = value,
                "schema" | "dataset" => parts.schema = Some(value),
                _ => parts.database = Some(value),
            }
        }
        return (!parts.name.is_empty()).then_some(parts);
    }
    let strings: Vec<String> = re(&ARG, r#""([^"\\]*)"|'([^'\\]*)'"#)
        .captures_iter(text)
        .map(|c| {
            c.get(1)
                .or(c.get(2))
                .map(|m| m.as_str().to_string())
                .unwrap_or_default()
        })
        .collect();
    match strings.as_slice() {
        [name] => Some(RefParts {
            name: name.clone(),
            schema: None,
            database: None,
        }),
        [schema, name] => Some(RefParts {
            name: name.clone(),
            schema: Some(schema.clone()),
            database: None,
        }),
        [database, schema, name] => Some(RefParts {
            name: name.clone(),
            schema: Some(schema.clone()),
            database: Some(database.clone()),
        }),
        _ => None,
    }
}

/// The model or declaration a `ref()` call names: the one table whose name matches and whose
/// schema and database match the ones written. `None` when it names none or several (as Dataform
/// rejects an ambiguous reference, nothing is guessed).
fn ref_target(args: &str, pipeline: &Pipeline) -> Option<String> {
    let parts = ref_parts(args)?;
    let effective = |own: &str, default: &str| -> String {
        if own.is_empty() { default } else { own }.to_string()
    };
    let matching: Vec<(String, Target)> = pipeline
        .models
        .iter()
        .map(|(k, m)| (k.clone(), m.target.clone()))
        .chain(pipeline.sources.iter().map(|(k, t)| (k.clone(), t.clone())))
        .filter(|(_, t)| {
            t.name.eq_ignore_ascii_case(&parts.name)
                && parts.schema.as_ref().is_none_or(|s| {
                    effective(&t.schema, &pipeline.default_dataset).eq_ignore_ascii_case(s)
                })
                && parts.database.as_ref().is_none_or(|d| {
                    effective(&t.database, &pipeline.default_project).eq_ignore_ascii_case(d)
                })
        })
        .collect();
    (matching.len() == 1).then(|| matching[0].0.clone())
}

fn init_project_models(
    pipeline: &Pipeline,
    files: &BTreeMap<String, String>,
    includes: &BTreeSet<String>,
) -> (
    BTreeMap<String, String>,
    BTreeMap<String, String>,
    BTreeMap<String, String>,
    BTreeMap<String, bool>,
    BTreeMap<String, BTreeSet<String>>,
) {
    let upstream = pipeline.upstream().clone();
    let mut texts = BTreeMap::new();
    let mut sql = BTreeMap::new();
    let mut tokens = BTreeMap::new();
    let mut movable_of = BTreeMap::new();
    let mut reads = BTreeMap::new();
    for (key, model) in &pipeline.models {
        let text = model
            .path
            .as_ref()
            .and_then(|p| files.get(p))
            .cloned()
            .unwrap_or_else(|| {
                if model.raw_text.is_empty() {
                    model.sql.clone()
                } else {
                    model.raw_text.clone()
                }
            });
        let local = js_locals(&text);
        let mut body = model.sql.clone();
        let mut ok = true;
        for (sentinel, expression) in model.masked_tokens_pairs() {
            if !body.contains(&sentinel) {
                ok = false;
                continue;
            }
            let token = token_for(&expression);
            tokens.insert(token.clone(), expression.clone());
            body = body.replace(&sentinel, &token);
            ok = ok && movable(&expression, includes, &local);
        }
        if body.contains("__sqlx_token_") {
            ok = false;
        }
        texts.insert(key.clone(), text);
        sql.insert(key.clone(), body);
        movable_of.insert(key.clone(), ok);
        let mut r: BTreeSet<String> = upstream
            .get(key)
            .into_iter()
            .flatten()
            .filter(|u| pipeline.models.contains_key(*u) && *u != key)
            .cloned()
            .collect();
        r.extend(
            model
                .dependencies
                .iter()
                .map(|d| d.key())
                .filter(|d| pipeline.models.contains_key(d) && d != key),
        );
        reads.insert(key.clone(), r);
    }
    (texts, sql, tokens, movable_of, reads)
}

fn load_project_from_pipeline(pipeline: &Pipeline) -> Project {
    let includes = BTreeSet::new();
    let (texts, sql, tokens, movable, reads) =
        init_project_models(pipeline, &BTreeMap::new(), &includes);
    Project {
        files: BTreeMap::new(),
        pipeline: pipeline.clone(),
        texts,
        sql,
        tokens,
        movable,
        reads,
        ref_text: BTreeMap::new(),
        declarations: BTreeMap::new(),
        js_words: BTreeSet::new(),
        include_words: BTreeSet::new(),
        outside_reads: BTreeSet::new(),
    }
}

fn load_project(
    files: BTreeMap<String, String>,
    pipeline: Option<Pipeline>,
) -> Result<Project, ReductionError> {
    load_project_as(files, pipeline, &ReduceOptions::default())
}

/// The pipeline `files` load as under `options`. With a compiled graph it has the graph's
/// dependencies and declarations (the models keep their raw SQLX text: a patch still edits it,
/// `${...}` and `js` blocks untouched), returned with what the graph reads outside them.
fn load_pipeline(
    files: &BTreeMap<String, String>,
    options: &ReduceOptions,
) -> Result<(Pipeline, BTreeSet<String>), ReductionError> {
    let mut loaded = kumosql_pipeline::loader::load_from_files_with(
        files,
        &kumosql_pipeline::LoadOptions {
            generated_marker: options.generated_marker.clone(),
            generated_header_lines: options.generated_header_lines,
            ..Default::default()
        },
    )
    .map_err(|e| ReductionError(e.to_string()))?;
    let outside_reads = options.compiled_graph.as_ref().map(|graph| {
        kumosql_pipeline::compiled_input::adopt_structure(
            &mut loaded,
            graph,
            &kumosql_pipeline::LoadOptions::default(),
        )
    });
    Ok((loaded, outside_reads.unwrap_or_default()))
}

/// [`load_project`] under the load settings of `options`; a `pipeline` already loaded is taken
/// as it is.
fn load_project_as(
    files: BTreeMap<String, String>,
    pipeline: Option<Pipeline>,
    options: &ReduceOptions,
) -> Result<Project, ReductionError> {
    let (pipeline, outside_reads) = match pipeline {
        Some(p) => (p, BTreeSet::new()),
        None => load_pipeline(&files, options)?,
    };
    let includes: BTreeSet<String> = files
        .keys()
        .filter_map(|p| p.strip_prefix("includes/"))
        .filter(|rest| !rest.contains('/') && rest.ends_with(".js"))
        .map(|rest| rest.trim_end_matches(".js").to_string())
        .collect();
    let js_words: BTreeSet<String> = files
        .iter()
        .filter(|(p, _)| {
            p.starts_with("definitions/") && p.ends_with(".js") && !p.contains("node_modules")
        })
        .flat_map(|(_, t)| words_of(t))
        .collect();
    let include_words: BTreeSet<String> = files
        .iter()
        .filter(|(p, _)| p.starts_with("includes/") && p.ends_with(".js"))
        .flat_map(|(_, t)| words_of(t))
        .collect();
    let (texts, sql, tokens, movable_of, reads) = init_project_models(&pipeline, &files, &includes);
    static REF: OnceLock<Regex> = OnceLock::new();
    let ref_re = re(&REF, r"\$\{\s*ref\(\s*(?P<args>[^)]*)\)\s*\}");
    let mut counts: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    for text in texts.values() {
        for caps in ref_re.captures_iter(text) {
            if let Some(target) = ref_target(&caps["args"], &pipeline) {
                *counts
                    .entry(target)
                    .or_default()
                    .entry(caps[0].to_string())
                    .or_default() += 1;
            }
        }
    }
    let ref_text: BTreeMap<String, String> = counts
        .into_iter()
        .filter_map(|(target, spellings)| {
            spellings
                .into_iter()
                .max_by(|a, b| a.1.cmp(&b.1).then(b.0.len().cmp(&a.0.len())))
                .map(|(s, _)| (target, s))
        })
        .collect();
    let mut declarations = BTreeMap::new();
    let under_definitions = files.keys().any(|p| p.starts_with("definitions/"));
    for (path, text) in &files {
        if !path.ends_with(".sqlx") || (under_definitions && !path.starts_with("definitions/")) {
            continue;
        }
        let config = config_of(text);
        if config.action_type.as_deref() != Some("declaration") {
            continue;
        }
        let stem = path
            .rsplit('/')
            .next()
            .unwrap_or(path)
            .trim_end_matches(".sqlx")
            .to_string();
        let name = config.name.clone().unwrap_or(stem);
        let schema = config
            .schema
            .clone()
            .unwrap_or_else(|| pipeline.default_dataset.clone());
        let database = config
            .database
            .clone()
            .unwrap_or_else(|| pipeline.default_project.clone());
        let key = [database, schema, name]
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join(".");
        declarations.insert(key, path.clone());
    }
    Ok(Project {
        files,
        pipeline,
        texts,
        sql,
        tokens,
        movable: movable_of,
        reads,
        ref_text,
        declarations,
        js_words,
        include_words,
        outside_reads,
    })
}

fn resolve_keep(pipeline: &Pipeline, names: &[String]) -> Result<Vec<String>, ReductionError> {
    let mut keys: Vec<String> = Vec::new();
    for name in names {
        let spelled = name.trim().trim_matches('`');
        if spelled.is_empty() {
            continue;
        }
        let found: Vec<String> = if pipeline.models.contains_key(spelled) {
            vec![spelled.to_string()]
        } else {
            let lowered = spelled.to_lowercase().replace('\\', "/");
            pipeline
                .models
                .iter()
                .filter(|(k, m)| {
                    let k = k.to_lowercase();
                    k == lowered
                        || k.ends_with(&format!(".{lowered}"))
                        || m.path
                            .as_deref()
                            .is_some_and(|p| p.replace('\\', "/").to_lowercase() == lowered)
                })
                .map(|(k, _)| k.clone())
                .collect()
        };
        if found.is_empty() {
            if pipeline
                .sources
                .keys()
                .any(|k| k.to_lowercase().ends_with(&spelled.to_lowercase()))
            {
                return Err(ReductionError(format!(
                    "'{spelled}' is a declaration, not an action of the project"
                )));
            }
            return Err(ReductionError(format!(
                "'{spelled}' is not an action of the project"
            )));
        }
        if found.len() > 1 {
            let mut sorted = found.clone();
            sorted.sort();
            return Err(ReductionError(format!(
                "'{spelled}' names several actions: {}",
                sorted.join(", ")
            )));
        }
        crate::util::push_unique(&mut keys, found[0].clone());
    }
    if keys.is_empty() {
        return Err(ReductionError("name at least one output to keep".into()));
    }
    Ok(keys)
}

fn value_tokens(sql: &str) -> bool {
    match single_query(sql) {
        None => global_token().is_match(sql),
        Some(query) => {
            let mut found = false;
            query.walk_exprs(|e| {
                if let Expr::Literal(Literal::String(s)) = e {
                    if global_token().is_match(&s.value) {
                        found = true;
                    }
                }
            });
            found
        }
    }
}

/// The models a reduction must leave as written because a header marks their file as generated
/// (none with `include_generated`), each with the reason it is left alone.
fn generated_to_leave(project: &Project, options: &ReduceOptions) -> BTreeMap<String, String> {
    if options.include_generated {
        return BTreeMap::new();
    }
    project
        .pipeline
        .generated_files
        .iter()
        .filter_map(|g| {
            let key = g.action.as_ref()?;
            project.pipeline.models.contains_key(key).then(|| {
                let origin = g
                    .spec
                    .as_ref()
                    .map_or("a spec".to_string(), |spec| format!("spec {spec}"));
                (
                    key.clone(),
                    format!("generated from {origin}: edit the spec, or allow edits with include_generated"),
                )
            })
        })
        .collect()
}

/// The actions the caller pinned, each with the reason it stays as written.
fn pinned_to_leave(
    project: &Project,
    options: &ReduceOptions,
) -> Result<BTreeMap<String, String>, ReductionError> {
    if options.pin.is_empty() {
        return Ok(BTreeMap::new());
    }
    Ok(resolve_keep(&project.pipeline, &options.pin)
        .map_err(|e| ReductionError(format!("--pin: {e}")))?
        .into_iter()
        .map(|key| {
            (
                key,
                "pinned: kept as written at the caller's request".to_string(),
            )
        })
        .collect())
}

/// The tables that the `input` blocks of each unit test give rows for.
fn test_inputs(project: &Project) -> BTreeMap<String, BTreeSet<String>> {
    static INPUT: OnceLock<Regex> = OnceLock::new();
    let input = INPUT.get_or_init(|| {
        Regex::new(r#"(?m)^\s*input\s+"([^"]+)"(?:\s*,\s*"([^"]+)")?\s*\{"#).expect("valid regex")
    });
    let tests = project.pipeline.models.iter();
    tests
        .filter(|(_, model)| model.kind == ModelKind::Test)
        .map(|(key, model)| {
            let tables = input.captures_iter(&model.raw_text).filter_map(|found| {
                let name = match found.get(2) {
                    Some(table) => format!("{}.{}", &found[1], table.as_str()),
                    None => found[1].to_string(),
                };
                project.pipeline.resolve(&name)
            });
            (key.clone(), tables.collect())
        })
        .collect()
}

/// The table each Dataform unit test (`type: "test"`) checks: the one its `dataset` names.
fn unit_tests(project: &Project) -> BTreeMap<String, String> {
    let checked = |model: &Model| {
        let block = kumosql_pipeline::sqlx_config::find_config(&model.raw_text).ok()??;
        let config = kumosql_pipeline::sqlx_config::tree(&block.root, &model.raw_text);
        let text = |value: &Val| match value {
            Val::Str(text) => Some(text.clone()),
            _ => None,
        };
        let name = match config.get("dataset")? {
            Val::Str(name) => name.clone(),
            target => match (
                target.get("schema").and_then(text),
                text(target.get("name")?)?,
            ) {
                (Some(schema), name) => format!("{schema}.{name}"),
                (None, name) => name,
            },
        };
        project.pipeline.resolve(&name)
    };
    let tests = project.pipeline.models.iter();
    tests
        .filter(|(_, model)| model.kind == ModelKind::Test)
        .filter_map(|(key, model)| Some((key.clone(), checked(model)?)))
        .collect()
}

fn fixed_reason(project: &Project, leave: &BTreeMap<String, String>, key: &str) -> String {
    if let Some(reason) = leave.get(key) {
        return reason.clone();
    }
    let model = &project.pipeline.models[key];
    match model.kind {
        ModelKind::Incremental => {
            return "incremental table: its rows depend on earlier runs".into()
        }
        ModelKind::Operations => return "operations script".into(),
        kind if !QUERY_KINDS.contains(&kind) && kind != ModelKind::Assertion => {
            return format!("{} action", kind.as_str())
        }
        _ => {}
    }
    if !model.pre_operations.is_empty() || !model.post_operations.is_empty() {
        return "has pre or post operations".into();
    }
    // nothing reads the rows an assertion returns, so a switched-off one changes no table
    if model.kind != ModelKind::Assertion && may_be_off(model) {
        return "is disabled, or may be: Dataform does not rebuild its table".into();
    }
    if !project.movable[key] {
        return "uses Dataform expressions that depend on the file they are written in".into();
    }
    if single_query(&project.sql[key]).is_none() {
        return "not a single query".into();
    }
    if value_tokens(&project.sql[key]) {
        return "uses a project variable or constant as a value, which the prover cannot read"
            .into();
    }
    String::new()
}

// ---------------------------------------------------------------------------------- what is needed

/// The tables `sql` names, case-folded, as the rewrite search reads them: by their whole name.
fn tables_named(sql: &str) -> BTreeSet<String> {
    single_query(sql)
        .map(|q| {
            crate::sqltools::physical_reads(&q)
                .iter()
                .map(|t| kumosql_core::names::fold(t))
                .collect()
        })
        .unwrap_or_default()
}

/// Every table a surviving action still reads as the project is written after the patch, each
/// with one action that does. `sql` is what each needed action says after the patch; `changed`
/// lists the actions the patch rewrites. A read the SQL names goes where the SQL goes: a
/// rewritten or folded action keeps only the reads its text never named.
fn reads_that_remain(
    project: &Project,
    needed: &BTreeSet<String>,
    sql: &BTreeMap<String, String>,
    changed: &[String],
) -> BTreeMap<String, String> {
    let table_reads = project.pipeline.table_reads();
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for key in needed {
        let mut reads = project.reads.get(key).cloned().unwrap_or_default();
        let declared = project.pipeline.models[key]
            .dependencies
            .iter()
            .map(Target::key);
        for name in declared.chain(table_reads.get(key).into_iter().flatten().cloned()) {
            reads.insert(project.pipeline.resolve(&name).unwrap_or(name));
        }
        let expanded_elsewhere = project.pipeline.compiled_keys.contains(key)
            && global_token().is_match(&project.sql[key]);
        if (changed.contains(key) || !sql.contains_key(key)) && !expanded_elsewhere {
            let named = tables_named(&project.sql[key]);
            reads.retain(|r| !named.contains(&kumosql_core::names::fold(r)));
            if let Some(after) = sql.get(key) {
                let after = tables_named(after);
                reads.extend(
                    project
                        .pipeline
                        .models
                        .keys()
                        .filter(|k| after.contains(&kumosql_core::names::fold(k)))
                        .cloned(),
                );
            }
        }
        for read in reads {
            if read != *key {
                out.entry(read).or_insert_with(|| key.clone());
            }
        }
    }
    for read in &project.outside_reads {
        out.entry(read.clone())
            .or_insert_with(|| "an action only the compiled graph defines".to_string());
    }
    out
}

struct Effects {
    writes: BTreeSet<String>,
    routines: BTreeSet<String>,
}

fn name_key(project: &Project, name: &str) -> String {
    let cleaned = name.trim_matches('`').trim_matches('"');
    project.pipeline.resolve(cleaned).unwrap_or_else(|| {
        cleaned
            .split('.')
            .map(|p| p.trim_matches('`'))
            .collect::<Vec<_>>()
            .join(".")
            .to_lowercase()
    })
}

fn effects(project: &Project, key: &str) -> Option<Effects> {
    static LOAD: OnceLock<Regex> = OnceLock::new();
    static DROP: OnceLock<Regex> = OnceLock::new();
    static ROUTINE: OnceLock<Regex> = OnceLock::new();
    let load = re(
        &LOAD,
        r"(?i)\bLOAD\s+DATA\s+(?:OVERWRITE|INTO)\s+(?:TEMP(?:ORARY)?\s+TABLE\s+)?([`\w.\-]+)",
    );
    let drop = re(
        &DROP,
        r"(?i)\b(?:DROP|TRUNCATE)\s+(?:TABLE|VIEW|MATERIALIZED\s+VIEW|EXTERNAL\s+TABLE|SNAPSHOT\s+TABLE)?\s*(?:IF\s+EXISTS\s+)?([`\w.\-]+)",
    );
    let routine = re(
        &ROUTINE,
        r"(?i)\bCREATE\s+(?:OR\s+REPLACE\s+)?(?:TEMP(?:ORARY)?\s+)?(?:AGGREGATE\s+)?(?:TABLE\s+)?(?:FUNCTION|PROCEDURE)\s+(?:IF\s+NOT\s+EXISTS\s+)?([`\w.\-]+)",
    );
    let model = &project.pipeline.models[key];
    let texts: Vec<String> = if model.kind == ModelKind::Operations {
        vec![project.sql[key].clone()]
    } else {
        model
            .pre_operations
            .iter()
            .chain(&model.post_operations)
            .cloned()
            .collect()
    };
    let mut out = Effects {
        writes: BTreeSet::new(),
        routines: BTreeSet::new(),
    };
    for text in &texts {
        let analysis = kumosql_sql::analyse_script(text);
        if analysis
            .statements
            .iter()
            .any(|s| s.disposition == kumosql_sql::scripts::Disposition::Unknown)
        {
            return None;
        }
        for write in &analysis.writes {
            out.writes.insert(name_key(project, &write.table.dotted()));
        }
        for pattern in [load, drop] {
            for caps in pattern.captures_iter(text) {
                out.writes.insert(name_key(project, &caps[1]));
            }
        }
        for caps in routine.captures_iter(text) {
            let name = caps[1].trim_matches('`');
            out.routines
                .insert(name.rsplit('.').next().unwrap_or(name).to_lowercase());
        }
    }
    if out
        .writes
        .iter()
        .any(|w| global_token().is_match(w) || w.contains("__sqlx"))
    {
        return None; // a table named by a ${...} expression
    }
    out.writes.remove(key);
    Some(out)
}

fn needed(project: &Project, keep: &[String]) -> (BTreeSet<String>, BTreeMap<String, String>) {
    let pipeline = &project.pipeline;
    let table_reads = pipeline.table_reads();
    let side: BTreeMap<String, Option<Effects>> = pipeline
        .models
        .iter()
        .filter(|(_, m)| {
            m.kind == ModelKind::Operations
                || !m.pre_operations.is_empty()
                || !m.post_operations.is_empty()
        })
        .map(|(k, _)| (k.clone(), effects(project, k)))
        .collect();
    let mut needed: BTreeSet<String> = keep.iter().cloned().collect();
    let mut why: BTreeMap<String, String> = BTreeMap::new();
    loop {
        let mut stack: Vec<String> = needed.iter().cloned().collect();
        while let Some(key) = stack.pop() {
            for read in project.reads.get(&key).into_iter().flatten() {
                if needed.insert(read.clone()) {
                    stack.push(read.clone());
                }
            }
        }
        let mut names: BTreeSet<String> = needed.iter().map(|k| k.to_lowercase()).collect();
        names.extend(needed.iter().cloned());
        for key in &needed {
            names.extend(
                table_reads
                    .get(key)
                    .into_iter()
                    .flatten()
                    .map(|r| r.to_lowercase()),
            );
        }
        let words: BTreeSet<String> = needed
            .iter()
            .flat_map(|k| words_of(&project.sql[k]))
            .collect();
        let mut grew = false;
        for (key, effects) in &side {
            if needed.contains(key) {
                continue;
            }
            let reason = match effects {
                None => "what it writes is not known".to_string(),
                Some(e) => {
                    if let Some(w) = e
                        .writes
                        .iter()
                        .find(|w| names.contains(*w) || names.contains(&w.to_lowercase()))
                    {
                        format!("writes {w}, which a kept action reads")
                    } else if let Some(r) = e.routines.iter().find(|r| words.contains(*r)) {
                        format!("defines {r}, which a kept action calls")
                    } else {
                        continue;
                    }
                }
            };
            why.insert(key.clone(), reason);
            needed.insert(key.clone());
            grew = true;
        }
        if !grew {
            return (needed, why);
        }
    }
}

fn dependency_entries(project: &Project, key: &str) -> Vec<(String, BTreeSet<String>)> {
    let text = project.texts.get(key).cloned().unwrap_or_default();
    if config_block(&text).is_empty() {
        return Vec::new();
    }
    let config = config_of(&text);
    let mut by_name: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (other, model) in &project.pipeline.models {
        by_name
            .entry(model.target.name.to_lowercase())
            .or_default()
            .push(other.clone());
    }
    config
        .dependencies
        .iter()
        .map(|d| {
            let (entry, name) = match d {
                kumosql_sql::sqlx::SqlxDependency::Name(n) => {
                    (format!("\"{n}\""), n.to_lowercase())
                }
                kumosql_sql::sqlx::SqlxDependency::Target(t) => (
                    format!(
                        "{{name: \"{}\"{}}}",
                        t.name,
                        t.schema
                            .as_ref()
                            .map(|s| format!(", schema: \"{s}\""))
                            .unwrap_or_default()
                    ),
                    t.name.to_lowercase(),
                ),
                kumosql_sql::sqlx::SqlxDependency::Computed(c) => (c.clone(), String::new()),
            };
            (
                entry,
                by_name
                    .get(&name)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .collect(),
            )
        })
        .collect()
}

fn entry_name(entry: &str) -> String {
    static NAME: OnceLock<Regex> = OnceLock::new();
    if entry.trim_start().starts_with('{') {
        return re(&NAME, r#"name\s*:\s*["'`]([^"'`]*)["'`]"#)
            .captures(entry)
            .map(|c| c[1].to_lowercase())
            .unwrap_or_default();
    }
    entry
        .trim_matches(|c| c == '\'' || c == '"' || c == '`')
        .to_lowercase()
}

fn has_config_assertions(project: &Project, key: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"\bassertions\s*:").is_match(&config_block(
        project.texts.get(key).map(String::as_str).unwrap_or(""),
    ))
}

fn asserted_by_name<'a>(
    project: &Project,
    name: &str,
    among: impl IntoIterator<Item = &'a String>,
) -> BTreeSet<String> {
    among
        .into_iter()
        .filter(|key| {
            let model = &project.pipeline.models[*key];
            has_config_assertions(project, key)
                && Regex::new(&format!(
                    r"^(?:\w*_)?{}_assertions_\w+$",
                    regex::escape(&model.target.name.to_lowercase())
                ))
                .is_ok_and(|r| r.is_match(name))
        })
        .cloned()
        .collect()
}

fn inherited_dependencies(
    project: &Project,
    key: &str,
    folded: &BTreeSet<String>,
    final_keys: &BTreeSet<String>,
) -> Vec<String> {
    let own = dependency_entries(project, key);
    let have: BTreeSet<String> = own.iter().flat_map(|(_, k)| k.iter().cloned()).collect();
    let have_names: BTreeSet<String> = own.iter().map(|(e, _)| entry_name(e)).collect();
    let mut entries: Vec<String> = Vec::new();
    let mut seen = BTreeSet::new();
    let mut stack: Vec<String> = project
        .reads
        .get(key)
        .into_iter()
        .flatten()
        .filter(|r| folded.contains(*r))
        .cloned()
        .collect();
    while let Some(table) = stack.pop() {
        if !seen.insert(table.clone()) {
            continue;
        }
        for (entry, targets) in dependency_entries(project, &table) {
            if entries.contains(&entry) || have_names.contains(&entry_name(&entry)) {
                continue;
            }
            let named_elsewhere = !targets.is_empty()
                && targets.is_subset(final_keys)
                && targets.is_disjoint(&have)
                && !targets.contains(key);
            // a name the project defines elsewhere (JavaScript): it compiled before
            let defined_in_js = targets.is_empty()
                && asserted_by_name(project, &entry_name(&entry), folded.iter()).is_empty();
            if named_elsewhere || defined_in_js {
                entries.push(entry);
            }
        }
        stack.extend(
            project
                .reads
                .get(&table)
                .into_iter()
                .flatten()
                .filter(|r| folded.contains(*r))
                .cloned(),
        );
    }
    entries
}

// ---------------------------------------------------------------------------------- writing SQL back

fn ref_for(
    project: &Project,
    key: &str,
    names: &BTreeMap<String, Vec<String>>,
    added: &BTreeSet<String>,
) -> Option<String> {
    if let Some(text) = project.ref_text.get(key) {
        return Some(text.clone());
    }
    let model = project.pipeline.models.get(key);
    if model.is_none()
        && !project.pipeline.sources.contains_key(key)
        && !project.declarations.contains_key(key)
        && !added.contains(key)
    {
        return None;
    }
    let is_sqlx_project = project.files.keys().any(|p| p.ends_with(".sqlx"))
        || project
            .pipeline
            .models
            .values()
            .any(|m| m.path.as_deref().is_some_and(|p| p.ends_with(".sqlx")));
    if !is_sqlx_project
        || model
            .and_then(|m| m.path.as_deref())
            .is_some_and(|p| !p.ends_with(".sqlx"))
    {
        return None;
    }
    let parts: Vec<&str> = key.split('.').collect();
    let name = parts.last().copied().unwrap_or(key);
    let same_name: &[String] = names
        .get(&name.to_lowercase())
        .map_or(&[], |keys| keys.as_slice());
    if same_name.len() <= 1 || parts.len() < 2 {
        return Some(format!("${{ref(\"{name}\")}}"));
    }
    let schema = parts[parts.len() - 2];
    // Another table with this schema and name (in another project) is told apart by the project.
    let shares_schema = same_name.iter().any(|other| {
        let other_parts: Vec<&str> = other.split('.').collect();
        !other.eq_ignore_ascii_case(key)
            && other_parts.len() >= 2
            && other_parts[other_parts.len() - 2].eq_ignore_ascii_case(schema)
    });
    if shares_schema && parts.len() >= 3 {
        Some(format!(
            "${{ref(\"{}\", \"{schema}\", \"{name}\")}}",
            parts[parts.len() - 3]
        ))
    } else {
        Some(format!("${{ref(\"{schema}\", \"{name}\")}}"))
    }
}

fn written_sql(
    project: &Project,
    sql: &str,
    resolve: &dyn Fn(&str) -> Option<String>,
    names: &BTreeMap<String, Vec<String>>,
    added: &BTreeSet<String>,
) -> Result<String, String> {
    let mut query = crate::sqltools::query_or_error(sql)?;
    let ctes = cte_names(&query);
    let mut markers: Vec<(String, String)> = Vec::new();
    query.visit_tables_mut(&mut |factor, bound| {
        if bound {
            return;
        }
        let TableFactor::Table { name, .. } = factor else {
            return;
        };
        let dotted = name.dotted();
        if !dotted.contains('.') && ctes.contains(&dotted.to_lowercase()) {
            return;
        }
        let reference = match resolve(&dotted).and_then(|key| ref_for(project, &key, names, added))
        {
            Some(r) => r,
            None => {
                let parts = name.parts();
                if !parts.iter().any(|p| global_token().is_match(p)) {
                    return;
                }
                format!("`{}`", parts.join("."))
            }
        };
        let marker = format!("kumoref{}x", markers.len());
        markers.push((marker.clone(), reference));
        *name = ObjectName(vec![Ident::new(marker)]);
    });
    let mut text = print(&query);
    for (marker, reference) in &markers {
        let pattern = Regex::new(&format!(r"`?\b{marker}\b`?")).map_err(|e| e.to_string())?;
        text = pattern
            .replace_all(&text, regex::NoExpand(reference))
            .to_string();
    }
    Ok(
        kumosql_sql::unmask_tokens(&text, |t| project.tokens.get(t).map(String::as_str))
            .into_owned(),
    )
}

pub(crate) fn with_body(text: &str, sql: &str) -> String {
    static LEADING: OnceLock<Regex> = OnceLock::new();
    let leading = re(&LEADING, r"(?s)^(?:\s+|--[^\n]*(?:\n|$)|/\*.*?\*/)*");
    let sections = split_sqlx_sections(text).unwrap_or_default();
    let blocks = sections.iter().any(|s| s.is_block());
    let pieces: Vec<(bool, String)> = if sections.is_empty() {
        vec![(false, text.to_string())]
    } else {
        sections
            .into_iter()
            .map(|s| (s.is_block(), s.text))
            .collect()
    };
    let mut out = String::new();
    let mut placed = false;
    for (is_block, piece) in pieces {
        let lead = leading
            .find(&piece)
            .map(|m| m.as_str().to_string())
            .unwrap_or_default();
        if is_block || lead.len() == piece.len() {
            out.push_str(&piece);
        } else if !placed {
            out.push_str(&lead);
            out.push_str(sql.trim_end());
            out.push('\n');
            placed = true;
        } else {
            out.push_str(&lead);
        }
    }
    if !placed {
        if blocks {
            out.push_str("\n\n");
        }
        out.push_str(sql.trim_end());
        out.push('\n');
    }
    out
}

/// The config text with nested braces, brackets and strings blanked (same length), so top-level keys
/// can be found by position.
fn top_level(block: &str) -> String {
    let mut out = String::with_capacity(block.len());
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut escape = false;
    for c in block.chars() {
        let keep = match quote {
            Some(q) => {
                if escape {
                    escape = false;
                } else if c == '\\' {
                    escape = true;
                } else if c == q {
                    quote = None;
                }
                false
            }
            None => match c {
                '\'' | '"' | '`' => {
                    quote = Some(c);
                    depth <= 1
                }
                '{' | '[' => {
                    depth += 1;
                    depth <= 2
                }
                '}' | ']' => {
                    depth -= 1;
                    depth <= 1
                }
                _ => depth <= 1,
            },
        };
        if keep {
            out.push(c);
        } else {
            for _ in 0..c.len_utf8() {
                out.push(' ');
            }
        }
    }
    out
}

fn add_dependencies(block: &str, entries: &[String]) -> String {
    static DEPS: OnceLock<Regex> = OnceLock::new();
    let top = top_level(block);
    let added = entries.join(", ");
    let Some(found) = re(&DEPS, r"(?:^|[^\w$.])dependencies\s*:\s*").find(&top) else {
        let opening = block.find('{').unwrap_or(0);
        return format!(
            "{}\n  dependencies: [{added}],{}",
            &block[..=opening],
            &block[opening + 1..]
        );
    };
    let start = found.end();
    if block[start..].starts_with('[') {
        let bytes = block.as_bytes();
        let (mut depth, mut index, mut quote) = (0i32, start, 0u8);
        while index < bytes.len() {
            let c = bytes[index];
            if quote != 0 {
                if c == b'\\' {
                    index += 1;
                } else if c == quote {
                    quote = 0;
                }
            } else if matches!(c, b'\'' | b'"' | b'`') {
                quote = c;
            } else if c == b'[' {
                depth += 1;
            } else if c == b']' {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            index += 1;
        }
        let inner = block[start + 1..index].trim_end();
        let separator = if inner.trim().is_empty() {
            ""
        } else if inner.ends_with(',') {
            " "
        } else {
            ", "
        };
        return format!(
            "{}{inner}{separator}{added}{}",
            &block[..=start],
            &block[index..]
        );
    }
    let mut end = start;
    let top_bytes = top.as_bytes();
    while end < top_bytes.len() && !matches!(top_bytes[end], b',' | b'\n' | b'}') {
        end += 1;
    }
    format!(
        "{}[{}, {added}]{}",
        &block[..start],
        block[start..end].trim(),
        &block[end..]
    )
}

fn raw_config_value(config: &str, key: &str) -> Option<String> {
    let top = top_level(config);
    let pattern = Regex::new(&format!(r"(?:^|[^\w$.]){key}\s*:\s*")).ok()?;
    let found = pattern.find(&top)?;
    let mut end = found.end();
    let bytes = top.as_bytes();
    while end < bytes.len() && !matches!(bytes[end], b',' | b'\n' | b'}') {
        end += 1;
    }
    let value = config[found.end()..end].trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn new_file(
    project: &Project,
    name: &str,
    sql: &str,
    readers: &[String],
    table_type: &str,
) -> (String, String) {
    let first = readers.first().and_then(|r| project.pipeline.models.get(r));
    let first_path = first.and_then(|m| m.path.clone()).unwrap_or_else(|| {
        if project.files.is_empty() {
            "x.sql".into()
        } else {
            "definitions/x.sqlx".into()
        }
    });
    let directory = first_path
        .rsplit_once('/')
        .map(|(d, _)| d.to_string())
        .unwrap_or_default();
    let suffix = if first_path.ends_with(".sqlx") {
        ".sqlx"
    } else {
        ".sql"
    };
    let join = |file: String| {
        if directory.is_empty() {
            file
        } else {
            format!("{directory}/{file}")
        }
    };
    let path_taken = |candidate: &str| {
        project.files.contains_key(candidate)
            || project
                .pipeline
                .models
                .iter()
                .any(|(k, m)| m.path.as_deref().unwrap_or(&format!("{k}.sql")) == candidate)
    };
    let mut path = join(format!("{name}{suffix}"));
    let mut n = 2;
    while path_taken(&path) {
        path = join(format!("{name}_{n}{suffix}"));
        n += 1;
    }
    if suffix == ".sql" {
        return (path, format!("{}\n", sql.trim_end()));
    }
    let config = readers
        .first()
        .map(|r| config_block(project.texts.get(r).map(String::as_str).unwrap_or("")))
        .unwrap_or_default();
    let mut lines = vec![format!("  type: \"{table_type}\"")];
    for key in ["database", "schema"] {
        if let Some(value) = (!config.is_empty())
            .then(|| raw_config_value(&config, key))
            .flatten()
        {
            lines.push(format!("  {key}: {value}"));
        }
    }
    let mut tags: Vec<String> = Vec::new();
    for reader in readers {
        for tag in &project.pipeline.models[reader].tags {
            crate::util::push_unique(&mut tags, tag.clone());
        }
    }
    if !tags.is_empty() {
        lines.push(format!(
            "  tags: [{}]",
            tags.iter()
                .map(|t| format!("\"{}\"", t.replace('"', "\\\"")))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    (
        path,
        format!(
            "config {{\n{}\n}}\n\n{}\n",
            lines.join(",\n"),
            sql.trim_end()
        ),
    )
}

/// Complexity of a set of SQL queries: the structural score of each query, plus one per query.
pub fn project_score_sql(queries: impl IntoIterator<Item = impl AsRef<str>>) -> f64 {
    let mut count = 0usize;
    let sum: f64 = queries
        .into_iter()
        .map(|q| {
            count += 1;
            let sql = q.as_ref();
            kumosql_sql::complexity(sql)
                .map(|c| c.score)
                .unwrap_or_else(|_| crate::util::round_to(sql.len() as f64 / 40.0, 1))
        })
        .sum();
    crate::util::round_to(sum + count as f64, 2)
}

/// Complexity of a whole project: the structural score of every action's SQL, plus one per action.
pub fn project_score(pipeline: &Pipeline) -> f64 {
    project_score_sql(pipeline.models.values().map(|m| m.sql.as_str()))
}

/// Score the rendered queries of inline `(name, sqlx)` pairs, excluding declarations.
pub fn project_score_sqlx(
    models: impl IntoIterator<Item = (impl AsRef<str>, impl Into<String>)>,
) -> Result<f64, ReductionError> {
    let (_, pipeline) = crate::sqltools::named_sqlx(models).map_err(ReductionError)?;
    Ok(project_score(&pipeline))
}

fn is_model(pipeline: &Pipeline, key: &str) -> bool {
    kumosql_core::names::find(pipeline.models.keys().map(String::as_str), key).is_some()
}

fn sources_of(project: &Project, extra: &Map<String, Value>) -> Map<String, Value> {
    let pipeline = &project.pipeline;
    let mut out = Map::new();
    for key in pipeline.sources.keys() {
        if let Some(columns) = pipeline.source_schema.get(key).filter(|c| !c.is_empty()) {
            out.insert(key.clone(), json!({"columns": columns}));
        }
    }
    for (key, columns) in &pipeline.source_schema {
        if !is_model(pipeline, key) && !columns.is_empty() && same_table(&out, key).is_none() {
            out.insert(key.clone(), json!({"columns": columns}));
        }
    }
    // a caller's spec replaces the loaded one for the same table, however the two spell it
    for (key, spec) in extra {
        if let Some(existing) = same_table(&out, key) {
            out.remove(&existing);
        }
        out.insert(key.clone(), spec.clone());
    }
    out.into_iter()
        .filter(|(k, _)| !is_model(pipeline, k))
        .collect()
}

/// Add to the specs of the sources `read` (lower-case) the unique keys and NOT NULL columns the
/// project states about them, as `facts` (see [`crate::table_minimizer::MinimizeOptions::sources`]):
/// those of its enabled assertions, and with `declared` the unique keys of its declarations too.
/// What the caller's spec states already is not repeated, and a fact on a column that the spec
/// does not list is left out.
fn add_stated_facts(
    pipeline: &Pipeline,
    sources: &mut Map<String, Value>,
    read: &BTreeSet<String>,
    declared: bool,
) {
    let active = crate::assumed_facts::ActiveAssertionFacts::of(pipeline, &BTreeSet::new());
    let mut unique: BTreeSet<(String, Vec<String>)> = active.unique.into_keys().collect();
    if declared {
        for (table, keys) in &pipeline.source_unique_keys {
            for key in keys.iter().filter(|k| !k.is_empty()) {
                let mut key: Vec<String> = key.iter().map(|c| c.to_lowercase()).collect();
                key.sort();
                unique.insert((table.to_lowercase(), key));
            }
        }
    }
    let mut add = |table: &str, columns: &[String], key: bool| {
        if !read.contains(table) || is_model(pipeline, table) {
            return;
        }
        let name = match same_table(sources, table) {
            Some(name) => name,
            None => {
                let known = pipeline.sources.keys().map(String::as_str);
                match kumosql_core::names::find(known, table) {
                    Some(name) => {
                        sources.insert(name.to_string(), json!({}));
                        name.to_string()
                    }
                    None => return,
                }
            }
        };
        crate::table_minimizer::state_fact(&mut sources[&name], columns, key);
    };
    for (table, columns) in &unique {
        add(table, columns, true);
    }
    for (table, column) in active.not_null.keys() {
        add(table, std::slice::from_ref(column), false);
    }
    sources.retain(|_, spec| spec.as_object().is_none_or(|spec| !spec.is_empty()));
}

/// The key of `specs` that names the same table as `key` once case is ignored.
pub(crate) fn same_table(specs: &Map<String, Value>, key: &str) -> Option<String> {
    kumosql_core::names::find(specs.keys().map(String::as_str), key).map(str::to_string)
}

/// The output columns the analysis knows for a model, when it knows every one (a `*` it could
/// not expand leaves the list unknown rather than naming a column `*`).
fn columns_of(project: &Project, key: &str) -> Option<Vec<String>> {
    let columns = project.pipeline.output_columns(key);
    (!columns.is_empty() && !columns.iter().any(|c| c == "*")).then_some(columns)
}

// ---------------------------------------------------------------------------------- the reduction

/// Options of [`reduce_project`].
#[derive(Clone)]
pub struct ReduceOptions {
    /// Kept for compatibility: assertions over needed tables are always kept now (see
    /// [`ReduceOptions::assertions`]).
    pub keep_assertions: bool,
    /// What may be dropped: by default only an assertion that guards nothing a kept action reads;
    /// with [`AssertionMode::Strict`] none.
    pub assertions: AssertionMode,
    /// Let the reduction fold away an intermediate table whose config has inline `assertions`
    /// (`uniqueKey`, `nonNull`, `rowConditions`) by moving its checks: into the config of a table
    /// that stays and is proved to return the same rows on the columns each check reads, or else
    /// into new standalone `type: "assertion"` files over the folded table's own query (see
    /// [`ProjectReduction::migrated_assertions`]). Without it (the default) such a table goes
    /// only when a table that stays already states every one of its checks on proved-equal rows;
    /// otherwise it stays. Ignored with [`AssertionMode::Strict`], which keeps every such table.
    pub migrate_assertions: bool,
    /// Every surviving table must stay proved equal on the columns it keeps.
    pub strict: bool,
    /// `false`: only delete what the kept outputs do not need.
    pub rewrite: bool,
    /// Move repeated queries into a shared table.
    pub factor: bool,
    /// `view` or `table` for a new shared table.
    pub new_table_type: String,
    /// Columns (and keys) of declared sources, as the minimizer takes them. When a proof may rest
    /// on declared facts ([`Self::assume_assertions`], `admission.authorized_facts` or
    /// [`Self::fact_check_sql`]), what the project itself states about its sources is added.
    pub source_columns: Map<String, Value>,
    pub max_seconds: f64,
    /// A deterministic limit on the rewrite search, in units of prover work (see
    /// [`crate::table_minimizer::MinimizeOptions::work_budget`]). With a budget and a
    /// `max_seconds` the search does not reach, equal inputs give equal output: the same moves,
    /// the same patch. The final proof of the patch is not budgeted. `None` is no limit.
    pub work_budget: Option<u64>,
    /// A deterministic limit on the rewrite search counted in prover checks (candidate moves
    /// checked), over the whole search including any run it resumes (see
    /// [`crate::table_minimizer::MinimizeOptions::max_attempts`]). Unlike `work_budget` it
    /// makes resuming exact: a run stopped at `n` checks and resumed with a limit of `m` gives the
    /// patch of one run with a limit of `m`.
    pub max_attempts: Option<u64>,
    /// The most bytes of SQL one table may reach in the rewrite search and in the final proof of
    /// the patch (see [`crate::table_minimizer::MinimizeOptions::max_sql_bytes`]). `None` (the
    /// default) is [`crate::table_minimizer::MAX_SQL_CHARS`]. The value in effect is reported as
    /// [`ProjectReduction::max_sql_bytes`]; a value from 1 to
    /// [`crate::table_minimizer::MAX_SQL_BYTES_CEILING`] is accepted.
    pub max_sql_bytes: Option<usize>,
    /// A state file (see [`resume`]): when it exists the search continues from it, and the state
    /// the search ends in is written back to it. **A local side effect**: it creates or replaces
    /// this one file, and the file holds the SQL the search had reached. `None` writes nothing.
    pub resume: Option<std::path::PathBuf>,
    /// Remember proofs across runs (see [`kumosql_prover::ProofCache`]).
    pub proof_cache: Option<std::sync::Arc<kumosql_prover::ProofCache>>,
    /// Stop each prover call after this long (`None`, the default, is no limit). A call that is
    /// cut short is not a proof: the rewrite or kept output it was meant to prove stays unproved,
    /// and the reduction reports `timed_out`.
    pub timeout: Option<Duration>,
    pub progress: Option<std::sync::Arc<dyn Fn(&str) + Send + Sync>>,
    /// What a rewrite or a kept output may rest on beyond an unconditional proof (see
    /// [`crate::table_minimizer::MinimizeOptions::admission`]). The default admits only
    /// unconditional proofs.
    pub admission: kumosql_prover::admission::AdmissionPolicy,
    /// Admit execution assumptions (`--admit execution`, see
    /// [`crate::table_minimizer::MinimizeOptions::admit_execution`]): models whose only
    /// nondeterminism is stable-per-query calls (`CURRENT_DATE()`, `SESSION_USER()`, ...) may be
    /// rewritten, and kept outputs proved under
    /// [`kumosql_prover::volatile::STABLE_QUERY_ASSUMPTION`] list it. Off by default.
    pub admit_execution: bool,
    /// `--same-tie-breaking` (see
    /// [`crate::table_minimizer::MinimizeOptions::same_tie_breaking`]): tied rows are assumed to
    /// be broken alike, so an untouched tie-dependent window does not block an edit elsewhere.
    pub same_tie_breaking: bool,
    /// Also prove a rewrite, or a kept output, by congruence when the whole-query proof fails
    /// (see [`crate::table_minimizer::MinimizeOptions::congruence`]): the rewrite search, the
    /// final proof of the patch and [`verify::verify_states`] all try it. Off by default.
    pub congruence: bool,
    /// With `congruence`: state [`kumosql_prover::SHARED_CHOICE_ASSUMPTION`]. A proof resting on
    /// it is reported but refused by every admission policy.
    pub shared_choice: bool,
    /// Assume that the enabled assertions the reduction keeps pass. When some declared fact is
    /// stated by such an assertion, every declared fact that is not (a declaration alone, an
    /// assertion that is switched off or whose `disabled` is computed, one the reduction drops,
    /// one of [`ReduceOptions::withheld_facts`]) is left out of the search and the proofs may rest
    /// on the rest: `admission.authorized_facts` is set for the run. A proof that does is
    /// conditional, and the report names every assertion it assumed (`fact_dependencies`,
    /// `assumptions`). With `admission.authorized_facts` already set (the caller authorizes every
    /// declaration) this changes nothing. Off by default.
    pub assume_assertions: bool,
    /// Declared facts no proof may rest on under any policy (a contract records a failed check of
    /// each): they are left out of the search.
    pub withheld_facts: Vec<WithheldFact>,
    /// Attach to every assertion-backed fact of `fact_dependencies` the read-only query that
    /// finds a violation of it (`check_sql`). Nothing is run.
    pub fact_check_sql: bool,
    /// The output of `dataform compile --json` for the project. Its dependencies and
    /// declarations complete what the raw files name; the patch still edits the original `.sqlx`
    /// text, and `ProjectReduction::resolution` counts the actions it covered.
    pub compiled_graph: Option<Value>,
    /// The same output for the head of [`verify::verify_states`], which alone reads it
    /// ([`Self::compiled_graph`] is then the base's). With it, both sides are compared as their
    /// graphs compile them.
    pub head_compiled_graph: Option<Value>,
    /// Allow edits to generated files (see [`kumosql_pipeline::generated_files`]). By default a
    /// file whose header marks it as generated from a spec stays as written: it is never
    /// rewritten, deleted or folded away, and every table it reads is kept. Findings about it
    /// name the spec instead.
    pub include_generated: bool,
    /// The comment that marks a generated file (`None`: the default marker; an empty string
    /// turns detection off).
    pub generated_marker: Option<String>,
    /// How many header lines are searched for the marker (`None`: the default).
    pub generated_header_lines: Option<usize>,
    /// What usage exports, protected patterns, a saved keep-set and `--preview` add to the plain
    /// keep list (see [`keep_set`]). The keep name `auto` also keeps every action that only
    /// assertions read.
    pub keep_policy: keep_set::KeepPolicy,
    /// Moves the rewrite search must not take, by id (see [`crate::table_minimizer::move_id`])
    /// or by the text of the move. The search goes on without them and the result is proved as
    /// always; the report says which exclusions it met.
    pub exclude_moves: Vec<String>,
    /// Actions that stay exactly as written, and so does everything they read. Names or paths,
    /// as for the keep list.
    pub pin: Vec<String>,
    /// How the rewrite search weighs the axes of a move, which moves it refuses and how the moves
    /// are ranked (see [`crate::table_minimizer::RankingConfig`]). The default measures and ranks
    /// the moves and refuses none. Its `usage` is filled from the usage exports of
    /// [`ReduceOptions::keep_policy`].
    pub ranking: crate::table_minimizer::RankingConfig,
    /// Typed stand-in contracts (`kumosql/stand-in/v1`, see [`stand_in`]): a reader of a
    /// contract's `stand_in` table that complies with it is rewritten to read its `canonical`
    /// table through `column_map`, so a stand-in no kept output reads any more is dropped with
    /// whatever only it reads. The rewrite rests on the contract, a `data` assumption: it is
    /// applied only when [`ReduceOptions::admission`] authorizes data assumptions
    /// (`authorized_facts`, `--admit data`) and otherwise refused with the contract's check SQL.
    /// Applies to project files ([`reduce_files`], [`reduce_project`], [`reduce_sqlx`]), to
    /// [`verify::verify_states`] and to the `reduce` steps of [`stack::apply_plan`], whose final
    /// proof rests on the contracts the steps applied (see [`stack::StandInContracts`]).
    pub stand_ins: Vec<StandInContract>,
    /// One wall-clock deadline for the whole operation (`--max-seconds` of `plan-refactor` and
    /// `apply-plan`). Every prover call runs under it ([`kumosql_prover::deadline::scope`]: a call
    /// still running when it passes stops and answers "not proved", never a proof), each
    /// reduction's rewrite search gets only the time left (with no one-second floor), and
    /// [`plan_refactor`] and [`stack::apply_plan`] check it between stages and steps, skip the
    /// ones it leaves no time for and say so. `None` (the default) is no overall deadline:
    /// [`ReduceOptions::max_seconds`] still bounds each reduction's search.
    pub deadline: Option<Instant>,
}

impl ReduceOptions {
    /// The time left before [`ReduceOptions::deadline`]; `None` without one.
    pub fn remaining(&self) -> Option<Duration> {
        self.deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }

    /// Whether [`ReduceOptions::deadline`] has passed.
    pub fn budget_exhausted(&self) -> bool {
        self.remaining().is_some_and(|left| left.is_zero())
    }

    /// Install the deadline for the prover calls made on this thread until the scope is dropped
    /// (a no-op without a deadline; an outer, earlier deadline stays in force).
    pub(crate) fn deadline_scope(&self) -> kumosql_prover::deadline::Scope {
        kumosql_prover::deadline::scope(self.remaining())
    }
}

impl Default for ReduceOptions {
    fn default() -> Self {
        ReduceOptions {
            keep_assertions: false,
            assertions: AssertionMode::default(),
            migrate_assertions: false,
            strict: false,
            rewrite: true,
            factor: true,
            new_table_type: "view".into(),
            source_columns: Map::new(),
            max_seconds: 300.0,
            work_budget: None,
            max_attempts: None,
            max_sql_bytes: None,
            resume: None,
            proof_cache: None,
            timeout: None,
            progress: None,
            admission: Default::default(),
            admit_execution: false,
            same_tie_breaking: false,
            congruence: false,
            shared_choice: false,
            assume_assertions: false,
            withheld_facts: Vec::new(),
            fact_check_sql: false,
            compiled_graph: None,
            head_compiled_graph: None,
            include_generated: false,
            generated_marker: None,
            generated_header_lines: None,
            keep_policy: keep_set::KeepPolicy::default(),
            exclude_moves: Vec::new(),
            pin: Vec::new(),
            ranking: Default::default(),
            stand_ins: Vec::new(),
            deadline: None,
        }
    }
}

impl Plan {
    /// The options of a [`verify_tables`] proof over this plan's tables: its facts, admission and
    /// proof routes, and no search setting. `after_keys` are the actions of the state checked.
    /// Every [`MinimizeOptions`] field is listed: a new one does not compile until it is placed.
    fn check_options(
        &self,
        after_keys: &BTreeSet<String>,
        timeout: Option<Duration>,
    ) -> MinimizeOptions {
        MinimizeOptions {
            sources: self.sources.clone(),
            dialect: None,
            max_seconds: None,
            max_steps: None,
            work_budget: None,
            max_attempts: None,
            max_sql_bytes: Some(self.max_sql_bytes),
            resume: None,
            proof_cache: self.cache.clone(),
            fixed: self
                .fixed
                .iter()
                .filter(|(k, _)| after_keys.contains(*k))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            incremental: Vec::new(),
            checked: self
                .checked
                .iter()
                .filter(|c| after_keys.contains(*c))
                .cloned()
                .collect(),
            keep_columns: BTreeMap::new(),
            factor: false,
            lower_score_only: false,
            timeout,
            progress: None,
            admission: self.admission,
            congruence: self.congruence,
            shared_choice: self.shared_choice,
            admit_execution: self.admit_execution,
            same_tie_breaking: self.same_tie_breaking,
            exclude_moves: Vec::new(),
            ranking: None,
        }
    }
}

struct Plan {
    kept: Vec<String>,
    needed: BTreeSet<String>,
    protected: Vec<String>,
    fixed_why: BTreeMap<String, String>,
    operation_why: BTreeMap<String, String>,
    dropped_assertions: Vec<Value>,
    retained_assertions: Vec<Value>,
    assertion_mode: AssertionMode,
    facts: Vec<assertions::DeclaredFact>,
    /// Declared facts left out of the search, with the reason (`table: fact`).
    stripped_facts: BTreeMap<String, assertions::Withheld>,
    /// What the proofs may rest on: the authorization and the facts assumed by an assertion.
    fact_admission: assertions::FactAdmission,
    tables: Vec<(String, String)>,
    fixed: BTreeMap<String, Option<Vec<String>>>,
    checked: Vec<String>,
    keep_columns: BTreeMap<String, Vec<String>>,
    sources: Map<String, Value>,
    /// Where the columns of the tables the search reads without rewriting came from.
    column_sources: crate::column_origins::ColumnSources,
    admission: kumosql_prover::admission::AdmissionPolicy,
    admit_execution: bool,
    same_tie_breaking: bool,
    congruence: bool,
    shared_choice: bool,
    cache: Option<std::sync::Arc<kumosql_prover::ProofCache>>,
    /// The cap on one table's SQL, in bytes.
    max_sql_bytes: usize,
    /// Files left as written because a header marks them as generated (empty with
    /// `include_generated`).
    generated_paths: BTreeSet<String>,
    /// Every generated file of the project, for the report.
    generated: Vec<kumosql_pipeline::generated_files::GeneratedFile>,
    /// The keep-set and what named each root (see [`keep_set`]).
    derived: keep_set::Derived,
    keep_policy: keep_set::KeepPolicy,
    /// Actions the caller pinned.
    pinned: Vec<String>,
    /// Tables with inline assertions the search may remove, with their checks (see
    /// [`migration`]).
    config_candidates: BTreeMap<String, Vec<migration::Check>>,
    /// Per candidate, the needed tables whose own config already states every one of its checks.
    subsuming: BTreeMap<String, Vec<String>>,
    /// Per candidate, its `retained_assertions` entry should it stay.
    deferred_retained: BTreeMap<String, Value>,
    migrate_assertions: bool,
    /// What became of the candidates the search removed (set after the search).
    settlement: migration::Settlement,
}

/// The smallest project found that still produces every kept output, as a proved patch. Reads the
/// project folder; writes nothing.
pub fn reduce_project(
    root: &Path,
    keep: &[String],
    options: &ReduceOptions,
) -> Result<ProjectReduction, ReductionError> {
    let files = crate::shared_models::read_project_files(root);
    if files.is_empty() {
        return Err(ReductionError(format!(
            "no Dataform files in {}",
            kumosql_core::fs_paths::display_path(root)
        )));
    }
    reduce_files(files, keep, options)
}

/// The refusals the stand-in pass gives `contracts` over `files` (the `stand_in_checks` entries
/// a `reduce` with the same contracts and `options` reports): `{contract, stand_in, canonical,
/// status, reasons: [{code, detail}], sql, reader?, file?, ...}`. Nothing is rewritten, proved or
/// written; `pipeline`, when given, is `files` already loaded.
pub fn stand_in_refusals(
    files: BTreeMap<String, String>,
    pipeline: Option<Pipeline>,
    contracts: &[StandInContract],
    options: &ReduceOptions,
) -> Result<Vec<Value>, ReductionError> {
    let project = load_project_as(files, pipeline, options)?;
    Ok(stand_in::run(&project, contracts, options).checks)
}

/// [`reduce_project`] on the project's files held in memory.
pub fn reduce_files(
    files: BTreeMap<String, String>,
    keep: &[String],
    options: &ReduceOptions,
) -> Result<ProjectReduction, ReductionError> {
    let started = Instant::now();
    let project = load_project_as(files, None, options)?;
    run_reduction(&project, keep, options, started, false)
}

/// Reduce inline `(name, sqlx)` pairs, including plain SQL bodies and declarations.
/// Names supply virtual `definitions/<name>.sqlx` paths. SQLX config can override the
/// target name used by `keep`. The patch is reloaded and verified entirely in memory.
pub fn reduce_sqlx(
    models: impl IntoIterator<Item = (impl AsRef<str>, impl Into<String>)>,
    keep: &[impl AsRef<str>],
    options: &ReduceOptions,
) -> Result<ProjectReduction, ReductionError> {
    let started = Instant::now();
    let (files, pipeline) = crate::sqltools::named_sqlx(models).map_err(ReductionError)?;
    let project = load_project(files, Some(pipeline))?;
    let keep: Vec<_> = keep.iter().map(|name| name.as_ref().to_owned()).collect();
    run_reduction(&project, &keep, options, started, false)
}

/// [`reduce_project`] on an already loaded [`Pipeline`] (no on-disk `.sqlx` file map required).
pub fn reduce_pipeline(
    pipeline: &Pipeline,
    keep: &[String],
    options: &ReduceOptions,
) -> Result<ProjectReduction, ReductionError> {
    let started = Instant::now();
    let project = load_project_from_pipeline(pipeline);
    run_reduction(&project, keep, options, started, true)
}

/// Reduce plain `(name, sql)` models around `keep` with an optional
/// [`kumosql_pipeline::SourceSchema`], without Dataform `.sqlx` file maps.
pub fn reduce_queries(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    keep: &[String],
    source_schema: Option<kumosql_pipeline::SourceSchema>,
    options: &ReduceOptions,
) -> Result<ProjectReduction, ReductionError> {
    let pipeline = Pipeline::from_queries(models, source_schema);
    reduce_pipeline(&pipeline, keep, options)
}

/// The ranking options of a run: the caller's, plus the tables the usage exports name.
fn ranking_config(options: &ReduceOptions) -> crate::table_minimizer::RankingConfig {
    let mut config = options.ranking.clone();
    config.usage = options
        .keep_policy
        .usage
        .iter()
        .map(|u| u.table.clone())
        .collect();
    config
}

fn run_reduction(
    project: &Project,
    keep: &[String],
    options: &ReduceOptions,
    started: Instant,
    in_memory_pipeline: bool,
) -> Result<ProjectReduction, ReductionError> {
    let _budget = options.deadline_scope();
    if options.stand_ins.is_empty() {
        return reduce_state(project, keep, options, started, in_memory_pipeline);
    }
    if in_memory_pipeline {
        let mut result = reduce_state(project, keep, options, started, true)?;
        result.notes.push(
            "stand-in contracts rewrite project files: this in-memory pipeline was reduced without them"
                .into(),
        );
        return Ok(result);
    }
    let pass = stand_in::run(project, &options.stand_ins, options);
    if !pass.changed() {
        let mut result = reduce_state(project, keep, options, started, false)?;
        result.stand_in_checks = pass.checks;
        return Ok(result);
    }
    let rewritten = stand_in::load_rewritten(&pass, options)?;
    let mut result = reduce_state(&rewritten, keep, options, started, false)?;
    stand_in::finish(project, &rewritten, &pass, options, &mut result);
    Ok(result)
}

fn reduce_state(
    project: &Project,
    keep: &[String],
    options: &ReduceOptions,
    started: Instant,
    in_memory_pipeline: bool,
) -> Result<ProjectReduction, ReductionError> {
    let cache_before = options
        .proof_cache
        .as_ref()
        .map(|cache| cache.stats())
        .unwrap_or(kumosql_prover::CacheStats {
            lookups: 0,
            hits: 0,
            misses: 0,
            stored: 0,
        });
    let mut plan = plan(project, keep, options)?;
    if let Some(progress) = &options.progress {
        progress(&format!(
            "{} of {} actions are needed; {} stay as written",
            plan.needed.len(),
            project.pipeline.models.len(),
            plan.fixed.len()
        ));
    }
    let mut notes = Vec::new();
    if let Some(what) = project.pipeline.unknown_reads() {
        notes.push(format!(
            "{what} was not evaluated, so it may read any table: nothing is removed or \
             rewritten; supply a compiled graph (--compiled) to reduce this project"
        ));
    }
    let named = plan.column_sources.compiled + plan.column_sources.inferred;
    if named > 0 {
        notes.push(format!(
            "{named} table(s) the search reads had no declared columns: their column names came \
             from the compiled graph or the project's SQL (names only: no key or NOT NULL column \
             was taken from them), and the proofs assume each list is complete"
        ));
    }
    let mut minimized: Option<TableMinimization> = None;
    let mut saved = match &options.resume {
        Some(path) if options.rewrite => resume::load(path)?,
        _ => None,
    };
    let resumed = saved.is_some();
    // A table with inline assertions the search removed and whose checks could not be settled is
    // pinned again, and the search runs once more: each round pins at least one more table.
    let mut searching = options.rewrite;
    while searching {
        // every field of both structs is listed: a new one does not compile until it is placed
        let ReduceOptions {
            keep_assertions: _,
            assertions: _,
            migrate_assertions: _,
            strict: _,
            rewrite: _,
            factor,
            new_table_type: _,
            source_columns: _,
            max_seconds: _, // `search_seconds`
            work_budget,
            max_attempts,
            max_sql_bytes: _, // `plan`
            resume: _,        // loaded above
            proof_cache,
            timeout,
            progress,
            admission: _,         // `plan`
            admit_execution: _,   // `plan`
            congruence: _,        // `plan`
            shared_choice: _,     // `plan`
            same_tie_breaking: _, // `plan`
            assume_assertions: _,
            withheld_facts: _,
            fact_check_sql: _,
            compiled_graph: _,
            head_compiled_graph: _, // only `verify` reads it
            include_generated: _,
            generated_marker: _,
            generated_header_lines: _,
            keep_policy: _, // `ranking_config`
            exclude_moves,
            pin: _,
            ranking: _, // `ranking_config`
            stand_ins: _,
            deadline: _, // `search_seconds`
        } = options;
        let minimize = MinimizeOptions {
            sources: plan.sources.clone(),
            dialect: None,
            max_seconds: Some(search_seconds(options, started)),
            max_steps: None,
            work_budget: *work_budget,
            max_attempts: *max_attempts,
            max_sql_bytes: Some(plan.max_sql_bytes),
            resume: saved.take(),
            proof_cache: proof_cache.clone(),
            fixed: plan.fixed.clone(),
            incremental: Vec::new(),
            checked: plan.checked.clone(),
            keep_columns: plan.keep_columns.clone(),
            factor: *factor,
            lower_score_only: true,
            timeout: *timeout,
            progress: progress.clone(),
            admission: plan.admission,
            congruence: plan.congruence,
            shared_choice: plan.shared_choice,
            admit_execution: plan.admit_execution,
            same_tie_breaking: plan.same_tie_breaking,
            exclude_moves: exclude_moves.clone(),
            ranking: Some(std::sync::Arc::new(ranking_config(options))),
        };
        minimized = None;
        plan.settlement = migration::Settlement::default();
        let result = if options.keep_policy.preview && !resumed {
            crate::table_minimizer::preview_plan(&plan.tables, &plan.protected, &minimize)
        } else {
            minimize_tables(&plan.tables, &plan.protected, &minimize)
        };
        match result {
            Ok(m) => minimized = Some(m),
            Err(error) => {
                notes.push(format!("queries were not rewritten: {error}"));
                break;
            }
        }
        let Some(m) = &minimized else { break };
        if options.keep_policy.preview {
            searching = false;
            continue;
        }
        let after: Vec<(String, String)> = m
            .tables
            .iter()
            .filter(|(k, _)| plan.needed.contains(*k) || m.added.contains(*k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let settlement = migration::settle(project, &plan, &after, &m.moves, options.timeout);
        if settlement.refused.is_empty() {
            plan.settlement = settlement;
            searching = false;
            continue;
        }
        for key in &settlement.refused {
            plan.config_candidates.remove(key);
            if !plan.protected.contains(key) {
                plan.protected.push(key.clone());
            }
        }
        notes.push(format!(
            "{} stayed: its inline assertions could not be {} (no table that stays is proved to \
             return its rows{}); the search ran again with it kept",
            settlement.refused.join(", "),
            if plan.migrate_assertions {
                "migrated"
            } else {
                "settled"
            },
            if plan.migrate_assertions {
                ", and no standalone assertion over its query re-proved"
            } else {
                " and states its checks; see --migrate-assertions"
            }
        ));
    }
    if let (Some(path), Some(m)) = (&options.resume, &minimized) {
        resume::save(path, &m.search)?;
    }
    let (mut result, mut final_sql, added) = build_with_state(
        project,
        &plan,
        minimized.as_ref(),
        &options.new_table_type,
        &notes,
        options.keep_policy.preview,
    );
    if options.keep_policy.preview {
        // plan only: nothing was proved and no patch is offered
        result.files.clear();
        result.changed.clear();
        result.proofs.clear();
        result.checks.clear();
        result.score_after = result.score_before;
        result.verified = false;
        result.actions_after =
            (result.actions_before + added.len()).saturating_sub(result.removed.len());
        result.notes.push(
            "preview: deletions and folds are planned, not proved; nothing is patched".into(),
        );
        result.seconds = started.elapsed().as_secs_f64();
        return Ok(result);
    }
    if in_memory_pipeline {
        verify_pipeline(
            project,
            &mut result,
            &plan,
            &final_sql,
            &added,
            options.timeout,
        );
    } else {
        verify(project, &mut result, &plan, options.timeout);
    }
    if !result.verified && minimized.as_ref().is_some_and(|m| !m.moves.is_empty()) {
        let timed_out_before = result.timed_out;
        // without the moves every table with inline assertions stays
        plan.settlement = migration::Settlement::default();
        let (rebuilt, rebuilt_sql, added) =
            build_with_state(project, &plan, None, &options.new_table_type, &notes, false);
        result = rebuilt;
        if in_memory_pipeline {
            verify_pipeline(
                project,
                &mut result,
                &plan,
                &rebuilt_sql,
                &added,
                options.timeout,
            );
        } else {
            verify(project, &mut result, &plan, options.timeout);
        }
        result.timed_out |= timed_out_before;
        final_sql = if let (true, Some(m)) = (result.verified, minimized.as_ref()) {
            // the removals prove on their own: add back every rewrite that proves with them
            let (best, sql) = salvage::keep_proven_rewrites(
                project,
                &mut plan,
                m,
                (result, rebuilt_sql),
                &options.new_table_type,
                &notes,
                options.timeout,
                in_memory_pipeline,
            );
            result = best;
            sql
        } else {
            result
                .notes
                .push("the rewritten queries did not re-prove after writing them back".into());
            rebuilt_sql
        };
    }
    refuse_removed_reads(project, &plan, &final_sql, &mut result);
    // the rejected moves start from the search's answer, so only when that answer is the patch
    if let Some(m) = minimized
        .as_ref()
        .filter(|_| result.verified && result.unproven.is_empty())
    {
        salvage::offer_rejected_moves(
            project,
            &mut plan,
            m,
            &mut result,
            &options.new_table_type,
            &notes,
            options.timeout,
            in_memory_pipeline,
        );
    }
    if let (true, Some(limit)) = (result.timed_out, options.timeout) {
        result.notes.push(format!(
            "at least one proof attempt reached the {} ms time limit and counted as not proved",
            limit.as_millis()
        ));
    }
    if options.budget_exhausted() {
        result.timed_out = true;
        result.notes.push(
            "the overall time budget (--max-seconds) ran out during this reduction: a proof cut short counts as not proved"
                .into(),
        );
    }
    if let (true, Some(budget)) = (result.timed_out, options.work_budget) {
        result.notes.push(format!(
            "at least one proof attempt reached the work budget of {budget} units and counted as not proved"
        ));
    }
    result.work_budget = options.work_budget;
    result.max_attempts = options.max_attempts;
    result.resume = options
        .resume
        .as_ref()
        .zip(minimized.as_ref())
        .map(|(_, m)| json!({"resumed": resumed, "complete": m.search.complete()}));
    result.work_units = minimized.as_ref().map_or(0, |m| m.work_units);
    result.proof_cache = options
        .proof_cache
        .as_ref()
        .map(|cache| cache.stats().since(&cache_before));
    result.seconds = started.elapsed().as_secs_f64();
    Ok(result)
}

/// The seconds the rewrite search may take: what is left of [`ReduceOptions::max_seconds`]
/// (at least one second), and never more than is left before [`ReduceOptions::deadline`].
fn search_seconds(options: &ReduceOptions, started: Instant) -> f64 {
    let left = (options.max_seconds - started.elapsed().as_secs_f64()).max(1.0);
    match options.remaining() {
        Some(budget) => left.min(budget.as_secs_f64()),
        None => left,
    }
}

fn plan(
    project: &Project,
    keep: &[String],
    options: &ReduceOptions,
) -> Result<Plan, ReductionError> {
    plan_in(project, keep, options, None)
}

/// [`plan`] for proving another state of the project: `head_assertions` are the assertions
/// enabled in that state, and a fact is assumed only when one of them states it.
fn plan_in(
    project: &Project,
    keep: &[String],
    options: &ReduceOptions,
    head_assertions: Option<&BTreeSet<String>>,
) -> Result<Plan, ReductionError> {
    let models = &project.pipeline.models;
    let max_sql_bytes =
        effective_max_sql_bytes(options.max_sql_bytes).map_err(|e| ReductionError(e.0))?;
    let inputs = keep_set::Inputs {
        pipeline: &project.pipeline,
        reads: &project.reads,
        js_words: &project.js_words,
    };
    let derived = keep_set::derive(
        &inputs,
        keep,
        &options.keep_policy,
        &|names| resolve_keep(&project.pipeline, names),
        &|roots| needed(project, roots).0,
    )?;
    let kept = derived.kept.clone();
    let mut leave = generated_to_leave(project, options);
    let pinned = pinned_to_leave(project, options)?;
    let pinned_keys: Vec<String> = pinned.keys().cloned().collect();
    for (key, why) in pinned {
        leave.insert(key, why);
    }
    let generated_paths: BTreeSet<String> = if options.include_generated {
        BTreeSet::new()
    } else {
        project
            .pipeline
            .generated_files
            .iter()
            .map(|g| g.file.clone())
            .collect()
    };
    let generated = project.pipeline.generated_files.clone();
    // a generated file stays as written, so everything it reads stays too, as does everything an
    // action only the compiled graph lists reads
    let outside: Vec<String> = project
        .outside_reads
        .iter()
        .filter(|k| models.contains_key(*k))
        .cloned()
        .collect();
    // Something not evaluated may read any table and stand for any SQL, so nothing is removed or
    // rewritten. A verification (`head_assertions`) reports the outputs it reaches instead.
    let unknown_reads = head_assertions
        .is_none()
        .then(|| project.pipeline.unknown_reads())
        .flatten();
    if let Some(what) = &unknown_reads {
        for key in models.keys() {
            leave.insert(
                key.clone(),
                format!("{what} was not evaluated and may read it"),
            );
        }
    }
    let roots: Vec<String> = kept
        .iter()
        .chain(leave.keys())
        .chain(&outside)
        .cloned()
        .collect();
    let strict_assertions = options.assertions == AssertionMode::Strict;
    let table_reads = project.pipeline.table_reads();
    let reads_of = |key: &str| -> BTreeSet<String> {
        let mut reads = table_reads.get(key).cloned().unwrap_or_default();
        reads.extend(project.reads.get(key).cloned().unwrap_or_default());
        reads
    };
    let is_assertion = |key: &str| {
        models
            .get(key)
            .is_some_and(|m| m.kind == ModelKind::Assertion)
    };
    // An assertion that guards a table a kept action reads stays, and so does everything it
    // reads; that can bring in more kept tables, so repeat until nothing more is kept.
    let mut guarding: BTreeSet<String> = BTreeSet::new();
    let unit_tests = unit_tests(project);
    let (mut needed, mut operation_why);
    loop {
        let mut all: Vec<String> = roots.clone();
        all.extend(guarding.iter().cloned());
        if strict_assertions {
            // every table with assertions in its config stays too
            all.extend(
                models
                    .keys()
                    .filter(|k| has_config_assertions(project, k))
                    .cloned(),
            );
        }
        (needed, operation_why) = self::needed(project, &all);
        let set = assertions::read_set(&needed, &is_assertion, &reads_of);
        let before = guarding.len();
        for (key, model) in models {
            if model.kind != ModelKind::Assertion || needed.contains(key) {
                continue;
            }
            if strict_assertions || !assertions::guards(&reads_of(key), &set).is_empty() {
                guarding.insert(key.clone());
            }
        }
        // the unit test of a table that stays, stays with it
        for (key, table) in &unit_tests {
            if needed.contains(table) {
                guarding.insert(key.clone());
            }
        }
        if guarding.len() == before {
            break;
        }
    }
    let mut fixed_why: BTreeMap<String, String> = needed
        .iter()
        .map(|k| (k.clone(), fixed_reason(project, &leave, k)))
        .filter(|(_, v)| !v.is_empty())
        .collect();
    let mut protected: Vec<String> = kept
        .iter()
        .filter(|k| !fixed_why.contains_key(*k))
        .cloned()
        .collect();
    let stable: BTreeSet<String> = kept
        .iter()
        .cloned()
        .chain(
            needed
                .iter()
                .filter(|k| fixed_why.contains_key(*k))
                .cloned(),
        )
        .collect();
    // the declared keys and NOT NULL columns a proof may rest on, and who supplies each
    let mut sources = sources_of(project, &options.source_columns);
    let declared_admitted = options.admission.authorized_facts || options.fact_check_sql;
    if options.assume_assertions || declared_admitted {
        let read: BTreeSet<String> = assertions::read_set(&needed, &is_assertion, &reads_of)
            .into_keys()
            .collect();
        add_stated_facts(&project.pipeline, &mut sources, &read, declared_admitted);
    }
    let facts = assertions::declared_facts(&project.pipeline, &sources);
    let retained_keys: BTreeSet<String> =
        needed.iter().filter(|k| is_assertion(k)).cloned().collect();
    let mut stripped: BTreeMap<String, assertions::Withheld> =
        assertions::strip_unbacked(&mut sources, &facts, &retained_keys)
            .into_iter()
            .map(|f| (f, assertions::Withheld::NoRunningAssertion))
            .collect();
    // a fact a contract records as violated is never a premise, whatever the policy
    for f in assertions::strip_where(&mut sources, &facts, |f| {
        let (key, columns) = f.columns();
        !stripped.contains_key(&f.key())
            && options
                .withheld_facts
                .iter()
                .any(|w| w.matches(&f.table, key, &columns))
    }) {
        stripped.insert(f, assertions::Withheld::FailedObservation);
    }
    let mut admission = options.admission;
    let mut fact_admission = assertions::FactAdmission {
        requested: options.assume_assertions,
        check_sql: options.fact_check_sql,
        ..Default::default()
    };
    if options.assume_assertions && !admission.authorized_facts {
        // an assertion backs a fact when it stays, runs, and (for another state) runs there too
        let backs = |f: &assertions::DeclaredFact, a: &String| {
            retained_keys.contains(a)
                && !f.weaker.contains(a)
                && head_assertions.is_none_or(|head| head.contains(a))
        };
        let assumed: BTreeSet<String> = facts
            .iter()
            .filter(|f| {
                !stripped.contains_key(&f.key()) && f.assertions.iter().any(|a| backs(f, a))
            })
            .map(assertions::DeclaredFact::key)
            .collect();
        if !assumed.is_empty() {
            for f in &facts {
                let key = f.key();
                if stripped.contains_key(&key) || assumed.contains(&key) {
                    continue;
                }
                let why = if f.declaration_only() {
                    assertions::Withheld::DeclarationOnly
                } else if f
                    .assertions
                    .iter()
                    .any(|a| retained_keys.contains(a) && !f.weaker.contains(a))
                {
                    assertions::Withheld::AssertionNotInHead
                } else {
                    assertions::Withheld::WeakerCheck
                };
                for removed in
                    assertions::strip_where(&mut sources, std::slice::from_ref(f), |_| true)
                {
                    stripped.insert(removed, why);
                }
            }
            admission.authorized_facts = true;
            fact_admission.assumed = assumed;
        }
    }
    fact_admission.authorized = admission.authorized_facts;
    let fact_tables: BTreeSet<String> = sources
        .iter()
        .filter(|(_, spec)| {
            ["key", "not_null", "facts"]
                .iter()
                .any(|member| spec.get(*member).is_some())
        })
        .map(|(k, _)| k.to_lowercase())
        .collect();
    // Tables the search reads without rewriting get the columns the project knows when no schema
    // declares them: names only, never keys or NOT NULL (see `column_origins`). Added after the
    // facts above, so a name list can never supply one.
    let mut column_sources = {
        let known = crate::column_origins::known_columns(&project.pipeline, false);
        let table_reads = project.pipeline.table_reads();
        let mut read_tables: BTreeSet<String> = BTreeSet::new();
        for key in &needed {
            for table in table_reads.get(key).into_iter().flatten() {
                let table = project
                    .pipeline
                    .resolve(table)
                    .unwrap_or_else(|| table.clone());
                if !project.pipeline.models.contains_key(&table) {
                    read_tables.insert(table);
                }
            }
        }
        crate::column_origins::complete_sources(&mut sources, &read_tables, &known)
    };
    let set = assertions::read_set(&needed, &is_assertion, &reads_of);
    let mut dropped_assertions = Vec::new();
    let mut retained_assertions = Vec::new();
    for (key, model) in models {
        if model.kind != ModelKind::Assertion {
            continue;
        }
        let path = patch_path(project, key, model.path.as_deref());
        let checks = reads_of(key);
        if !needed.contains(key) {
            let (why, code) = assertions::drop_reason(&checks);
            let tables: Vec<String> = checks.iter().map(|t| t.to_lowercase()).collect();
            dropped_assertions.push(json!({
                "model": key, "path": path, "why": why, "code": code, "checks": tables,
            }));
            continue;
        }
        let mut kept_by = assertions::guards(&checks, &set);
        if strict_assertions {
            kept_by.push(assertions::Dependency::Strict);
        }
        let named: Vec<String> = if kept.contains(key) {
            Vec::new()
        } else {
            needed
                .iter()
                .filter(|n| {
                    !is_assertion(n) && project.reads.get(*n).is_some_and(|r| r.contains(key))
                })
                .cloned()
                .collect()
        };
        if kept.contains(key) || !named.is_empty() || kept_by.is_empty() {
            kept_by.push(assertions::Dependency::Named { read_by: named });
        }
        let supplies: Vec<assertions::Dependency> = facts
            .iter()
            .filter(|f| f.assertions.contains(key))
            .map(|f| assertions::Dependency::SuppliesFact {
                table: f.table.clone(),
                fact: f.fact.clone(),
            })
            .collect();
        let touches_facts = !supplies.is_empty()
            || checks
                .iter()
                .any(|t| fact_tables.contains(&t.to_lowercase()));
        kept_by.extend(supplies);
        kept_by.sort();
        kept_by.dedup();
        let reads = project.reads.get(key).cloned().unwrap_or_default();
        let handling = if !fixed_why.contains_key(key) && !kept.contains(key) {
            if touches_facts {
                // a proof under the fact an assertion checks would weaken the check itself
                fixed_why.insert(
                    key.clone(),
                    "assertion over a table with declared facts stays as written".into(),
                );
                "as_written"
            } else if reads.is_subset(&stable) {
                fixed_why.insert(
                    key.clone(),
                    "assertion over actions that stay as they are".into(),
                );
                "as_written"
            } else {
                protected.push(key.clone());
                "proved_same_rows"
            }
        } else if fixed_why.contains_key(key) {
            "as_written"
        } else {
            "proved_same_rows"
        };
        retained_assertions.push(json!({
            "model": key, "path": path, "kind": "assertion",
            "kept_by": kept_by.iter().map(assertions::Dependency::to_json).collect::<Vec<_>>(),
            "handling": handling,
        }));
    }
    // A table with assertions in its config that a kept action reads stays: the assertions run
    // with the table, so folding it away would drop them. In `guarding` mode an intermediate
    // whose checks are all known may go instead when a table that stays is proved to carry its
    // rows and states its checks, or (with `migrate_assertions`) when its checks move elsewhere;
    // see `migration`.
    let migrate_assertions = options.migrate_assertions && !strict_assertions;
    let unpinning = !strict_assertions
        && options.rewrite
        && options.resume.is_none()
        && !options.keep_policy.preview
        && !project.files.is_empty();
    let config_checks: BTreeMap<String, Vec<migration::Check>> = needed
        .iter()
        .filter(|k| has_config_assertions(project, k))
        .filter_map(|k| migration::checks_of(&models[k]).map(|c| (k.clone(), c)))
        .collect();
    let mut subsuming: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut eligible: BTreeSet<String> = BTreeSet::new();
    for (key, checks) in &config_checks {
        let model = &models[key];
        let others: Vec<String> = config_checks
            .iter()
            .filter(|(other, theirs)| *other != key && checks.iter().all(|c| c.covered_by(theirs)))
            .map(|(other, _)| other.clone())
            .collect();
        let ok = unpinning
            && !checks.is_empty()
            && !kept.contains(key)
            && !fixed_why.contains_key(key)
            && matches!(model.kind, ModelKind::Table | ModelKind::View)
            && model.path.is_some()
            && project.movable.get(key).copied().unwrap_or(false)
            // a proof must never rest on a fact this table's checks supply
            && !facts.iter().any(|f| f.assertions.contains(key))
            && (migrate_assertions || !others.is_empty());
        if ok {
            eligible.insert(key.clone());
            subsuming.insert(key.clone(), others);
        }
    }
    let mut deferred_retained: BTreeMap<String, Value> = BTreeMap::new();
    for key in needed.iter().filter(|k| has_config_assertions(project, k)) {
        let model = &models[key];
        let deferred = eligible.contains(key);
        let handling = if fixed_why.contains_key(key) {
            "as_written"
        } else {
            if !protected.contains(key) && !deferred {
                protected.push(key.clone());
            }
            "proved_same_rows"
        };
        let table = key.to_lowercase();
        let kept_by = if strict_assertions {
            assertions::Dependency::Strict
        } else {
            assertions::Dependency::ConfigAssertions {
                table,
                read_by: set.get(&key.to_lowercase()).cloned().unwrap_or_default(),
            }
        };
        let entry = json!({
            "model": key, "path": patch_path(project, key, model.path.as_deref()),
            "kind": "config_assertions", "kept_by": [kept_by.to_json()], "handling": handling,
        });
        if deferred {
            deferred_retained.insert(key.clone(), entry);
        } else {
            retained_assertions.push(entry);
        }
    }
    // actions read from JavaScript stay as they are
    for key in needed.iter() {
        if project
            .js_words
            .contains(&models[key].target.name.to_lowercase())
            && !protected.contains(key)
            && !fixed_why.contains_key(key)
        {
            protected.push(key.clone());
        }
    }
    // surviving actions keep the actions their config lists in dependencies
    for key in needed.clone() {
        for (entry, targets) in dependency_entries(project, &key) {
            let targets = if targets.is_empty() {
                asserted_by_name(project, &entry_name(&entry), needed.iter())
            } else {
                targets
            };
            for dep in targets {
                if needed.contains(&dep)
                    && !protected.contains(&dep)
                    && !fixed_why.contains_key(&dep)
                {
                    protected.push(dep);
                }
            }
        }
    }
    // Pin any models that participate in a genuine dependency cycle (e.g. incremental self-reads
    // or mutual cycles) so the minimizer treats them as fixed leaves and still reduces the
    // acyclic remainder of the project instead of aborting the whole run.
    let unfixed: BTreeSet<String> = needed
        .iter()
        .filter(|k| !fixed_why.contains_key(*k))
        .cloned()
        .collect();
    for key in model_cycles(&unfixed, &project.reads, &project.sql).concat() {
        fixed_why.insert(key, "part of a dependency cycle; stays as written".into());
    }
    // The search only sees the tables a model's SQL names, so it must not remove or fold what it
    // cannot see: every read of an action that stays as written, the other reads a model's SQL
    // does not name (a declared dependency, a helper only the compiled graph expands, a pre or
    // post operation), and the reads of actions the files do not define.
    for key in &needed {
        // an expression the files alone cannot expand may read any table the graph shows the
        // model reading, the ones its SQL also names included
        let expanded_elsewhere = project.pipeline.compiled_keys.contains(key)
            && global_token().is_match(&project.sql[key]);
        let named = if fixed_why.contains_key(key) || expanded_elsewhere {
            BTreeSet::new()
        } else {
            tables_named(&project.sql[key])
        };
        for read in project.reads.get(key).into_iter().flatten() {
            if read != key
                && !named.contains(&kumosql_core::names::fold(read))
                && !fixed_why.contains_key(read)
            {
                crate::util::push_unique(&mut protected, read.clone());
            }
        }
    }
    for key in outside {
        operation_why
            .entry(key.clone())
            .or_insert_with(|| "an action only the compiled graph defines reads it".into());
        if !fixed_why.contains_key(&key) {
            crate::util::push_unique(&mut protected, key);
        }
    }
    // a candidate something else pinned since stays, as any table with config assertions
    let mut config_candidates: BTreeMap<String, Vec<migration::Check>> = BTreeMap::new();
    for (key, mut entry) in std::mem::take(&mut deferred_retained) {
        if protected.contains(&key) || fixed_why.contains_key(&key) {
            if fixed_why.contains_key(&key) {
                entry["handling"] = json!("as_written");
            }
            retained_assertions.push(entry);
        } else {
            config_candidates.insert(key.clone(), config_checks[&key].clone());
            deferred_retained.insert(key, entry);
        }
    }
    subsuming.retain(|k, _| config_candidates.contains_key(k));
    let mut tables = Vec::new();
    let mut fixed: BTreeMap<String, Option<Vec<String>>> = BTreeMap::new();
    let mut checked = Vec::new();
    let mut keep_columns = BTreeMap::new();
    for key in &needed {
        tables.push((key.clone(), project.sql[key].clone()));
        if fixed_why.contains_key(key) {
            let columns = columns_of(project, key);
            column_sources.note(columns.as_ref().map(|_| {
                if project.pipeline.compiled_keys.contains(key) {
                    crate::column_origins::ColumnOrigin::Compiled
                } else {
                    crate::column_origins::ColumnOrigin::Inferred
                }
            }));
            fixed.insert(key.clone(), columns);
            continue;
        }
        let config = config_block(project.texts.get(key).map(String::as_str).unwrap_or(""));
        let columns = columns_of(project, key).unwrap_or_default();
        if !config.is_empty() {
            let words = words_of(&config);
            let named: Vec<String> = columns
                .iter()
                .filter(|c| words.contains(&c.to_lowercase()))
                .cloned()
                .collect();
            if !named.is_empty() {
                keep_columns.insert(key.clone(), named);
            }
            if has_config_assertions(project, key) {
                checked.push(key.clone());
            }
        }
        if options.strict && !protected.contains(key) && !checked.contains(key) {
            checked.push(key.clone());
        }
    }
    Ok(Plan {
        kept,
        needed,
        protected,
        fixed_why,
        operation_why,
        dropped_assertions,
        retained_assertions,
        assertion_mode: options.assertions,
        facts,
        stripped_facts: stripped,
        fact_admission,
        tables,
        fixed,
        checked,
        keep_columns,
        sources,
        column_sources,
        admission,
        admit_execution: options.admit_execution,
        same_tie_breaking: options.same_tie_breaking,
        congruence: options.congruence,
        shared_choice: options.shared_choice,
        cache: options.proof_cache.clone(),
        max_sql_bytes,
        generated_paths,
        generated,
        derived,
        keep_policy: options.keep_policy.clone(),
        pinned: pinned_keys,
        config_candidates,
        subsuming,
        deferred_retained,
        migrate_assertions,
        settlement: migration::Settlement::default(),
    })
}

/// Every declared fact of `plan`, who supplies it and which of the proofs in `proof_notes`
/// (output -> its assumptions) may rest on it.
fn fact_dependencies(
    project: &Project,
    plan: &Plan,
    proof_notes: &BTreeMap<String, Vec<String>>,
) -> Vec<Value> {
    let table_reads = project.pipeline.table_reads();
    assertions::used_by(
        &plan.facts,
        proof_notes,
        &plan.stripped_facts,
        &plan.fact_admission,
        &|key| {
            assertions::closure(key, &|k| {
                let mut reads = table_reads.get(k).cloned().unwrap_or_default();
                reads.extend(project.reads.get(k).cloned().unwrap_or_default());
                reads
            })
        },
    )
}

/// The `fact_admission` member of a report: what the run let proofs rest on.
fn fact_admission_json(plan: &Plan) -> Value {
    json!({
        "assume_assertions": plan.fact_admission.requested,
        "authorized_facts": plan.admission.authorized_facts,
        "accept_error_scope": plan.admission.accept_error_scope,
        "assumed": plan.fact_admission.assumed,
        "withheld": plan.stripped_facts.iter()
            .map(|(fact, why)| json!({"fact": fact, "reason": why.code()}))
            .collect::<Vec<_>>(),
        "check_sql": plan.fact_admission.check_sql,
    })
}

/// The dependency cycles among `active` (a self-read or a mutual loop), through the reads the
/// project declares and the tables its SQL names. Pinning their members lets `minimize_tables`
/// reduce the acyclic remainder of a project instead of aborting the whole run.
pub(crate) fn model_cycles(
    active: &BTreeSet<String>,
    reads: &BTreeMap<String, BTreeSet<String>>,
    sql: &BTreeMap<String, String>,
) -> Vec<Vec<String>> {
    let upstream: BTreeMap<String, BTreeSet<String>> = active
        .iter()
        .map(|key| {
            let mut read = reads.get(key).cloned().unwrap_or_default();
            if let Some(q) = sql.get(key).and_then(|s| crate::sqltools::single_query(s)) {
                read.extend(crate::sqltools::physical_reads(&q));
            }
            read.retain(|r| active.contains(r));
            (key.clone(), read)
        })
        .collect();
    cyclic_components(&upstream)
}

fn removal_reasons(moves: &[String]) -> BTreeMap<String, String> {
    static R: OnceLock<Regex> = OnceLock::new();
    let pattern = re(
        &R,
        r"^(fold|merge|drop) (\S+)(?: into (.+?))?(?: \((?:unsimplified|shared WITH)\))?$",
    );
    let mut out = BTreeMap::new();
    for m in moves {
        let Some(caps) = pattern.captures(m) else {
            continue;
        };
        let table = caps[2].to_string();
        let into = caps
            .get(3)
            .map(|c| c.as_str().to_string())
            .unwrap_or_default();
        let why = match &caps[1] {
            "fold" => format!("folded into {into}"),
            "merge" => format!("merged into {into}, which returns the same rows"),
            _ => "no longer read".to_string(),
        };
        out.insert(table, why);
    }
    out
}

fn patch_path(project: &Project, key: &str, path: Option<&str>) -> Option<String> {
    path.map(str::to_string)
        .or_else(|| project.files.is_empty().then(|| format!("{key}.sql")))
}

fn build_with_state(
    project: &Project,
    plan: &Plan,
    minimized: Option<&TableMinimization>,
    table_type: &str,
    notes: &[String],
    preview: bool,
) -> (
    ProjectReduction,
    BTreeMap<String, String>,
    BTreeMap<String, String>,
) {
    let models = &project.pipeline.models;
    let mut final_sql: BTreeMap<String, String> = plan
        .needed
        .iter()
        .map(|k| (k.clone(), project.sql[k].clone()))
        .collect();
    let mut added: BTreeMap<String, String> = BTreeMap::new();
    let mut result = ProjectReduction {
        keep: plan.kept.clone(),
        notes: notes.to_vec(),
        score_before: project_score(&project.pipeline),
        actions_before: models.len(),
        resolution: project.pipeline.input_resolution(),
        max_sql_bytes: plan.max_sql_bytes,
        column_sources: plan.column_sources,
        ..ProjectReduction::default()
    };
    if let Some(m) = minimized {
        final_sql = m
            .tables
            .iter()
            .filter(|(k, _)| plan.needed.contains(*k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        added = m
            .tables
            .iter()
            .filter(|(k, _)| m.added.contains(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        result.moves = m.moves.clone();
        result.rejected_moves = m.rejected_moves.clone();
        result.stopped = m.stopped.clone();
        result.tried = m.tried;
        result.rejected = m.rejected;
        result.rejections = m.rejections.clone();
        result.tie_check_sql = m.tie_check_sql.clone();
        result.timed_out = m.timed_out_proofs > 0;
        result.work_units = m.work_units;
        result.move_ids = m.move_ids.clone();
        result.move_ranking = m.ranking.as_ref().map_or(Value::Null, |r| r.json.clone());
        result.excluded_moves = m.excluded_moves.clone();
    }
    result.pinned = plan.pinned.clone();
    // a unit test goes with its table, also when that is folded into its readers
    let mut tests = unit_tests(project);
    tests.retain(|key, table| {
        let goes = !final_sql.contains_key(table) && !plan.kept.contains(key);
        goes && final_sql.remove(key).is_some()
    });
    let reasons = removal_reasons(&result.moves);
    let mut removed: Vec<Value> = Vec::new();
    let dropped_models: BTreeSet<String> = plan
        .dropped_assertions
        .iter()
        .filter_map(|a| a["model"].as_str().map(str::to_string))
        .collect();
    for (key, model) in models {
        if final_sql.contains_key(key) {
            continue;
        }
        let why = if tests.contains_key(key) {
            "the table it tests goes".to_string()
        } else if plan.needed.contains(key) {
            reasons
                .get(key)
                .cloned()
                .unwrap_or_else(|| "folded into its readers".into())
        } else if dropped_models.contains(key) {
            continue;
        } else {
            "not needed by any kept output".into()
        };
        let path = patch_path(project, key, model.path.as_deref());
        removed.push(json!({"model": key, "path": path, "kind": model.kind.as_str(), "why": why}));
    }
    for (key, tables) in test_inputs(project) {
        let gone: Vec<&str> = tables
            .iter()
            .filter(|table| models.contains_key(*table) && !final_sql.contains_key(*table))
            .map(String::as_str)
            .collect();
        if final_sql.contains_key(&key) && !gone.is_empty() {
            result.notes.push(format!(
                "the unit test {key} has input rows for {}, which goes: give it rows for the tables that are read instead",
                gone.join(", ")
            ));
        }
    }
    let added_keys: BTreeSet<String> = added.keys().cloned().collect();
    let mut known: BTreeMap<String, String> = models
        .keys()
        .map(|k| (k.to_lowercase(), k.clone()))
        .collect();
    known.extend(added.keys().map(|k| (k.to_lowercase(), k.clone())));
    let mut names: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for key in models
        .keys()
        .chain(project.pipeline.sources.keys())
        .chain(added.keys())
    {
        names
            .entry(key.rsplit('.').next().unwrap_or(key).to_lowercase())
            .or_default()
            .push(key.clone());
    }
    let resolve = |name: &str| -> Option<String> {
        known
            .get(&name.to_lowercase())
            .cloned()
            .or_else(|| project.pipeline.resolve(name))
    };
    let mut files: Vec<FileChange> = Vec::new();
    let folded: BTreeSet<String> = plan
        .needed
        .iter()
        .filter(|k| !final_sql.contains_key(*k))
        .cloned()
        .collect();
    let final_keys: BTreeSet<String> = final_sql.keys().cloned().collect();
    if !preview {
        for (key, sql) in &final_sql {
            if *sql == project.sql[key] {
                continue;
            }
            let model = &models[key];
            let text = project.texts.get(key).cloned().unwrap_or_default();
            let Ok(body) = written_sql(project, sql, &resolve, &names, &added_keys) else {
                result.notes.push(format!(
                    "{key}: the rewritten query could not be written back"
                ));
                continue;
            };
            let mut new_text = with_body(&text, &body);
            let inherited = inherited_dependencies(project, key, &folded, &final_keys);
            let config = config_block(&new_text);
            if !inherited.is_empty() && !config.is_empty() {
                new_text = new_text.replacen(&config, &add_dependencies(&config, &inherited), 1);
            }
            if let Some(path) = &model.path {
                files.push(FileChange {
                    path: path.clone(),
                    action: "modify".into(),
                    before: text,
                    after: new_text,
                });
                result.changed.push(key.clone());
            } else if project.files.is_empty() {
                files.push(FileChange {
                    path: format!("{key}.sql"),
                    action: "modify".into(),
                    before: text,
                    after: format!("{}\n", body.trim_end()),
                });
                result.changed.push(key.clone());
            }
        }
    }
    for (key, sql) in &added {
        let short = key.rsplit('.').next().unwrap_or(key).to_lowercase();
        let allow_pathless = project.files.is_empty();
        let mut readers: Vec<String> = final_sql
            .iter()
            .filter(|(_, s)| s.to_lowercase().contains(&short))
            .map(|(k, _)| k.clone())
            .filter(|k| allow_pathless || models.get(k).is_some_and(|m| m.path.is_some()))
            .collect();
        if readers.is_empty() {
            readers = final_sql
                .keys()
                .filter(|k| allow_pathless || models.get(*k).is_some_and(|m| m.path.is_some()))
                .take(1)
                .cloned()
                .collect();
        }
        let Ok(body) = written_sql(project, sql, &resolve, &names, &added_keys) else {
            continue;
        };
        let (path, text) = new_file(
            project,
            key.rsplit('.').next().unwrap_or(key),
            &body,
            &readers,
            table_type,
        );
        if !preview {
            files.push(FileChange {
                path: path.clone(),
                action: "add".into(),
                before: String::new(),
                after: text,
            });
        }
        result
            .added
            .push(json!({"model": key, "path": path, "readers": readers}));
    }
    // the inline assertions of the tables the search removed go where the settlement says
    let settlement = &plan.settlement;
    let mut migrated: Vec<Value> = Vec::new();
    let mut planned_paths: BTreeSet<String> = files.iter().map(|f| f.path.clone()).collect();
    let mut taken_names: BTreeSet<String> = models
        .values()
        .map(|m| m.target.name.to_lowercase())
        .chain(
            added
                .keys()
                .map(|k| k.rsplit('.').next().unwrap_or(k).to_lowercase()),
        )
        .collect();
    for decision in &settlement.decisions {
        let source = &decision.source;
        let source_model = &models[source];
        let source_path = patch_path(project, source, source_model.path.as_deref());
        let mut written: Vec<(String, String)> = Vec::new();
        let mut target_path: Option<String> = None;
        match &decision.destination {
            migration::Destination::Table { model, add } => {
                let target = &models[model];
                target_path = target.path.clone();
                if let (false, Some(path)) = (add.is_empty(), &target.path) {
                    let existing = migration::checks_of(target).unwrap_or_default();
                    let index = files
                        .iter()
                        .position(|f| f.path == *path && f.action == "modify");
                    let text = match index {
                        Some(i) => files[i].after.clone(),
                        None => project.texts.get(model).cloned().unwrap_or_default(),
                    };
                    match migration::add_config_assertions(&text, &existing, add) {
                        Some(after) => {
                            match index {
                                Some(i) => files[i].after = after,
                                None => files.push(FileChange {
                                    path: path.clone(),
                                    action: "modify".into(),
                                    before: text,
                                    after,
                                }),
                            }
                            if !result.changed.contains(model) {
                                result.changed.push(model.clone());
                            }
                        }
                        None => result.notes.push(format!(
                            "{model}: the config assertions moved from {source} could not be written"
                        )),
                    }
                }
            }
            migration::Destination::Standalone { files: queries } => {
                let directory = source_model
                    .path
                    .as_deref()
                    .and_then(|p| p.rsplit_once('/'))
                    .map(|(d, _)| format!("{d}/"))
                    .unwrap_or_default();
                for (stem, sql) in queries {
                    let mut name = stem.clone();
                    let mut n = 2;
                    while taken_names.contains(&name.to_lowercase())
                        || project
                            .files
                            .contains_key(&format!("{directory}{name}.sqlx"))
                        || planned_paths.contains(&format!("{directory}{name}.sqlx"))
                    {
                        name = format!("{stem}_{n}");
                        n += 1;
                    }
                    let path = format!("{directory}{name}.sqlx");
                    match written_sql(project, sql, &resolve, &names, &added_keys) {
                        Ok(body) => {
                            files.push(FileChange {
                                path: path.clone(),
                                action: "add".into(),
                                before: String::new(),
                                after: migration::standalone_file(
                                    &source_model.target.name,
                                    &source_model.tags,
                                    &body,
                                ),
                            });
                            result.added.push(json!({
                                "model": name, "path": path, "kind": "assertion",
                                "migrated_from": source,
                            }));
                        }
                        Err(_) => result.notes.push(format!(
                            "{source}: a standalone assertion for its inline assertions could not be written"
                        )),
                    }
                    planned_paths.insert(path.clone());
                    // an assertion's action name is its file name: no two may share one
                    taken_names.insert(name.to_lowercase());
                    written.push((name, path));
                }
            }
        }
        migrated.extend(migration::entries(
            decision,
            source_path.as_deref(),
            target_path.as_deref(),
            &written,
        ));
    }
    let mut dropped = plan.dropped_assertions.clone();
    for entry in &removed {
        let model = entry["model"].as_str().unwrap_or("");
        if settlement.decision(model).is_some() {
            continue;
        }
        if has_config_assertions(project, model) {
            let why = entry["why"].as_str().unwrap_or("");
            let text = if why.starts_with("not needed") {
                "its table is not needed by any kept output".to_string()
            } else {
                format!("its table was {why}")
            };
            dropped.push(json!({"model": model, "path": null, "config": true, "code": "table_removed", "why": format!("config assertions: {text}")}));
        }
    }
    if !preview {
        for entry in removed.iter().chain(dropped.iter()) {
            if entry["config"].as_bool().unwrap_or(false) {
                continue;
            }
            let model = entry["model"].as_str().unwrap_or("");
            let path = entry["path"].as_str().map(str::to_string).or_else(|| {
                (!model.is_empty() && project.files.is_empty()).then(|| format!("{model}.sql"))
            });
            if let Some(path) = path {
                files.push(FileChange {
                    path,
                    action: "delete".into(),
                    before: project
                        .texts
                        .get(model)
                        .cloned()
                        .or_else(|| project.sql.get(model).cloned())
                        .unwrap_or_default(),
                    after: String::new(),
                });
            }
        }
    }
    // a declaration stays while anything that stays may name it
    let migrated_queries = settlement
        .decisions
        .iter()
        .flat_map(|d| match &d.destination {
            migration::Destination::Standalone { files } => {
                files.iter().map(|(_, sql)| sql.clone()).collect()
            }
            migration::Destination::Table { .. } => Vec::new(),
        });
    let surviving: String = final_sql
        .values()
        .chain(added.values())
        .cloned()
        .chain(migrated_queries)
        .chain(
            final_sql
                .keys()
                .filter_map(|k| project.texts.get(k).cloned()),
        )
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    // and while anything that stays reads it in a way no text shows
    let last_part = |key: &str| key.rsplit('.').next().unwrap_or(key).to_lowercase();
    let read_names: BTreeSet<String> =
        reads_that_remain(project, &plan.needed, &final_sql, &result.changed)
            .keys()
            .map(|k| last_part(k))
            .collect();
    let unknown_reads = project.pipeline.unknown_reads().is_some();
    for (key, path) in &project.declarations {
        if unknown_reads || plan.generated_paths.contains(path) {
            continue;
        }
        let name = last_part(key);
        let named = Regex::new(&format!(r"(?:^|[^\w]){}(?:[^\w]|$)", regex::escape(&name)))
            .is_ok_and(|r| r.is_match(&surviving));
        if project.js_words.contains(&name)
            || project.include_words.contains(&name)
            || read_names.contains(&name)
            || named
        {
            continue;
        }
        let Some(before) = project.files.get(path) else {
            continue;
        };
        if !preview {
            files.push(FileChange {
                path: path.clone(),
                action: "delete".into(),
                before: before.clone(),
                after: String::new(),
            });
        }
        removed.push(json!({"model": key, "path": path, "kind": "declaration", "why": "no action that stays reads it"}));
    }
    files.sort_by(|a, b| a.path.cmp(&b.path).then(a.action.cmp(&b.action)));
    files.dedup_by(|a, b| a.path == b.path && a.action == b.action);
    let mut fixed: Vec<Value> = plan
        .fixed_why
        .iter()
        .filter(|(k, _)| !tests.contains_key(*k))
        .map(|(k, v)| json!({"model": k, "why": plan.operation_why.get(k).map(|o| format!("kept: {o}")).unwrap_or_else(|| v.clone())}))
        .collect();
    fixed.extend(
        plan.operation_why
            .iter()
            .filter(|(k, _)| !plan.fixed_why.contains_key(*k))
            .map(|(k, v)| json!({"model": k, "why": format!("kept: {v}")})),
    );
    let mut proofs: BTreeMap<String, Value> = BTreeMap::new();
    if let Some(m) = minimized {
        for (name, proof) in &m.proofs {
            proofs.insert(name.clone(), proof.to_json());
        }
    }
    for key in &plan.kept {
        proofs.entry(key.clone()).or_insert_with(|| {
            json!({"table": key, "status": "unchanged", "reason": "its SQL and every table it reads are as given", "assumptions": []})
        });
    }
    result.proofs = proofs
        .into_iter()
        .filter(|(k, _)| plan.kept.contains(k))
        .collect();
    result.assertion_mode = plan.assertion_mode.as_str().to_string();
    result.retained_assertions = plan.retained_assertions.clone();
    // a table that could have gone but stays keeps its config assertions, proved as ever
    for (key, entry) in &plan.deferred_retained {
        if final_sql.contains_key(key) {
            result.retained_assertions.push(entry.clone());
        }
    }
    result.migrated_assertions = migrated;
    result.migrate_assertions = plan.migrate_assertions;
    let proof_notes: BTreeMap<String, Vec<String>> = result
        .proofs
        .iter()
        .map(|(k, p)| {
            let notes = p["assumptions"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|s| s.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            (k.clone(), notes)
        })
        .collect();
    result.fact_dependencies = fact_dependencies(project, plan, &proof_notes);
    for (fact, why) in &plan.stripped_facts {
        result.notes.push(why.note(fact));
    }
    result.fact_admission = fact_admission_json(plan);
    if plan.fact_admission.check_sql && !plan.fact_admission.authorized {
        result.notes.push(
            "declared facts were not authorized: run the check_sql of each fact_dependencies entry, \
             then re-run with data assumptions authorized"
                .to_string(),
        );
    }
    removed.sort_by(|a, b| a["model"].as_str().cmp(&b["model"].as_str()));
    result.changed.sort();
    // findings about a generated file name the spec that owns it
    for entry in removed.iter_mut().chain(fixed.iter_mut()) {
        let path = entry["path"].as_str().map(str::to_string);
        let model = entry["model"].as_str().map(str::to_string);
        let owner = plan.generated.iter().find(|g| {
            path.as_deref() == Some(g.file.as_str()) || (model.is_some() && model == g.action)
        });
        if let (Some(owner), Some(object)) = (owner, entry.as_object_mut()) {
            object.insert("generated_from".into(), json!(owner.spec));
        }
    }
    result.generated = plan
        .generated
        .iter()
        .map(|g| {
            let mut entry = serde_json::to_value(g).unwrap_or(Value::Null);
            entry["edited"] = json!(files.iter().any(|f| f.path == g.file));
            entry
        })
        .collect();
    result.keep_report = keep_set::report(
        &keep_set::Inputs {
            pipeline: &project.pipeline,
            reads: &project.reads,
            js_words: &project.js_words,
        },
        &plan.derived,
        &plan.keep_policy,
        &removed,
        &dropped,
    );
    result.removed = removed;
    result.fixed = fixed;
    result.dropped_assertions = dropped;
    result.files = files;
    (result, final_sql, added)
}

/// The last word on a patch: no table it removes may still be read by an action that stays.
fn refuse_removed_reads(
    project: &Project,
    plan: &Plan,
    final_sql: &BTreeMap<String, String>,
    result: &mut ProjectReduction,
) {
    let remaining = reads_that_remain(project, &plan.needed, final_sql, &result.changed);
    let broken: Vec<String> = result
        .removed
        .iter()
        .filter_map(|e| e["model"].as_str())
        .filter_map(|table| {
            let reader = remaining.get(table)?;
            Some(format!(
                "{table} would be removed although {reader} still reads it"
            ))
        })
        .collect();
    if !broken.is_empty() {
        result.verified = false;
        result.notes.extend(broken);
    }
}

fn verify_pipeline(
    project: &Project,
    result: &mut ProjectReduction,
    plan: &Plan,
    final_sql: &BTreeMap<String, String>,
    added: &BTreeMap<String, String>,
    timeout: Option<Duration>,
) {
    let file_actions: BTreeSet<(&str, &str)> = result
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.action.as_str()))
        .collect();
    for (key, model) in &project.pipeline.models {
        let Some(path) = patch_path(project, key, model.path.as_deref()) else {
            continue;
        };
        if !final_sql.contains_key(key) {
            if !file_actions.contains(&(path.as_str(), "delete")) {
                result.notes.push(format!(
                    "{key}: removed from the pipeline but missing a delete patch for {path}"
                ));
                result.verified = false;
                return;
            }
        } else if final_sql[key] != project.sql[key]
            && !file_actions.contains(&(path.as_str(), "modify"))
        {
            result.notes.push(format!(
                "{key}: modified in the pipeline but missing a modify patch for {path}"
            ));
            result.verified = false;
            return;
        }
    }
    let added_paths: BTreeMap<&str, &str> = result
        .added
        .iter()
        .filter_map(|entry| Some((entry["model"].as_str()?, entry["path"].as_str()?)))
        .collect();
    for key in added.keys() {
        let ok = added_paths
            .get(key.as_str())
            .is_some_and(|path| file_actions.contains(&(*path, "add")));
        if !ok {
            result.notes.push(format!(
                "{key}: added to the pipeline but missing an add patch"
            ));
            result.verified = false;
            return;
        }
    }
    let mut reloaded = project.pipeline.clone();
    reloaded.models.retain(|k, _| final_sql.contains_key(k));
    for (key, sql) in final_sql {
        if let Some(model) = reloaded.models.get_mut(key) {
            model.sql =
                kumosql_sql::unmask_tokens(sql, |t| project.tokens.get(t).map(String::as_str))
                    .into_owned();
            model.raw_text = model.sql.clone();
        }
    }
    for (key, sql) in added {
        let target = kumosql_pipeline::Target::from_key(key);
        reloaded.models.insert(
            key.clone(),
            kumosql_pipeline::Model::new(
                target,
                ModelKind::Sql,
                kumosql_sql::unmask_tokens(sql, |t| project.tokens.get(t).map(String::as_str))
                    .into_owned(),
            ),
        );
    }
    reloaded.invalidate();
    result.score_after = project_score(&reloaded);
    result.actions_after = reloaded.models.len();
    let after: Vec<(String, String)> = final_sql
        .iter()
        .chain(added.iter())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let after_keys: BTreeSet<String> = reloaded.models.keys().cloned().collect();
    verify_against_plan(result, plan, &after, &after_keys, timeout);
}

/// Apply the patch in memory, load the project again and re-prove every kept output.
fn verify(
    project: &Project,
    result: &mut ProjectReduction,
    plan: &Plan,
    timeout: Option<Duration>,
) {
    let mut files = project.files.clone();
    for change in &result.files {
        if change.action == "delete" {
            files.remove(&change.path);
        } else {
            files.insert(change.path.clone(), change.after.clone());
        }
    }
    let reloaded = match load_project(files, None) {
        Ok(p) => p,
        Err(error) => {
            result
                .notes
                .push(format!("the patched project does not load: {error}"));
            result.verified = false;
            return;
        }
    };
    let before_codes: BTreeSet<(String, String)> = project
        .pipeline
        .diagnostics
        .iter()
        .map(|d| (d.code.clone(), d.model.clone()))
        .collect();
    let new_codes: Vec<&kumosql_pipeline::PipelineDiagnostic> = reloaded
        .pipeline
        .diagnostics
        .iter()
        .filter(|d| {
            !before_codes.contains(&(d.code.clone(), d.model.clone()))
                && d.code != "duplicate_model"
        })
        .collect();
    result.score_after = project_score(&reloaded.pipeline);
    result.actions_after = reloaded.pipeline.models.len();
    if let Some(d) = new_codes.first() {
        result.notes.push(format!(
            "the patched project has new load problems: {} in {}",
            d.code, d.model
        ));
        result.verified = false;
        return;
    }
    // every moved check is where the report says, in the project as patched
    for decision in &plan.settlement.decisions {
        let landed = match &decision.destination {
            migration::Destination::Table { model, add } => reloaded
                .pipeline
                .models
                .get(model)
                .and_then(migration::checks_of)
                .is_some_and(|now| add.iter().all(|c| c.covered_by(&now))),
            migration::Destination::Standalone { .. } => {
                let paths: Vec<&str> = result
                    .migrated_assertions
                    .iter()
                    .filter(|e| e["model"] == decision.source.as_str())
                    .filter_map(|e| e["target"]["path"].as_str())
                    .collect();
                !paths.is_empty()
                    && paths.iter().all(|path| {
                        reloaded.pipeline.models.values().any(|m| {
                            m.kind == ModelKind::Assertion && m.path.as_deref() == Some(*path)
                        })
                    })
            }
        };
        if !landed {
            result.notes.push(format!(
                "the inline assertions of {} are missing from the patched project",
                decision.source
            ));
            result.verified = false;
            return;
        }
    }
    let after: Vec<(String, String)> = reloaded
        .pipeline
        .models
        .keys()
        .map(|k| (k.clone(), reloaded.sql[k].clone()))
        .collect();
    let after_keys: BTreeSet<String> = reloaded.pipeline.models.keys().cloned().collect();
    // and the checks run there as they did: the patched config or files are proved to fail on
    // the same rows the removed table's own assertions would have
    for decision in &plan.settlement.decisions {
        let checks: Vec<migration::Check> =
            decision.checks.iter().map(|(c, _)| c.clone()).collect();
        if let Err(why) = migration::head_carries(
            project,
            plan,
            &decision.source,
            &checks,
            &reloaded,
            &after,
            timeout,
        ) {
            result.notes.push(format!(
                "the inline assertions of {} do not run in the patched project: {why}",
                decision.source
            ));
            result.verified = false;
            return;
        }
    }
    verify_against_plan(result, plan, &after, &after_keys, timeout);
}

fn verify_against_plan(
    result: &mut ProjectReduction,
    plan: &Plan,
    after: &[(String, String)],
    after_keys: &BTreeSet<String>,
    timeout: Option<Duration>,
) {
    let missing: Vec<&String> = result
        .keep
        .iter()
        .filter(|k| !after_keys.contains(*k))
        .collect();
    if !missing.is_empty() {
        result.notes.push(format!(
            "kept outputs missing from the patched project: {}",
            missing
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
        result.verified = false;
        return;
    }
    let options = plan.check_options(after_keys, timeout);
    // every check moved off a removed table: its rows are proved again against the patch
    let probes: Vec<&migration::Probe> =
        plan.settlement.decisions.iter().map(|d| &d.probe).collect();
    let mut original = plan.tables.clone();
    let mut candidate = after.to_vec();
    let mut protected = plan.protected.clone();
    for probe in &probes {
        original.push((probe.name.clone(), probe.original.clone()));
        candidate.push((probe.name.clone(), probe.candidate.clone()));
        protected.push(probe.name.clone());
    }
    let probe_names: BTreeSet<String> = probes.iter().map(|p| p.name.clone()).collect();
    let verdicts = match verify_tables(&original, &candidate, &protected, &options) {
        Ok(v) => v,
        Err(error) => {
            result
                .notes
                .push(format!("the patched project could not be checked: {error}"));
            result.verified = false;
            return;
        }
    };
    if verdicts
        .values()
        .any(|v| kumosql_prover::deadline::is_timeout_reason(&v.reason))
    {
        result.timed_out = true;
    }
    let tables: BTreeMap<&String, &String> = plan.tables.iter().map(|(k, v)| (k, v)).collect();
    let after_map: BTreeMap<&String, &String> = after.iter().map(|(k, v)| (k, v)).collect();
    let mut ok = true;
    for name in result.keep.clone() {
        match verdicts.get(&name) {
            None => {
                if !(plan.fixed.contains_key(&name) && after_map.get(&name) == tables.get(&name)) {
                    ok = false;
                }
            }
            Some(v) if !v.holds() => {
                ok = false;
                result.notes.push(
                    format!("{name} did not re-prove: {}", v.reason)
                        .chars()
                        .take(300)
                        .collect(),
                );
            }
            Some(v) => {
                result.proofs.insert(name.clone(), v.to_json());
            }
        }
    }
    for name in &plan.checked {
        if after_map.contains_key(name)
            && tables.contains_key(name)
            && !plan.protected.contains(name)
        {
            match verdicts.get(name) {
                Some(v) if v.holds() => {
                    result.checks.insert(name.clone(), v.to_json());
                }
                _ => {
                    ok = false;
                    result
                        .notes
                        .push(format!("{name} has assertions and did not re-prove"));
                }
            }
        }
    }
    for decision in &plan.settlement.decisions {
        let holds = verdicts
            .get(&decision.probe.name)
            .is_some_and(|v| v.holds());
        if !holds {
            ok = false;
            result.notes.push(format!(
                "the rows the inline assertions of {} checked did not re-prove where they moved",
                decision.source
            ));
        }
        for entry in result
            .migrated_assertions
            .iter_mut()
            .filter(|e| e["model"] == decision.source.as_str())
        {
            entry["reproved"] = json!(holds);
        }
    }
    for (name, verdict) in &verdicts {
        if probe_names.contains(name) {
            continue;
        }
        if !result.keep.contains(name) && !plan.checked.contains(name) && !verdict.holds() {
            ok = false;
            result.notes.push(
                format!(
                    "{name}, which an action kept as written reads, did not re-prove: {}",
                    verdict.reason
                )
                .chars()
                .take(300)
                .collect(),
            );
        }
    }
    result.verified = ok;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_helpers() {
        let block = "config {\n  type: \"table\",\n  dependencies: [\"a\"]\n}";
        assert_eq!(
            add_dependencies(block, &["\"b\"".into()]),
            "config {\n  type: \"table\",\n  dependencies: [\"a\", \"b\"]\n}"
        );
        let plain = "config {\n  type: \"table\"\n}";
        assert!(add_dependencies(plain, &["\"b\"".into()]).contains("dependencies: [\"b\"],"));
        assert_eq!(
            raw_config_value("config { schema: \"x\", type: \"view\" }", "schema").as_deref(),
            Some("\"x\"")
        );
        let text = "config { type: \"view\" }\n-- note\nSELECT 1 AS x\n";
        assert_eq!(
            with_body(text, "SELECT 2 AS x"),
            "config { type: \"view\" }\n-- note\nSELECT 2 AS x\n"
        );
    }

    fn parts(args: &str) -> Option<(String, Option<String>, Option<String>)> {
        ref_parts(args).map(|p| (p.name, p.schema, p.database))
    }

    fn some(
        name: &str,
        schema: Option<&str>,
        database: Option<&str>,
    ) -> Option<(String, Option<String>, Option<String>)> {
        Some((
            name.to_string(),
            schema.map(str::to_string),
            database.map(str::to_string),
        ))
    }

    #[test]
    fn ref_parts_keeps_every_qualifier_in_every_spelling() {
        assert_eq!(parts(r#""FOO""#), some("FOO", None, None));
        assert_eq!(parts(r#""RAW", "FOO""#), some("FOO", Some("RAW"), None));
        assert_eq!(
            parts(r#"'db', 'RAW', 'FOO'"#),
            some("FOO", Some("RAW"), Some("db"))
        );
        assert_eq!(parts(r#"{name: "FOO"}"#), some("FOO", None, None));
        assert_eq!(
            parts(r#"{schema: "RAW", name: "FOO"}"#),
            some("FOO", Some("RAW"), None)
        );
        assert_eq!(
            parts(r#"{name: "FOO", database: "db"}"#),
            some("FOO", None, Some("db"))
        );
        assert_eq!(
            parts(r#"{ name: 'FOO', dataset: 'RAW', project: 'db' }"#),
            some("FOO", Some("RAW"), Some("db"))
        );
        assert_eq!(
            parts(r#"{database: "db", schema: "RAW", name: "FOO"}"#),
            some("FOO", Some("RAW"), Some("db"))
        );
        // a computed part is not a table named by literal
        assert_eq!(
            parts(r#"{schema: dataform.projectConfig.defaultSchema, name: "FOO"}"#),
            None
        );
        assert_eq!(parts(r#"{schema: "RAW"}"#), None);
        assert_eq!(parts(""), None);
    }

    fn pipeline() -> Pipeline {
        let files: BTreeMap<String, String> = [
            ("workflow_settings.yaml", "defaultProject: shop\ndefaultDataset: core\n"),
            (
                "definitions/raw_foo.sqlx",
                "config { type: \"declaration\", schema: \"RAW\", name: \"FOO\" }",
            ),
            (
                "definitions/other_foo.sqlx",
                "config { type: \"declaration\", database: \"other\", schema: \"SRC\", name: \"FOO\" }",
            ),
            (
                "definitions/src_foo.sqlx",
                "config { type: \"view\", schema: \"SRC\", name: \"FOO\" }\nSELECT id FROM ${ref(\"other\", \"SRC\", \"FOO\")}",
            ),
            (
                "definitions/orders.sqlx",
                "config { type: \"table\" }\nSELECT 1 AS id",
            ),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        kumosql_pipeline::loader::load_from_files_with(&files, &Default::default()).unwrap()
    }

    #[test]
    fn ref_target_matches_the_written_schema_and_database() {
        let p = pipeline();
        let target = |args: &str| ref_target(args, &p);
        // unqualified: only a name nobody else shares
        assert_eq!(target(r#""orders""#).as_deref(), Some("shop.core.orders"));
        assert_eq!(target(r#""FOO""#), None);
        // schema and name
        assert_eq!(target(r#""RAW", "FOO""#).as_deref(), Some("shop.RAW.FOO"));
        assert_eq!(
            target(r#"{schema: "RAW", name: "FOO"}"#).as_deref(),
            Some("shop.RAW.FOO")
        );
        assert_eq!(
            target(r#"{name: "FOO", schema: "RAW"}"#).as_deref(),
            Some("shop.RAW.FOO")
        );
        // the same schema and name in two projects: only the project tells them apart
        assert_eq!(target(r#""SRC", "FOO""#), None);
        assert_eq!(
            target(r#""shop", "SRC", "FOO""#).as_deref(),
            Some("shop.SRC.FOO")
        );
        assert_eq!(
            target(r#""other", "SRC", "FOO""#).as_deref(),
            Some("other.SRC.FOO")
        );
        assert_eq!(
            target(r#"{database: "other", schema: "SRC", name: "FOO"}"#).as_deref(),
            Some("other.SRC.FOO")
        );
        assert_eq!(
            target(r#"{name: "FOO", database: "shop", schema: "SRC"}"#).as_deref(),
            Some("shop.SRC.FOO")
        );
        // a database alone settles a name that two projects share only when it is unique there
        assert_eq!(
            target(r#"{name: "FOO", database: "other"}"#).as_deref(),
            Some("other.SRC.FOO")
        );
        assert_eq!(target(r#"{name: "FOO", database: "nowhere"}"#), None);
    }

    #[test]
    fn written_refs_keep_the_qualifiers_that_tell_same_named_tables_apart() {
        let p = pipeline();
        let mut names: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for key in p.models.keys().chain(p.sources.keys()) {
            names
                .entry(key.rsplit('.').next().unwrap_or(key).to_lowercase())
                .or_default()
                .push(key.clone());
        }
        let project = Project {
            files: [("definitions/a.sqlx".to_string(), String::new())].into(),
            pipeline: p,
            texts: BTreeMap::new(),
            sql: BTreeMap::new(),
            tokens: BTreeMap::new(),
            movable: BTreeMap::new(),
            reads: BTreeMap::new(),
            ref_text: BTreeMap::new(),
            declarations: BTreeMap::new(),
            js_words: BTreeSet::new(),
            include_words: BTreeSet::new(),
            outside_reads: BTreeSet::new(),
        };
        let written = |key: &str| ref_for(&project, key, &names, &BTreeSet::new());
        assert_eq!(
            written("shop.core.orders").as_deref(),
            Some(r#"${ref("orders")}"#)
        );
        // another schema shares the name
        assert_eq!(
            written("shop.RAW.FOO").as_deref(),
            Some(r#"${ref("RAW", "FOO")}"#)
        );
        // another project shares the schema and the name: the project is written too
        assert_eq!(
            written("shop.SRC.FOO").as_deref(),
            Some(r#"${ref("shop", "SRC", "FOO")}"#)
        );
        assert_eq!(
            written("other.SRC.FOO").as_deref(),
            Some(r#"${ref("other", "SRC", "FOO")}"#)
        );
    }

    #[test]
    fn reduce_pins_cyclic_models_and_reduces_acyclic_remainder() {
        let mut schema = kumosql_pipeline::SourceSchema::new();
        schema.insert(
            "raw_orders".into(),
            [("id".to_string(), "INT64".to_string())]
                .into_iter()
                .collect(),
        );
        let result = reduce_queries(
            [
                ("self_loop", "SELECT id FROM self_loop"),
                ("stage", "SELECT id FROM raw_orders"),
                ("mart", "SELECT id FROM stage"),
            ],
            &["self_loop".into(), "mart".into()],
            Some(schema),
            &ReduceOptions::default(),
        )
        .expect("reduction succeeds despite cyclic model");
        assert!(
            result.fixed.iter().any(|f| f["model"] == "self_loop"
                && f["why"].as_str().is_some_and(|w| w.contains("cycle"))),
            "expected self_loop pinned for cycle, got fixed={:?}, notes={:?}",
            result.fixed,
            result.notes
        );
        assert!(
            result
                .notes
                .iter()
                .all(|n| !n.contains("queries were not rewritten")),
            "expected acyclic remainder to be rewritten, got notes={:?}",
            result.notes
        );
        assert!(
            result.removed.iter().any(|r| r["model"] == "stage"),
            "expected acyclic pass-through `stage` to fold into `mart`, got moves={:?}, removed={:?}",
            result.moves,
            result.removed
        );
    }
}
