//! Turn a CTE repeated across Dataform models into one shared model, as a reviewable patch.
//!
//! For inline pairs use [`repeated_ctes_sql`] and [`extract_shared_cte_sql`] for plain SQL, or
//! [`repeated_ctes_sqlx`] and [`extract_shared_model_sqlx`] for SQLX source patches.
//!
//! [`repeated_ctes`] lists the exact-duplicate groups whose copies are WITH tables of `.sqlx` models.
//! [`extract_shared_model`] writes the patch for one group: a new `.sqlx` file holding the CTE body
//! (refs and all, copied from the first copy's text) and, in every model that held a copy, the CTE
//! body replaced by `SELECT <its columns> FROM ${ref("<new>")}`. Only the CTE body changes; the rest
//! of each file is kept byte for byte. **The patch is returned, never applied.**
//!
//! The patch is then checked, never trusted from the fingerprint that found the group: the project
//! is loaded again with the patch applied (in memory), and for every edited model the prover
//! compares its query before the patch with its query after it, the new model inlined in place of
//! the read. Each edited model is `proven`, `proven_with_assumptions`, `differs` or `unknown`; a
//! downstream model is `unchanged` only when every edited model it reads through is proven. An
//! edited model is `proven` only when its proof is admitted for automatic use under
//! [`ExtractOptions::admission`] (see docs/project-proof-admission.md); a proof that is found but
//! refused is `proven_with_assumptions`, and [`SharedModelPatch::admission`] carries the reasons. The
//! verdict is the weakest of its models.
//!
//! Around the patch ([`crate::shared_model_advice`]): the name and config follow the consumers and
//! the project (and a convention file, [`ExtractOptions::conventions`]), the loaded patch is linted
//! ([`PatchAdvice::lint`]), an existing model that already holds the query is proposed for reuse
//! when every consumer is proved against it ([`PatchAdvice::reuse`]), and the view-or-table advice
//! comes with its evidence ([`PatchAdvice::materialization`]).
//!
//! Near duplicates ([`near_duplicate_supersets`]) are SELECTs that drifted apart: an extra column,
//! an extra filter, a different constant. For each absorbable cluster of
//! [`kumosql_analysis::duplicates::find_near_duplicates`] a shared superset model is planned from
//! the variants' own SQL (never from the cluster's suggested text), every variant becomes a thin
//! caller over it, and each caller is proved equal to its variant with the superset inlined. Only
//! proved and admitted groups carry SQL.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::OnceLock;

use kumosql_pipeline::{load_from_files, Pipeline};
use kumosql_prover::{
    prove_equivalent, EquivalenceResult, EquivalenceStatus, ProveOptions, VerdictReason,
};

use crate::pipeline_equivalence::{
    all_of, decide_proof, Admission, AdmissionCode, AdmissionPolicy, AdmissionReason, Authority,
    ProofOutcome,
};
use kumosql_sql::ast::*;
use regex::Regex;
use serde_json::{json, Value};

use crate::proof_tiers::{self, normalize_unlockers, ProvedBy, Tier, Unlocker};
use crate::shared_model_advice::{
    advise_materialization, find_reuse, infer_config, lint_patch, propose_name, ref_expression,
    ReuseProposal,
};
use crate::sqltools::{bare_reads, cte_names, print, query_or_error, run_dependent, single_query};

pub(crate) mod near_dup;
pub use near_dup::{PlanRefusal, SupersetPlan, Widen};

pub const KINDS: &[&str] = &["view", "table"];
pub const PROVEN: &str = "proven";
pub const PROVEN_WITH_ASSUMPTIONS: &str = "proven_with_assumptions";
pub const UNKNOWN: &str = "unknown";
pub const DIFFERS: &str = "differs";
pub const UNCHANGED: &str = "unchanged";
const PROJECT_SUFFIXES: &[&str] = &[".sqlx", ".sql", ".js"];
const CONFIG_FILES: &[&str] = &[
    "workflow_settings.yaml",
    "workflow_settings.yml",
    "dataform.json",
];

fn rank(label: &str) -> u8 {
    match label {
        PROVEN | UNCHANGED => 0,
        PROVEN_WITH_ASSUMPTIONS => 1,
        DIFFERS => 3,
        _ => 2,
    }
}

/// The request cannot be turned into a patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedModelError(pub String);

impl std::fmt::Display for SharedModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SharedModelError {}

fn name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]{0,1023}$").expect("regex"))
}

fn ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"^\$\{\s*(?:ref|resolve)\(\s*(?:"[^"\\\n]*"|'[^'\\\n]*')(?:\s*,\s*(?:"[^"\\\n]*"|'[^'\\\n]*'))*\s*\)\s*\}$"#)
            .expect("regex")
    })
}

// ---------------------------------------------------------------------------------- source text

fn skip_quoted(text: &[u8], index: usize) -> usize {
    let quote = text[index];
    if quote != b'`' && text[index..].starts_with(&[quote, quote, quote]) {
        let end = find(text, &[quote, quote, quote], index + 3);
        return end.map_or(text.len(), |e| e + 3);
    }
    let mut i = index + 1;
    while i < text.len() {
        match text[i] {
            b'\\' => i += 2,
            c if c == quote => return i + 1,
            _ => i += 1,
        }
    }
    text.len()
}

fn find(text: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.len() == 1 {
        let b = needle[0];
        return text[from..].iter().position(|&c| c == b).map(|i| from + i);
    }
    text[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|i| from + i)
}

/// The index of the `}` closing the `{` at `start` (strings and nested braces respected).
fn interpolation_end(text: &[u8], start: usize) -> usize {
    let mut depth = 0usize;
    let mut i = start;
    while i < text.len() {
        match text[i] {
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i;
                }
            }
            b'\'' | b'"' | b'`' => {
                i = skip_quoted(text, i);
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    text.len().saturating_sub(1)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tok {
    Word,
    Open,
    Close,
    Interp,
    Other,
}

/// `(kind, start, end)` of the SQL tokens of `text[start..end]` that matter here.
fn tokens(text: &str, start: usize, end: usize) -> Vec<(Tok, usize, usize)> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = start;
    while i < end {
        let c = b[i];
        let next = if i + 1 < end { b[i + 1] } else { 0 };
        if c.is_ascii_whitespace() {
            i += 1;
        } else if (c == b'-' && next == b'-') || c == b'#' {
            i = find(b, b"\n", i).map_or(end, |n| n + 1);
        } else if c == b'/' && next == b'*' {
            i = find(b, b"*/", i + 2).map_or(end, |n| n + 2);
        } else if c == b'$' && next == b'{' {
            let close = interpolation_end(b, i + 1);
            out.push((Tok::Interp, i, close + 1));
            i = close + 1;
        } else if c == b'`' {
            let stop = skip_quoted(b, i);
            out.push((Tok::Word, i, stop));
            i = stop;
        } else if c == b'\'' || c == b'"' {
            let stop = skip_quoted(b, i);
            out.push((Tok::Other, i, stop));
            i = stop;
        } else if c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80 {
            let mut stop = i;
            while stop < end
                && (b[stop].is_ascii_alphanumeric() || b[stop] == b'_' || b[stop] >= 0x80)
            {
                stop += 1;
            }
            out.push((Tok::Word, i, stop));
            i = stop;
        } else if c == b'(' {
            out.push((Tok::Open, i, i + 1));
            i += 1;
        } else if c == b')' {
            out.push((Tok::Close, i, i + 1));
            i += 1;
        } else {
            out.push((Tok::Other, i, i + 1));
            i += 1;
        }
    }
    out
}

fn word_eq(text: &str, start: usize, end: usize, lower_needle: &str) -> bool {
    text[start..end]
        .trim_matches('`')
        .eq_ignore_ascii_case(lower_needle)
}

/// The SQL sections of a `.sqlx` file (outside its config, js and operations blocks).
fn sql_ranges(text: &str) -> Vec<(usize, usize)> {
    match kumosql_sql::split_sqlx_sections(text) {
        Ok(sections) => sections
            .iter()
            .filter(|s| !s.is_block())
            .map(|s| (s.span.start, s.span.end))
            .collect(),
        Err(_) => vec![(0, text.len())],
    }
}

/// Tokenized SQL sections of a `.sqlx` file, reusable across repeated [`cte_bodies_in_tokens`] queries.
fn tokenize_sql_sections(text: &str) -> Vec<Vec<(Tok, usize, usize)>> {
    sql_ranges(text)
        .into_iter()
        .map(|(low, high)| tokens(text, low, high))
        .collect()
}

fn cte_bodies_in_tokens(
    text: &str,
    sections: &[Vec<(Tok, usize, usize)>],
    wanted: &str,
) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    for toks in sections {
        for i in 0..toks.len().saturating_sub(2) {
            let (k0, s0, e0) = toks[i];
            let (k1, s1, e1) = toks[i + 1];
            let (k2, s2, _) = toks[i + 2];
            if k0 != Tok::Word || k1 != Tok::Word || k2 != Tok::Open {
                continue;
            }
            if !word_eq(text, s0, e0, wanted) || !word_eq(text, s1, e1, "as") {
                continue;
            }
            let previous_ok = i > 0 && {
                let (kp, sp, ep) = toks[i - 1];
                (kp == Tok::Word
                    && (word_eq(text, sp, ep, "with") || word_eq(text, sp, ep, "recursive")))
                    || (kp == Tok::Other && &text[sp..ep] == ",")
            };
            if !previous_ok {
                continue;
            }
            let mut depth = 0i32;
            for &(kind, start, _) in &toks[i + 2..] {
                if kind == Tok::Open {
                    depth += 1;
                }
                if kind == Tok::Close {
                    depth -= 1;
                }
                if depth == 0 {
                    found.push((s2 + 1, start));
                    break;
                }
            }
        }
    }
    found
}

/// `(start, end)` of the body of every WITH table named `name` in the SQL of a `.sqlx` file
/// (`start` just past `name AS (`, `end` at its closing parenthesis).
pub fn cte_bodies(text: &str, name: &str) -> Vec<(usize, usize)> {
    let sections = tokenize_sql_sections(text);
    cte_bodies_in_tokens(text, &sections, name)
}

fn interpolation_problem(text: &str) -> String {
    for (kind, start, end) in tokens(text, 0, text.len()) {
        if kind == Tok::Interp && !ref_re().is_match(&text[start..end]) {
            let shown: String = text[start..end].chars().take(60).collect();
            return format!("uses the Dataform expression {shown}");
        }
    }
    String::new()
}

fn dedent(body: &str) -> String {
    let mut lines: Vec<&str> = body.trim_matches('\n').lines().collect();
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    let cut = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start().len())
        .min()
        .unwrap_or(0);
    lines
        .iter()
        .map(|l| {
            if l.trim().is_empty() {
                ""
            } else {
                &l[cut.min(l.len())..]
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim_matches('\n')
        .to_string()
}

// ---------------------------------------------------------------------------------- candidates

/// One copy of a repeated CTE.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Site {
    pub model: String,
    pub path: String,
    pub cte: String,
    pub columns: Vec<String>,
    pub problem: String,
}

impl Site {
    pub fn to_json(&self) -> Value {
        let mut out = json!({"model": self.model, "path": self.path, "cte": self.cte, "columns": self.columns});
        if !self.problem.is_empty() {
            out["problem"] = json!(self.problem);
        }
        out
    }
}

/// An exact-duplicate group with copies that are WITH tables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepeatedCte {
    pub id: String,
    pub sql: String,
    pub node_count: usize,
    pub sites: Vec<Site>,
    /// Copies that are not WITH tables; left as they are.
    pub others: Vec<Value>,
    pub problem: String,
}

impl RepeatedCte {
    pub fn extractable(&self) -> bool {
        self.problem.is_empty() && self.sites.len() >= 2
    }

    pub fn suggested_name(&self) -> String {
        self.sites
            .iter()
            .map(|s| s.cte.clone())
            .min()
            .unwrap_or_else(|| "shared_model".into())
    }

    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "id": self.id, "sql": self.sql, "node_count": self.node_count,
            "sites": self.sites.iter().map(Site::to_json).collect::<Vec<_>>(), "others": self.others,
            "extractable": self.extractable(), "suggested_name": self.suggested_name(),
        });
        if !self.problem.is_empty() {
            out["problem"] = json!(self.problem);
            let tier = self.structural_tier();
            out["tier"] = json!(tier.tier);
            out["unknown_reason"] = json!(tier.unknown_reason);
            if !tier.unlockers.is_empty() {
                out["unlockers"] = json!(tier.unlockers);
            }
        }
        out
    }

    /// Where a group that cannot be extracted stands, from its diagnostic alone: `conditional`
    /// when an input would make it extractable (a compiled graph for a template), else `unknown`,
    /// with the typed reason either way. An extractable group needs its patch checked: see
    /// [`SharedModelPatch::tier`].
    pub fn structural_tier(&self) -> CandidateTier {
        let reason = proof_tiers::group_reason(&self.problem, "group");
        let unlockers = normalize_unlockers(proof_tiers::unlockers_from_reason(&reason));
        CandidateTier {
            group: self.id.clone(),
            tier: if unlockers.is_empty() {
                Tier::Unknown
            } else {
                Tier::Conditional
            },
            proved_by: None,
            unknown_reason: Some(reason),
            unlockers,
            rank: None,
        }
    }
}

/// Where one repeated-CTE candidate stands (see [`crate::proof_tiers`]).
#[derive(Debug, Clone, PartialEq)]
pub struct CandidateTier {
    /// The group's id.
    pub group: String,
    pub tier: Tier,
    /// The costliest route any check of the patch needed (`None` unless proved).
    pub proved_by: Option<ProvedBy>,
    /// Why it is not proved (`None` when proved, or proved but refused).
    pub unknown_reason: Option<VerdictReason>,
    /// Everything that would settle a conditional candidate, cheapest first. All are needed.
    pub unlockers: Vec<Unlocker>,
    /// 1-based position among the conditional candidates (fewest and cheapest unlockers first).
    pub rank: Option<usize>,
}

impl CandidateTier {
    pub fn to_json(&self) -> Value {
        let mut out = json!({"group": self.group, "tier": self.tier});
        if let Some(route) = self.proved_by {
            out["proved_by"] = json!(route);
        }
        if let Some(reason) = &self.unknown_reason {
            out["unknown_reason"] = json!(reason);
        }
        if !self.unlockers.is_empty() {
            out["unlockers"] = json!(self.unlockers);
        }
        if let Some(rank) = self.rank {
            out["rank"] = json!(rank);
        }
        out
    }
}

/// Put candidates in order: proved, then conditional (fewest and cheapest unlockers first, the
/// group id breaking ties), then unknown, then refuted; the order given otherwise. Sets each
/// conditional candidate's `rank`.
pub fn order_candidates(mut candidates: Vec<CandidateTier>) -> Vec<CandidateTier> {
    candidates.sort_by_cached_key(|c| {
        let key = if c.tier == Tier::Conditional {
            proof_tiers::rank_key(&c.unlockers, &c.group)
        } else {
            (0, 0, String::new())
        };
        (c.tier, key)
    });
    let mut rank = 0;
    for candidate in &mut candidates {
        if candidate.tier == Tier::Conditional {
            rank += 1;
            candidate.rank = Some(rank);
        }
    }
    candidates
}

/// Every WITH table named `name` anywhere in the query (subqueries included), with whether its WITH
/// is recursive.
fn find_ctes(query: &Query, name: &str) -> Vec<(Cte, bool)> {
    struct Finder {
        name: String,
        found: Vec<(Cte, bool)>,
    }
    impl Visitor for Finder {
        fn visit_query(&mut self, query: &Query) {
            if let Some(with) = &query.with {
                for cte in &with.ctes {
                    if cte.name.value.eq_ignore_ascii_case(&self.name) {
                        self.found.push((cte.clone(), with.recursive));
                    }
                }
            }
        }
    }
    let mut finder = Finder {
        name: name.to_string(),
        found: Vec::new(),
    };
    walk_query(query, &mut finder);
    finder.found
}

fn cte_ast_problem_in_tree(
    tree: &Query,
    cte: &str,
    allow_bare_reads: bool,
) -> (String, Vec<String>) {
    let fail = |m: String| (m, Vec::new());
    let copies = find_ctes(tree, cte);
    if copies.len() != 1 {
        return fail(format!("defines {} WITH tables named {cte}", copies.len()));
    }
    let (copy, recursive) = &copies[0];
    if *recursive {
        return fail("is in a recursive WITH".into());
    }
    let query = &copy.query;
    if !matches!(query.body, SetExpr::Select(_)) || !query.pipes.is_empty() {
        return fail("is not a single SELECT".into());
    }
    let inner = cte_names(query);
    let outer: BTreeSet<String> = cte_names(tree).difference(&inner).cloned().collect();
    let reads = bare_reads(query);
    let outside: Vec<&String> = reads.iter().filter(|r| outer.contains(*r)).collect();
    if !outside.is_empty() {
        return fail(format!(
            "reads {}, defined elsewhere in the model",
            outside
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !allow_bare_reads {
        if let Some(one) = reads.iter().find(|r| !inner.contains(*r)) {
            return fail(format!("reads {one} without a dataset"));
        }
    }
    let volatile = run_dependent(query);
    if !volatile.is_empty() {
        return fail(volatile);
    }
    let Some(names) = query.output_names() else {
        return fail("does not name every output column once".into());
    };
    let lowered: BTreeSet<String> = names.iter().map(|n| n.to_lowercase()).collect();
    if names.is_empty() || lowered.len() != names.len() || names.iter().any(|n| n.is_empty()) {
        return fail("does not name every output column once".into());
    }
    (String::new(), names)
}

fn cte_ast_problem(model_sql: &str, cte: &str, allow_bare_reads: bool) -> (String, Vec<String>) {
    let Ok(tree) = query_or_error(model_sql) else {
        return ("its query could not be parsed".into(), Vec::new());
    };
    cte_ast_problem_in_tree(&tree, cte, allow_bare_reads)
}

fn site_problem_cached(
    model: &kumosql_pipeline::Model,
    text: Option<&String>,
    cte: &str,
    allow_bare_reads: bool,
    tok_cache: &mut BTreeMap<String, Vec<Vec<(Tok, usize, usize)>>>,
    ast_cache: &mut BTreeMap<String, Option<Query>>,
) -> (String, Vec<String>) {
    let fail = |m: String| (m, Vec::new());
    let Some(path) = model.path.as_deref() else {
        return fail("is not defined in a .sqlx file".into());
    };
    if !path.to_lowercase().ends_with(".sqlx") {
        return fail("is not defined in a .sqlx file".into());
    }
    let Some(text) = text else {
        return fail("its source file is not available".into());
    };
    let sections = tok_cache
        .entry(path.to_string())
        .or_insert_with(|| tokenize_sql_sections(text));
    let spans = cte_bodies_in_tokens(text, sections, cte);
    if spans.len() != 1 {
        return fail(format!("defines {} WITH tables named {cte}", spans.len()));
    }
    let problem = interpolation_problem(&text[spans[0].0..spans[0].1]);
    if !problem.is_empty() {
        return fail(problem);
    }
    let tree = ast_cache
        .entry(model.target.key())
        .or_insert_with(|| query_or_error(&model.sql).ok());
    match tree.as_ref() {
        Some(t) => cte_ast_problem_in_tree(t, cte, allow_bare_reads),
        None => fail("its query could not be parsed".into()),
    }
}

fn site_problem(
    model: &kumosql_pipeline::Model,
    text: Option<&String>,
    cte: &str,
    allow_bare_reads: bool,
) -> (String, Vec<String>) {
    let fail = |m: String| (m, Vec::new());
    if !model
        .path
        .as_deref()
        .is_some_and(|p| p.to_lowercase().ends_with(".sqlx"))
    {
        return fail("is not defined in a .sqlx file".into());
    }
    let Some(text) = text else {
        return fail("its source file is not available".into());
    };
    let spans = cte_bodies(text, cte);
    if spans.len() != 1 {
        return fail(format!("defines {} WITH tables named {cte}", spans.len()));
    }
    let problem = interpolation_problem(&text[spans[0].0..spans[0].1]);
    if !problem.is_empty() {
        return fail(problem);
    }
    cte_ast_problem(&model.sql, cte, allow_bare_reads)
}

fn site_problem_sql(model: &kumosql_pipeline::Model, cte: &str) -> (String, Vec<String>) {
    let fail = |m: String| (m, Vec::new());
    if model.sql.contains("__sqlx_token_") {
        return fail("uses Dataform expressions the prover cannot read".into());
    }
    let spans = cte_bodies(&model.sql, cte);
    if spans.len() != 1 {
        return fail(format!("defines {} WITH tables named {cte}", spans.len()));
    }
    let problem = interpolation_problem(&model.sql[spans[0].0..spans[0].1]);
    if !problem.is_empty() {
        return fail(problem);
    }
    cte_ast_problem(&model.sql, cte, true)
}

fn collect_repeated_ctes_filtered(
    pipeline: &Pipeline,
    min_nodes: usize,
    only_id: Option<&str>,
    mut site_check: impl FnMut(&kumosql_pipeline::Model, &str) -> (String, Vec<String>),
) -> Vec<RepeatedCte> {
    let mut groups = Vec::new();
    for group in kumosql_analysis::duplicate_selects(pipeline, min_nodes) {
        if only_id.is_some_and(|id| group.fingerprint != id) {
            continue;
        }
        let mut item = RepeatedCte {
            id: group.fingerprint.clone(),
            sql: group.sql.clone(),
            node_count: group.node_count,
            sites: Vec::new(),
            others: Vec::new(),
            problem: String::new(),
        };
        for occurrence in &group.occurrences {
            let model = pipeline.models.get(&occurrence.model);
            let (Some(model), Some(cte)) = (model, occurrence.location.strip_prefix("cte:")) else {
                item.others
                    .push(json!({"model": occurrence.model, "location": occurrence.location}));
                continue;
            };
            if item
                .sites
                .iter()
                .any(|s| s.model == occurrence.model && s.cte.eq_ignore_ascii_case(cte))
            {
                continue;
            }
            let path = model.path.clone().unwrap_or_default();
            let (problem, columns) = site_check(model, cte);
            item.sites.push(Site {
                model: occurrence.model.clone(),
                path,
                cte: cte.to_string(),
                columns,
                problem,
            });
        }
        if item.sites.len() < 2 {
            continue;
        }
        refresh_group_problem(&mut item);
        groups.push(item);
    }
    groups
}

fn refresh_group_problem(item: &mut RepeatedCte) {
    item.problem.clear();
    if let Some(bad) = item.sites.iter().find(|s| !s.problem.is_empty()) {
        item.problem = format!("{} in {} {}", bad.cte, bad.model, bad.problem);
    } else if !item.sites.is_empty() {
        let first: BTreeSet<String> = item.sites[0]
            .columns
            .iter()
            .map(|c| c.to_lowercase())
            .collect();
        if item.sites[1..].iter().any(|s| {
            s.columns
                .iter()
                .map(|c| c.to_lowercase())
                .collect::<BTreeSet<_>>()
                != first
        }) {
            item.problem = "the copies name their columns differently".into();
        }
    }
}

fn collect_repeated_ctes(
    pipeline: &Pipeline,
    min_nodes: usize,
    site_check: impl Fn(&kumosql_pipeline::Model, &str) -> (String, Vec<String>),
) -> Vec<RepeatedCte> {
    collect_repeated_ctes_filtered(pipeline, min_nodes, None, site_check)
}

/// Exact-duplicate groups with at least two copies that are WITH tables.
pub fn repeated_ctes(
    pipeline: &Pipeline,
    files: &BTreeMap<String, String>,
    min_nodes: usize,
) -> Vec<RepeatedCte> {
    repeated_in_files(pipeline, files, min_nodes, false)
}

fn repeated_in_files(
    pipeline: &Pipeline,
    files: &BTreeMap<String, String>,
    min_nodes: usize,
    inline: bool,
) -> Vec<RepeatedCte> {
    repeated_in_files_filtered(pipeline, files, min_nodes, inline, None)
}

fn repeated_in_files_filtered(
    pipeline: &Pipeline,
    files: &BTreeMap<String, String>,
    min_nodes: usize,
    inline: bool,
    only_id: Option<&str>,
) -> Vec<RepeatedCte> {
    let mut tok_cache = BTreeMap::new();
    let mut ast_cache = BTreeMap::new();
    collect_repeated_ctes_filtered(pipeline, min_nodes, only_id, |model, cte| {
        let path = model.path.as_deref().unwrap_or("");
        // Inline refs resolve to one-part names when there is no default dataset.
        site_problem_cached(
            model,
            files.get(path),
            cte,
            inline,
            &mut tok_cache,
            &mut ast_cache,
        )
    })
}

/// Find repeated CTEs in inline `(name, sqlx)` pairs. Each name supplies the file stem
/// under `definitions/`. Plain SQL bodies and SQLX declarations are accepted too.
pub fn repeated_ctes_sqlx(
    models: impl IntoIterator<Item = (impl AsRef<str>, impl Into<String>)>,
    min_nodes: usize,
) -> Result<Vec<RepeatedCte>, SharedModelError> {
    let (files, pipeline) = crate::sqltools::named_sqlx(models).map_err(SharedModelError)?;
    Ok(repeated_in_files(&pipeline, &files, min_nodes, true))
}

/// Exact-duplicate CTE groups in a [`Pipeline`] without requiring `.sqlx` file maps.
pub fn repeated_ctes_pipeline(pipeline: &Pipeline, min_nodes: usize) -> Vec<RepeatedCte> {
    collect_repeated_ctes(pipeline, min_nodes, site_problem_sql)
}

/// Exact-duplicate CTE groups across plain `(name, sql)` models without Dataform `.sqlx` files.
pub fn repeated_ctes_sql(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    min_nodes: usize,
) -> Vec<RepeatedCte> {
    let pipeline = Pipeline::from_queries(models, None);
    repeated_ctes_pipeline(&pipeline, min_nodes)
}

// ---------------------------------------------------------------------------------- patch

/// The check of one model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCheck {
    pub model: String,
    /// `edited` or `downstream`.
    pub role: String,
    pub label: String,
    pub reason: String,
    pub assumptions: Vec<String>,
    pub via: Vec<String>,
    /// What the prover established for an edited model (`None` when no proof was attempted or
    /// for a downstream model).
    pub outcome: Option<ProofOutcome>,
    /// Whether the edit may be applied to this model automatically. An edited model is `proven`
    /// only with a permitted admission; a proof that is found but refused is
    /// `proven_with_assumptions`. A downstream model is `unchanged` only when every edited model
    /// it reads is admitted.
    pub admission: Admission,
    /// The route that proved an edited model (`None` when no proof was found).
    pub proved_by: Option<ProvedBy>,
    /// Why an edited model is not proved, in the prover's vocabulary (`None` when a proof was
    /// found, even a refused one, and for a downstream model).
    pub unknown_reason: Option<VerdictReason>,
    /// What would settle an edited model that is not `proven`: all of it is needed.
    pub unlockers: Vec<Unlocker>,
}

impl ModelCheck {
    fn edited(
        model: &str,
        label: &str,
        reason: impl Into<String>,
        assumptions: Vec<String>,
    ) -> Self {
        let reason = reason.into();
        ModelCheck {
            model: model.into(),
            role: "edited".into(),
            label: label.into(),
            admission: Admission::refuse(AdmissionReason::new(
                AdmissionCode::Refused,
                reason.clone(),
            )),
            reason,
            assumptions,
            via: Vec::new(),
            outcome: None,
            proved_by: None,
            unknown_reason: None,
            unlockers: Vec::new(),
        }
    }

    /// An edited model proved by a route that assumes nothing.
    fn proved_without_assumptions(model: &str, route: ProvedBy, reason: &str) -> Self {
        let mut check = ModelCheck::edited(model, PROVEN, reason, Vec::new());
        check.admission = Admission::permit(AdmissionReason::new(AdmissionCode::Proven, reason));
        check.outcome = Some(ProofOutcome::Unconditional);
        check.proved_by = Some(route);
        check
    }

    /// An edited model that stays unknown for a reason outside the prover (a rewrite that could
    /// not be built, a template): the reason is typed from the diagnostic.
    fn unproved(model: &str, why: impl Into<String>) -> Self {
        let why = why.into();
        let reason = proof_tiers::group_reason(&why, &format!("model {model}"));
        let mut check = ModelCheck::edited(model, UNKNOWN, why, Vec::new());
        check.unlockers = normalize_unlockers(proof_tiers::unlockers_from_reason(&reason));
        check.unknown_reason = Some(reason);
        check
    }

    pub fn to_json(&self) -> Value {
        let mut out = json!({"model": self.model, "role": self.role, "label": self.label,
                             "reason": self.reason, "assumptions": self.assumptions,
                             "admission": self.admission});
        if !self.via.is_empty() {
            out["via"] = json!(self.via);
        }
        if let Some(outcome) = self.outcome {
            out["outcome"] = json!(outcome);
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

/// Where a patch stands, from its checks: `proved` when every edited model is proved and
/// admitted; `refuted` when one differs; `conditional` when every obstacle has an unlocker (all
/// of them are then needed); otherwise `unknown`, with the first typed reason.
pub(crate) fn tier_of(group: &str, diagnostics: &[String], checks: &[ModelCheck]) -> CandidateTier {
    let edited: Vec<&ModelCheck> = checks.iter().filter(|c| c.role == "edited").collect();
    let candidate = |tier, proved_by, unknown_reason, unlockers| CandidateTier {
        group: group.to_string(),
        tier,
        proved_by,
        unknown_reason,
        unlockers,
        rank: None,
    };
    if let Some(why) = diagnostics.first() {
        return candidate(
            Tier::Unknown,
            None,
            Some(proof_tiers::group_reason(why, "patch")),
            Vec::new(),
        );
    }
    if edited.is_empty() {
        return candidate(
            Tier::Unknown,
            None,
            Some(proof_tiers::group_reason("no model was checked", "patch")),
            Vec::new(),
        );
    }
    if edited.iter().any(|c| c.label == DIFFERS) {
        return candidate(Tier::Refuted, None, None, Vec::new());
    }
    let open: Vec<&&ModelCheck> = edited.iter().filter(|c| c.label != PROVEN).collect();
    if open.is_empty() {
        let route = edited
            .iter()
            .filter_map(|c| c.proved_by)
            .reduce(ProvedBy::costliest);
        return candidate(Tier::Proved, route, None, Vec::new());
    }
    let reason = open.iter().find_map(|c| c.unknown_reason.clone());
    if open.iter().all(|c| !c.unlockers.is_empty()) {
        let unlockers = normalize_unlockers(
            open.iter()
                .flat_map(|c| c.unlockers.iter().cloned())
                .collect(),
        );
        return candidate(Tier::Conditional, None, reason, unlockers);
    }
    candidate(Tier::Unknown, None, reason, Vec::new())
}

/// The patch may be applied automatically only when every check is admitted (and there is no
/// diagnostic and at least one check).
pub(crate) fn admission_of(diagnostics: &[String], checks: &[ModelCheck]) -> Admission {
    if let Some(d) = diagnostics.first() {
        return Admission::refuse(AdmissionReason::new(AdmissionCode::Refused, d.clone()));
    }
    all_of(
        checks.iter().map(|c| c.admission.clone()),
        Admission::refuse(AdmissionReason::new(
            AdmissionCode::Refused,
            "no model was checked",
        )),
    )
}

/// The patch for one group with its checks. Nothing is written: apply it yourself (`git apply`).
#[derive(Debug, Clone, PartialEq)]
pub struct SharedModelPatch {
    pub group: RepeatedCte,
    pub name: String,
    pub kind: String,
    pub new_file: String,
    /// Path -> new text, for every file the patch writes.
    pub files: BTreeMap<String, String>,
    pub diff: String,
    pub checks: Vec<ModelCheck>,
    pub diagnostics: Vec<String>,
    /// Name, inferred config, lint, reuse and materialization advice.
    pub advice: PatchAdvice,
}

/// What surrounds a patch: how the name and config were chosen, whether they pass the project's
/// rules, whether an existing model could be reused, and view versus table.
#[derive(Debug, Clone, PartialEq)]
pub struct PatchAdvice {
    pub name: crate::shared_model_advice::NameProposal,
    pub config: crate::shared_model_advice::InferredConfig,
    pub lint: crate::shared_model_advice::LintReport,
    pub reuse: Option<crate::shared_model_advice::ReuseProposal>,
    pub reuse_candidates_checked: usize,
    pub materialization: crate::shared_model_advice::Materialization,
}

pub(crate) fn verdict_of(diagnostics: &[String], checks: &[ModelCheck]) -> &'static str {
    if !diagnostics.is_empty() || checks.is_empty() {
        return UNKNOWN;
    }
    let worst = checks
        .iter()
        .map(|c| c.label.as_str())
        .max_by_key(|l| rank(l))
        .unwrap_or(UNKNOWN);
    match worst {
        PROVEN | UNCHANGED => PROVEN,
        PROVEN_WITH_ASSUMPTIONS => PROVEN_WITH_ASSUMPTIONS,
        DIFFERS => DIFFERS,
        _ => UNKNOWN,
    }
}

fn assumptions_of(checks: &[ModelCheck]) -> Vec<String> {
    crate::util::dedup_keep_order(checks.iter().flat_map(|c| c.assumptions.iter().cloned()))
}

impl SharedModelPatch {
    pub fn verdict(&self) -> &'static str {
        verdict_of(&self.diagnostics, &self.checks)
    }

    /// Whether the patch may be applied automatically: every check admitted.
    pub fn admission(&self) -> Admission {
        admission_of(&self.diagnostics, &self.checks)
    }

    pub fn assumptions(&self) -> Vec<String> {
        assumptions_of(&self.checks)
    }

    /// Where the patch stands: proved (and how), conditional (and what would unlock it), or not.
    pub fn tier(&self) -> CandidateTier {
        tier_of(&self.group.id, &self.diagnostics, &self.checks)
    }

    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "group": self.group.to_json(), "name": self.name, "kind": self.kind, "new_file": self.new_file,
            "changed_files": self.files.keys().collect::<Vec<_>>(), "diff": self.diff,
            "verdict": self.verdict(), "assumptions": self.assumptions(), "admission": self.admission(),
            "checks": self.checks.iter().map(ModelCheck::to_json).collect::<Vec<_>>(),
            "diagnostics": self.diagnostics,
            "name_proposal": self.advice.name.to_json(&self.name),
            "inferred_config": self.advice.config.to_json(),
            "lint": self.advice.lint.to_json(),
            "reuse": self.advice.reuse.as_ref().map(ReuseProposal::to_json),
            "reuse_candidates_checked": self.advice.reuse_candidates_checked,
            "materialization": self.advice.materialization.to_json(&self.kind),
        });
        let tier = self.tier();
        out["tier"] = json!(tier.tier);
        if let Some(route) = tier.proved_by {
            out["proved_by"] = json!(route);
        }
        if let Some(reason) = &tier.unknown_reason {
            out["unknown_reason"] = json!(reason);
        }
        if !tier.unlockers.is_empty() {
            out["unlockers"] = json!(tier.unlockers);
        }
        out
    }
}

/// Result of [`extract_shared_cte_sql`]: the extracted CTE SQL, rewritten model SQLs, and checks.
#[derive(Debug, Clone, PartialEq)]
pub struct SharedCteSql {
    pub group: RepeatedCte,
    pub name: String,
    pub shared_sql: String,
    /// Edited model key -> rewritten SQL.
    pub models: BTreeMap<String, String>,
    pub checks: Vec<ModelCheck>,
    pub diagnostics: Vec<String>,
}

impl SharedCteSql {
    pub fn verdict(&self) -> &'static str {
        verdict_of(&self.diagnostics, &self.checks)
    }

    /// Whether the patch may be applied automatically: every check admitted.
    pub fn admission(&self) -> Admission {
        admission_of(&self.diagnostics, &self.checks)
    }

    pub fn assumptions(&self) -> Vec<String> {
        assumptions_of(&self.checks)
    }

    /// Where the extraction stands (see [`SharedModelPatch::tier`]).
    pub fn tier(&self) -> CandidateTier {
        tier_of(&self.group.id, &self.diagnostics, &self.checks)
    }

    pub fn to_json(&self) -> Value {
        json!({
            "group": self.group.to_json(),
            "name": self.name,
            "shared_sql": self.shared_sql,
            "models": self.models,
            "verdict": self.verdict(),
            "assumptions": self.assumptions(),
            "admission": self.admission(),
            "checks": self.checks.iter().map(ModelCheck::to_json).collect::<Vec<_>>(),
            "diagnostics": self.diagnostics,
        })
    }
}

fn model_names(pipeline: &Pipeline) -> BTreeSet<String> {
    pipeline
        .models
        .values()
        .map(|m| m.target.name.to_lowercase())
        .chain(pipeline.sources.values().map(|t| t.name.to_lowercase()))
        .collect()
}

fn folder_of(path: &str) -> String {
    match path.rsplit_once('/') {
        Some((dir, _)) => dir.to_string(),
        None => String::new(),
    }
}

fn join_path(folder: &str, file: &str) -> String {
    if folder.is_empty() {
        file.to_string()
    } else {
        format!("{folder}/{file}")
    }
}

fn free_name(
    wanted: &str,
    taken: &BTreeSet<String>,
    paths: &BTreeSet<String>,
    folder: &str,
) -> Result<String, SharedModelError> {
    let mut candidates = vec![wanted.to_string(), format!("{wanted}_shared")];
    candidates.extend((2..100).map(|i| format!("{wanted}_shared_{i}")));
    candidates
        .into_iter()
        .find(|n| {
            !taken.contains(&n.to_lowercase())
                && !paths.contains(&join_path(folder, &format!("{n}.sqlx")))
        })
        .ok_or_else(|| SharedModelError(format!("no free model name starting with {wanted}")))
}

/// Whether a path of a project is one the reduction reads: SQLX, SQL and JavaScript files and
/// the Dataform settings files, outside hidden folders and `node_modules`.
pub fn is_project_file(path: &str) -> bool {
    let lower = path.to_lowercase();
    let name = lower.rsplit('/').next().unwrap_or("");
    !path
        .split('/')
        .any(|part| part.starts_with('.') || part == "node_modules")
        && (PROJECT_SUFFIXES.iter().any(|s| name.ends_with(s)) || CONFIG_FILES.contains(&name))
}

/// The Dataform files of a project folder as `{relative posix path: text}` (read only).
pub fn read_project_files(root: &Path) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    fn visit(dir: &Path, root: &Path, files: &mut BTreeMap<String, String>) {
        let Ok(entries) = kumosql_core::fs_paths::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name == "node_modules" {
                continue;
            }
            if path.is_dir() {
                visit(&path, root, files);
                continue;
            }
            let lower = name.to_lowercase();
            if PROJECT_SUFFIXES.iter().any(|s| lower.ends_with(s))
                || CONFIG_FILES.contains(&lower.as_str())
            {
                if let (Ok(text), Ok(relative)) = (
                    kumosql_core::fs_paths::read_to_string(&path),
                    path.strip_prefix(root),
                ) {
                    let key = relative
                        .components()
                        .map(|c| c.as_os_str().to_string_lossy().to_string())
                        .collect::<Vec<_>>()
                        .join("/");
                    files.insert(key, text);
                }
            }
        }
    }
    visit(root, root, &mut files);
    files
}

/// `after_sql` with every read of the shared model replaced by its query, or why not.
pub(crate) fn inline(
    after_sql: &str,
    shared_key: &str,
    shared_sql: &str,
) -> Result<String, String> {
    let mut tree =
        query_or_error(after_sql).map_err(|e| format!("the query could not be parsed: {e}"))?;
    let body =
        query_or_error(shared_sql).map_err(|e| format!("the query could not be parsed: {e}"))?;
    let wanted = shared_key.to_lowercase();
    let captured = !cte_names(&tree).is_disjoint(&bare_reads(&body));
    let resolve = |name: &str| (name.to_lowercase() == wanted).then(|| wanted.clone());
    let mut swap = |_: &ObjectName, alias: Option<&Ident>, key: &str| {
        if captured {
            return Err(crate::sqltools::ReplaceError::Captured(key.to_string()));
        }
        Ok(Some(TableFactor::Derived {
            subquery: Box::new(body.clone()),
            alias: Some(Ident::new(crate::sqltools::alias_of(alias, key))),
            sample: None,
        }))
    };
    match crate::sqltools::replace_in_query(&mut tree, &resolve, &mut swap) {
        Err(crate::sqltools::ReplaceError::Captured(_)) => {
            Err("a WITH table of the model has the name of a table the new model reads".into())
        }
        Err(e) => Err(e.to_string()),
        Ok(0) => Err("the edited query does not read the new model".into()),
        Ok(_) => Ok(print(&tree)),
    }
}

pub(crate) fn check(
    prove: &dyn Fn(&str, &str) -> EquivalenceResult,
    model: &str,
    before: &str,
    after: &str,
    options: Option<&ProveOptions>,
    authority: Authority,
) -> ModelCheck {
    if before.contains("__sqlx_token_") || after.contains("__sqlx_token_") {
        return ModelCheck::unproved(
            model,
            "the model uses Dataform expressions the prover cannot read",
        );
    }
    // the cheap route, for the default prover only (a caller's prover is asked as before)
    if options.is_some() {
        if let (Some(b), Some(a)) = (single_query(before), single_query(after)) {
            if proof_tiers::congruent(&b, &a) {
                return ModelCheck::proved_without_assumptions(
                    model,
                    ProvedBy::Congruence,
                    "the same query once aliases are renamed",
                );
            }
        }
    }
    let result = prove(before, after);
    // A caller-supplied prover does not say which options produced its answer, so its proof
    // cannot be classified: it is reported, never admitted.
    let decision =
        options.map(|o| decide_proof(model, before, after, &result, o, authority, false));
    let mut out = match result.status {
        EquivalenceStatus::Proven => {
            let admitted = decision.as_ref().is_some_and(|d| d.admission.permitted);
            let label = if admitted {
                PROVEN
            } else {
                PROVEN_WITH_ASSUMPTIONS
            };
            let mut check = ModelCheck::edited(model, label, result.reason, result.assumptions);
            // keep a conditional proof's premises with it
            check.assumptions.extend(result.conditional_assumptions);
            check.proved_by = Some(ProvedBy::Prover);
            check
        }
        EquivalenceStatus::NotEquivalent => {
            ModelCheck::edited(model, DIFFERS, result.reason, Vec::new())
        }
        EquivalenceStatus::Unknown => {
            let mut check = ModelCheck::edited(model, UNKNOWN, result.reason, Vec::new());
            check.assumptions.extend(result.conditional_assumptions);
            // the facts it would hold under come with a generated check each
            let mut unlockers = proof_tiers::unlockers_from_conditions(
                result
                    .conditions
                    .iter()
                    .map(|c| (c.text.as_str(), c.check_sql.as_str())),
            );
            let reason = result
                .unknown_reason
                .clone()
                .unwrap_or_else(|| proof_tiers::unknown_reason_of(&check.reason, "model"));
            if unlockers.is_empty() {
                unlockers = proof_tiers::unlockers_from_reason(&reason);
            }
            check.unlockers = unlockers;
            check.unknown_reason = Some(reason);
            check
        }
    };
    match decision {
        Some(d) => {
            out.outcome = Some(d.outcome);
            if out.label == PROVEN_WITH_ASSUMPTIONS {
                // a proof that is found but refused: what would admit it
                let mut unlockers = proof_tiers::unlockers_from_decisions(std::slice::from_ref(&d));
                if unlockers.is_empty() {
                    if let Some(refusal) = d.admission.reasons.first() {
                        unlockers.push(Unlocker::assumption(&refusal.detail, ""));
                    }
                }
                out.unlockers = normalize_unlockers(unlockers);
            } else if out.label == UNKNOWN {
                out.unlockers
                    .extend(proof_tiers::unlockers_from_decisions(std::slice::from_ref(
                        &d,
                    )));
                out.unlockers = normalize_unlockers(std::mem::take(&mut out.unlockers));
            }
            out.admission = d.admission;
        }
        None => {
            out.admission = Admission::refuse(AdmissionReason::new(
                AdmissionCode::Refused,
                "a caller-supplied prover gives no options to classify its proof",
            ));
        }
    }
    out
}

/// Options of [`extract_shared_model`].
#[derive(Default)]
pub struct ExtractOptions<'a> {
    /// The new model's name (default: the CTE name).
    pub name: Option<String>,
    /// `view` or `table` (default: the materialization advice, see [`PatchAdvice::materialization`]).
    pub kind: Option<String>,
    /// The project already loaded from `files`.
    pub pipeline: Option<&'a Pipeline>,
    /// `prove(old_sql, new_sql)` (default: the prover with the facts the project declares).
    /// A caller-supplied prover's answers are reported but never admitted: nothing says which
    /// options produced them.
    pub prove: Option<&'a dyn Fn(&str, &str) -> EquivalenceResult>,
    pub min_nodes: Option<usize>,
    /// What an edited model's proof may rest on beyond an unconditional proof. The default admits
    /// only unconditional proofs.
    pub admission: AdmissionPolicy,
    /// The project's convention file ([`kumosql_pipeline::conventions`]): name prefix and pattern,
    /// required tags, description and schema rules. The patch is linted against it.
    pub conventions: Option<&'a kumosql_pipeline::conventions::Conventions>,
    /// Model key to cron expressions, for the view-or-table advice (default: tags only).
    pub schedules: Option<&'a BTreeMap<String, Vec<String>>>,
}

pub(crate) fn rewrite_cte_bodies(text: &str, sites: &[&Site], ref_expr: &str) -> String {
    let mut out = text.to_string();
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for site in sites {
        let spans = cte_bodies(&out, &site.cte);
        let Some(&(low, high)) = spans.first() else {
            continue;
        };
        let line_start = out[..low].rfind('\n').map_or(0, |i| i + 1);
        let indent: String = out[line_start..]
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let columns = site
            .columns
            .iter()
            .map(|c| kumosql_sql::printer::ident_to_sql(&Ident::new(c.clone())))
            .collect::<Vec<_>>()
            .join(", ");
        edits.push((
            low,
            high,
            format!("\n{indent}  SELECT {columns}\n{indent}  FROM {ref_expr}\n{indent}"),
        ));
    }
    edits.sort_by_key(|e| std::cmp::Reverse(e.0));
    for (low, high, replacement) in edits {
        out = format!("{}{}{}", &out[..low], replacement, &out[high..]);
    }
    out
}

/// `before` with each model that holds a copy of the repeated WITH table rewritten in memory to
/// read `ref_expr` (a table named `shared_name`) instead, from the SQL the project holds. Also
/// returns the rewritten queries by model key.
pub(crate) fn rewrite_consumers_from_sql(
    before: &Pipeline,
    group: &RepeatedCte,
    shared_name: &str,
    ref_expr: &str,
) -> Result<(Pipeline, BTreeMap<String, String>), String> {
    let wanted = shared_name.to_lowercase();
    let mut by_model: BTreeMap<&str, Vec<&Site>> = BTreeMap::new();
    for site in &group.sites {
        by_model.entry(site.model.as_str()).or_default().push(site);
    }
    let mut rewritten = BTreeMap::new();
    let mut after = before.clone();
    for (model_key, sites) in by_model {
        let sql = &before.models[model_key].sql;
        if query_or_error(sql).is_ok_and(|tree| cte_names(&tree).contains(&wanted)) {
            return Err(format!(
                "{model_key} has a WITH table named like the new model"
            ));
        }
        let new_sql = rewrite_cte_bodies(sql, &sites, ref_expr);
        if let Some(m) = after.models.get_mut(model_key) {
            m.sql = new_sql.clone();
            m.raw_text = new_sql.clone();
        }
        rewritten.insert(model_key.to_string(), new_sql);
    }
    after.invalidate();
    Ok((after, rewritten))
}

/// The patched project for the prover, built in memory from the SQL the project holds: each
/// edited model's query with the repeated WITH table replaced by a read of the new model, and the
/// new model holding the first copy's body. Returns it with the new model's key.
///
/// A model of a compiled graph (`Pipeline::compiled_keys`) holds its fully compiled SQL in
/// `model.sql`; its `.sqlx` file still holds template syntax, which the loader can only mask.
/// The proof therefore never goes through the patched files for such a model.
fn patched_from_sql(
    before: &Pipeline,
    group: &RepeatedCte,
    name: &str,
) -> Result<(Pipeline, String, BTreeMap<String, String>, String), String> {
    let ref_expr = kumosql_sql::printer::ident_to_sql(&Ident::new(name.to_string()));
    let first = &group.sites[0];
    let first_sql = &before.models[&first.model].sql;
    let Some(&(start, end)) = cte_bodies(first_sql, &first.cte).first() else {
        return Err(format!(
            "{} could not be found in the compiled query of {}",
            first.cte, first.model
        ));
    };
    let shared_sql = dedent(&first_sql[start..end]);
    let (mut after, rewritten) = rewrite_consumers_from_sql(before, group, name, &ref_expr)?;
    let shared_target = kumosql_pipeline::Target::from_key(name);
    let shared_key = shared_target.key();
    after.models.insert(
        shared_key.clone(),
        kumosql_pipeline::Model::new(
            shared_target,
            kumosql_pipeline::ModelKind::Sql,
            shared_sql.clone(),
        ),
    );
    after.invalidate();
    Ok((after, shared_key, rewritten, shared_sql))
}

/// The cheap routes for one consumer of an extraction, before the prover: by construction (the
/// copies were the shared query, read back through an identity projection) or by congruence (the
/// same query once aliases are renamed). `None` sends the pair to the prover.
fn extraction_route(
    before_sql: &str,
    inlined_sql: &str,
    shared_sql: &str,
    ctes: &[String],
) -> Option<(ProvedBy, &'static str)> {
    if [before_sql, inlined_sql, shared_sql]
        .iter()
        .any(|sql| sql.contains("__sqlx_token_"))
    {
        return None;
    }
    let before = single_query(before_sql)?;
    let after = single_query(inlined_sql)?;
    let shared = single_query(shared_sql)?;
    if proof_tiers::by_construction(&before, &after, &shared, ctes) {
        Some((
            ProvedBy::ByConstruction,
            "the shared model is the repeated query, read through an identity projection",
        ))
    } else if proof_tiers::extraction_congruent(&before, &after, ctes) {
        Some((
            ProvedBy::Congruence,
            "the same query once aliases are renamed",
        ))
    } else {
        None
    }
}

pub(crate) fn verify_extraction(
    before: &Pipeline,
    after: &Pipeline,
    shared_key: &str,
    group: &RepeatedCte,
    options: &ExtractOptions<'_>,
) -> Vec<ModelCheck> {
    let schema = crate::pipeline_equivalence::prover_schema(before);
    let downstream = before.downstream();
    verify_extraction_with(
        before,
        after,
        shared_key,
        group,
        options,
        &schema,
        &downstream,
    )
}

fn verify_extraction_with(
    before: &Pipeline,
    after: &Pipeline,
    shared_key: &str,
    group: &RepeatedCte,
    options: &ExtractOptions<'_>,
    schema: &kumosql_prover::ProverSchema,
    downstream: &BTreeMap<String, BTreeSet<String>>,
) -> Vec<ModelCheck> {
    let prove_options = ProveOptions::default().with_schema(schema.clone());
    let default_prove = |old: &str, new: &str| prove_equivalent(old, new, &prove_options);
    let (prove, assess_with): (&dyn Fn(&str, &str) -> EquivalenceResult, _) = match options.prove {
        Some(p) => (p, None),
        None => (&default_prove, Some(&prove_options)),
    };
    let authority = Authority::from(options.admission);
    let shared_sql = after.models[shared_key].sql.clone();
    let edited: BTreeSet<String> = group.sites.iter().map(|s| s.model.clone()).collect();
    let mut checks = Vec::new();
    for key in &edited {
        let Some(model) = after.models.get(key) else {
            checks.push(ModelCheck::edited(
                key,
                UNKNOWN,
                "the model is missing after the patch",
                Vec::new(),
            ));
            continue;
        };
        match inline(&model.sql, shared_key, &shared_sql) {
            Err(why) => checks.push(ModelCheck::unproved(key, why)),
            Ok(inlined) => {
                let ctes: Vec<String> = group
                    .sites
                    .iter()
                    .filter(|s| s.model == *key)
                    .map(|s| s.cte.clone())
                    .collect();
                let cheap = assess_with.and_then(|_| {
                    extraction_route(&before.models[key].sql, &inlined, &shared_sql, &ctes)
                });
                match cheap {
                    Some((route, why)) => {
                        checks.push(ModelCheck::proved_without_assumptions(key, route, why))
                    }
                    None => checks.push(check(
                        prove,
                        key,
                        &before.models[key].sql,
                        &inlined,
                        assess_with,
                        authority,
                    )),
                }
            }
        }
    }
    let status: BTreeMap<String, ModelCheck> = checks
        .iter()
        .map(|c| (c.model.clone(), c.clone()))
        .collect();
    let mut via: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for origin in &edited {
        let mut seen: BTreeSet<String> = BTreeSet::from([origin.clone()]);
        let mut todo = vec![origin.clone()];
        while let Some(node) = todo.pop() {
            for child in downstream.get(&node).into_iter().flatten() {
                if seen.insert(child.clone()) {
                    todo.push(child.clone());
                    via.entry(child.clone()).or_default().insert(origin.clone());
                }
            }
        }
    }
    for (node, origins) in via {
        if status.contains_key(&node) {
            continue;
        }
        let proven = origins
            .iter()
            .all(|o| matches!(status[o].label.as_str(), PROVEN | PROVEN_WITH_ASSUMPTIONS));
        let inherited: Vec<String> = if proven {
            crate::util::dedup_keep_order(
                origins
                    .iter()
                    .flat_map(|o| status[o].assumptions.iter().cloned()),
            )
        } else {
            Vec::new()
        };
        // Its text is unchanged; its rows are the same only as far as its inputs are: it inherits
        // their admission and is `unchanged` only when every one is admitted.
        let admission = all_of(
            origins.iter().map(|o| status[o].admission.clone()),
            Admission::refuse(AdmissionReason::new(AdmissionCode::Refused, "no input")),
        );
        let (label, reason) = if proven && admission.permitted {
            (
                UNCHANGED,
                "every edited model it reads returns the same rows",
            )
        } else if proven {
            (
                PROVEN_WITH_ASSUMPTIONS,
                "every edited model it reads is proved to return the same rows, but not every proof is admitted",
            )
        } else {
            (UNKNOWN, "an edited model it reads was not proven")
        };
        checks.push(ModelCheck {
            model: node,
            role: "downstream".into(),
            label: label.into(),
            reason: reason.into(),
            assumptions: inherited,
            via: origins.into_iter().collect(),
            outcome: None,
            admission,
            proved_by: None,
            unknown_reason: None,
            unlockers: Vec::new(),
        });
    }
    checks
}

/// Extract repeated CTE `group_id` from plain `(name, sql)` models into a shared SQL query,
/// returning the shared SQL, rewritten `(name -> sql)` map, and prover checks.
pub fn extract_shared_cte_sql(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    group_id: &str,
    options: &ExtractOptions<'_>,
) -> Result<SharedCteSql, SharedModelError> {
    if let Some(name) = &options.name {
        if !name_re().is_match(name) {
            return Err(SharedModelError(
                "the model name must be letters, digits and underscores, starting with a letter or underscore".into(),
            ));
        }
    }
    let loaded;
    let before = match options.pipeline {
        Some(p) => p,
        None => {
            loaded = Pipeline::from_queries(models, None);
            &loaded
        }
    };
    let group = repeated_ctes_pipeline(before, options.min_nodes.unwrap_or(12))
        .into_iter()
        .find(|g| g.id == group_id)
        .ok_or_else(|| {
            SharedModelError("no repeated WITH table with that id in this project".into())
        })?;
    if !group.extractable() {
        return Err(SharedModelError(if group.problem.is_empty() {
            "this group cannot be extracted".into()
        } else {
            group.problem.clone()
        }));
    }
    let mut taken = model_names(before);
    for site in &group.sites {
        if let Some(model) = before.models.get(&site.model) {
            if let Ok(tree) = query_or_error(&model.sql) {
                taken.extend(cte_names(&tree));
            }
        }
    }
    let wanted = options
        .name
        .clone()
        .unwrap_or_else(|| group.suggested_name());
    if let Some(name) = &options.name {
        if model_names(before).contains(&name.to_lowercase()) {
            return Err(SharedModelError(format!(
                "a table named {name} already exists in the project"
            )));
        }
    }
    let name = free_name(&wanted, &taken, &BTreeSet::new(), "")?;
    let (after, shared_key, rewritten, shared_sql) = patched_from_sql(before, &group, &name)
        .map_err(|why| SharedModelError(format!("cannot build the patched queries: {why}")))?;
    let checks = verify_extraction(before, &after, &shared_key, &group, options);
    Ok(SharedCteSql {
        group,
        name,
        shared_sql,
        models: rewritten,
        checks,
        diagnostics: Vec::new(),
    })
}

/// Extract a group from [`repeated_ctes_sqlx`] into a checked, in-memory SQLX patch.
/// The supplied pairs always determine the pipeline, even if `options.pipeline` is set.
pub fn extract_shared_model_sqlx(
    models: impl IntoIterator<Item = (impl AsRef<str>, impl Into<String>)>,
    group_id: &str,
    options: &ExtractOptions<'_>,
) -> Result<SharedModelPatch, SharedModelError> {
    let (files, pipeline) = crate::sqltools::named_sqlx(models).map_err(SharedModelError)?;
    extract_from_files(&files, &pipeline, group_id, options, true)
}

/// The patch that moves repeated CTE `group_id` into a new model, checked by the prover. `files` is
/// the project as `{relative path: text}`; it is never written.
pub fn extract_shared_model(
    files: &BTreeMap<String, String>,
    group_id: &str,
    options: &ExtractOptions<'_>,
) -> Result<SharedModelPatch, SharedModelError> {
    let loaded;
    let before = match options.pipeline {
        Some(p) => p,
        None => {
            loaded = load_from_files(files, None).map_err(|e| SharedModelError(e.to_string()))?;
            &loaded
        }
    };
    extract_from_files(files, before, group_id, options, false)
}

fn extract_from_files(
    files: &BTreeMap<String, String>,
    before: &Pipeline,
    group_id: &str,
    options: &ExtractOptions<'_>,
    inline: bool,
) -> Result<SharedModelPatch, SharedModelError> {
    if let Some(kind) = &options.kind {
        if !KINDS.contains(&kind.as_str()) {
            return Err(SharedModelError(format!(
                "kind must be one of {}",
                KINDS.join(", ")
            )));
        }
    }
    let conventions = options.conventions.cloned().unwrap_or_default();
    if let Some(name) = &options.name {
        if !name_re().is_match(name) {
            return Err(SharedModelError(
                "the model name must be letters, digits and underscores, starting with a letter or underscore".into(),
            ));
        }
    }
    let group = repeated_in_files_filtered(
        before,
        files,
        options.min_nodes.unwrap_or(12),
        inline,
        Some(group_id),
    )
    .into_iter()
    .next()
    .ok_or_else(|| {
        SharedModelError("no repeated WITH table with that id in this project".into())
    })?;
    if !group.extractable() {
        return Err(SharedModelError(if group.problem.is_empty() {
            "this group cannot be extracted".into()
        } else {
            group.problem.clone()
        }));
    }
    let first = &group.sites[0];
    let folder = folder_of(&first.path);
    let mut taken = model_names(before);
    let materialization = advise_materialization(before, &group, options.schedules);
    let kind = options
        .kind
        .clone()
        .unwrap_or_else(|| materialization.recommended.clone());
    let proposal = propose_name(&group, &conventions, !conventions.is_empty());
    let wanted = options
        .name
        .clone()
        .unwrap_or_else(|| proposal.name.clone());
    if let Some(name) = &options.name {
        if taken.contains(&name.to_lowercase()) {
            return Err(SharedModelError(format!(
                "a table named {name} already exists in the project"
            )));
        }
    }
    if inline {
        // A one-part ref to the new model must not bind to a local CTE or shadow a source.
        for model in before.models.values() {
            if let Ok(tree) = query_or_error(&model.sql) {
                taken.extend(cte_names(&tree));
                taken.extend(bare_reads(&tree));
            }
        }
    }
    let paths: BTreeSet<String> = files.keys().cloned().collect();
    let name = free_name(&wanted, &taken, &paths, &folder)?;
    let new_file = join_path(&folder, &format!("{name}.sqlx"));
    let first_text = &files[&first.path];
    let (start, end) = cte_bodies(first_text, &first.cte)[0];
    let shared_body = dedent(&first_text[start..end]);
    let config = infer_config(before, &group, &name, &proposal, &conventions, inline);
    let new_text = format!("{}\n\n{shared_body}\n", config.block(&kind));

    let mut by_path: BTreeMap<&String, Vec<&Site>> = BTreeMap::new();
    for site in &group.sites {
        by_path.entry(&site.path).or_default().push(site);
    }
    let ref_expr = ref_expression(&name, config.schema.as_deref(), config.two_part_ref);
    let mut changed: BTreeMap<String, String> = BTreeMap::new();
    for (path, sites) in by_path {
        changed.insert(
            path.clone(),
            rewrite_cte_bodies(&files[path], &sites, &ref_expr),
        );
    }
    changed.insert(new_file.clone(), new_text);
    let diff: String = changed
        .iter()
        .map(|(path, after)| {
            crate::util::unified_diff(path, files.get(path).map(String::as_str), Some(after))
        })
        .collect();
    let mut patched = files.clone();
    patched.extend(changed.iter().map(|(k, v)| (k.clone(), v.clone())));
    let mut diagnostics = Vec::new();
    let after = match load_from_files(&patched, None) {
        Ok(p) => p,
        Err(error) => {
            diagnostics.push(format!("the patched project could not be loaded: {error}"));
            return Ok(SharedModelPatch {
                group,
                name,
                kind,
                new_file,
                files: changed,
                diff,
                checks: Vec::new(),
                diagnostics,
                advice: PatchAdvice::new(proposal, config, materialization),
            });
        }
    };
    let shared_key = after
        .models
        .iter()
        .find(|(_, m)| m.path.as_deref() == Some(new_file.as_str()))
        .map(|(k, _)| k.clone());
    if shared_key.is_none() {
        diagnostics.push(format!("{new_file} did not load as a model"));
    }
    let before_codes: BTreeSet<(String, String)> = before
        .all_diagnostics()
        .iter()
        .map(|d| (d.model.clone(), d.code.clone()))
        .collect();
    for d in after.all_diagnostics() {
        // a compiled model is read from the graph, not from the patched file: what the raw
        // loader makes of its template text says nothing about the patch
        if before.compiled_keys.contains(&d.model) {
            continue;
        }
        if !before_codes.contains(&(d.model.clone(), d.code.clone()))
            && matches!(
                d.code.as_str(),
                "parse_error" | "no_query" | "duplicate_model"
            )
        {
            diagnostics.push(format!("{}: {}", d.model, d.message));
        }
    }
    let Some(shared_key) = shared_key.filter(|_| diagnostics.is_empty()) else {
        return Ok(SharedModelPatch {
            group,
            name,
            kind,
            new_file,
            files: changed,
            diff,
            checks: Vec::new(),
            diagnostics,
            advice: PatchAdvice::new(proposal, config, materialization),
        });
    };
    // A copy in a compiled model is proved on the graph's SQL: the patched file would only be
    // read back with its template syntax masked.
    let checks = if group
        .sites
        .iter()
        .any(|s| before.compiled_keys.contains(&s.model))
    {
        // the name only has to be free in the queries the prover reads
        let mut taken = model_names(before);
        for site in &group.sites {
            if let Ok(tree) = query_or_error(&before.models[&site.model].sql) {
                taken.extend(cte_names(&tree));
            }
        }
        let proof_name = free_name(&name, &taken, &BTreeSet::new(), "");
        match proof_name
            .map_err(|e| e.0)
            .and_then(|n| patched_from_sql(before, &group, &n))
        {
            Ok((proof_after, proof_key, _, _)) => {
                verify_extraction(before, &proof_after, &proof_key, &group, options)
            }
            Err(why) => {
                diagnostics.push(format!("cannot build the patched queries: {why}"));
                Vec::new()
            }
        }
    } else {
        verify_extraction(before, &after, &shared_key, &group, options)
    };
    let mut advice = PatchAdvice::new(proposal, config, materialization);
    advice.lint = lint_patch(before, &after, &shared_key, &conventions);
    let (reuse, tried) = find_reuse(
        before,
        files,
        &group,
        options,
        advice.config.two_part_ref,
        inline,
    );
    advice.reuse = reuse;
    advice.reuse_candidates_checked = tried;
    Ok(SharedModelPatch {
        group,
        name,
        kind,
        new_file,
        files: changed,
        diff,
        checks,
        diagnostics,
        advice,
    })
}

/// Most extractable groups [`candidate_tiers`] proves in one call: each is a full patch check.
pub const MAX_TIERED_GROUPS: usize = 25;

/// The candidates of [`candidate_tiers`], ordered, and the groups left unchecked.
#[derive(Debug, Clone, PartialEq)]
pub struct TierReport {
    /// Proved, then conditional (ranked), then unknown, then refuted.
    pub candidates: Vec<CandidateTier>,
    /// Extractable groups beyond [`MAX_TIERED_GROUPS`], whose patch was not checked.
    pub unchecked: Vec<String>,
}

/// Where every group stands. A group that cannot be extracted is placed from its diagnostic; an
/// extractable one by checking its patch (the first [`MAX_TIERED_GROUPS`], in the order given).
/// Nothing is written, and a conditional group is never applied: its patch keeps the admission
/// [`ExtractOptions::admission`] gives it.
pub fn candidate_tiers(
    files: &BTreeMap<String, String>,
    groups: &[RepeatedCte],
    options: &ExtractOptions<'_>,
) -> TierReport {
    let mut candidates = Vec::new();
    let mut unchecked = Vec::new();
    let mut checked = 0;
    for group in groups {
        if !group.extractable() {
            candidates.push(group.structural_tier());
            continue;
        }
        if checked >= MAX_TIERED_GROUPS {
            unchecked.push(group.id.clone());
            continue;
        }
        checked += 1;
        let probe = ExtractOptions {
            name: None,
            kind: options.kind.clone(),
            pipeline: options.pipeline,
            prove: options.prove,
            min_nodes: options.min_nodes,
            admission: options.admission,
            conventions: options.conventions,
            schedules: options.schedules,
        };
        candidates.push(match extract_shared_model(files, &group.id, &probe) {
            Ok(patch) => patch.tier(),
            Err(error) => CandidateTier {
                group: group.id.clone(),
                tier: Tier::Unknown,
                proved_by: None,
                unknown_reason: Some(proof_tiers::group_reason(&error.0, "group")),
                unlockers: Vec::new(),
                rank: None,
            },
        });
    }
    TierReport {
        candidates: order_candidates(candidates),
        unchecked,
    }
}

/// Result of running a batch of shared-model extractions for a plan step.
pub(crate) struct BatchOutcome {
    pub extracted: Vec<Value>,
    pub notes: Vec<String>,
    pub failed: bool,
    pub step_verdict: Option<String>,
}

fn sql_has_with(sql: &str) -> bool {
    tokenize_sql_sections(sql).iter().any(|toks| {
        toks.iter()
            .any(|&(k, s, e)| k == Tok::Word && word_eq(sql, s, e, "with"))
    })
}

fn declaration_stub(target: &kumosql_pipeline::Target) -> String {
    let mut fields = vec!["  type: \"declaration\"".to_string()];
    if !target.database.is_empty() {
        fields.push(format!(
            "  database: {}",
            crate::shared_model_advice::js_string(&target.database)
        ));
    }
    if !target.schema.is_empty() {
        fields.push(format!(
            "  schema: {}",
            crate::shared_model_advice::js_string(&target.schema)
        ));
    }
    fields.push(format!(
        "  name: {}",
        crate::shared_model_advice::js_string(&target.name)
    ));
    format!("config {{\n{}\n}}\n", fields.join(",\n"))
}

fn stub_for_model(m: &kumosql_pipeline::Model) -> Option<String> {
    if let Some(origin) = &m.target_origin {
        if !origin.computed.is_empty() {
            return None;
        }
        let t = &origin.logical;
        let kind = if m.kind == kumosql_pipeline::ModelKind::Assertion {
            "assertion"
        } else {
            "view"
        };
        let mut fields = vec![format!("  type: \"{kind}\"")];
        if !t.database.is_empty() {
            fields.push(format!(
                "  database: {}",
                crate::shared_model_advice::js_string(&t.database)
            ));
        }
        if !t.schema.is_empty() {
            fields.push(format!(
                "  schema: {}",
                crate::shared_model_advice::js_string(&t.schema)
            ));
        }
        fields.push(format!(
            "  name: {}",
            crate::shared_model_advice::js_string(&t.name)
        ));
        Some(format!(
            "config {{\n{}\n}}\n\nSELECT 1\n",
            fields.join(",\n")
        ))
    } else {
        Some(declaration_stub(&m.target))
    }
}

/// Extract repeated CTE groups in a single batch for `apply-plan` / `plan-refactor`, reusing the
/// pipeline, repeated-CTE index, downstream graph, and prover schema across iterations and
/// validating each extraction with a minimal incremental load (falling back to a full load on any
/// error or diagnostic). Skips discarded `lint_patch`, `find_reuse`, and unified diffs.
#[allow(clippy::too_many_arguments)]
pub(crate) fn extract_shared_model_batch(
    state: &mut BTreeMap<String, String>,
    initial_pipeline: Option<&Pipeline>,
    initial_groups: Option<Vec<RepeatedCte>>,
    group_arg: &str,
    name_opt: Option<&str>,
    kind_opt: Option<&str>,
    min_nodes: usize,
    max_groups: usize,
    budget_exhausted: impl Fn() -> bool,
) -> Result<BatchOutcome, SharedModelError> {
    let all = group_arg == "all";
    let mut before: Pipeline = match initial_pipeline {
        Some(p) => p.clone(),
        None => load_from_files(state, None).map_err(|e| SharedModelError(e.to_string()))?,
    };
    let mut groups_by_id: BTreeMap<String, RepeatedCte> = BTreeMap::new();
    let ids: Vec<String> = if all {
        let groups = match initial_groups {
            Some(g) => g,
            None => repeated_ctes(&before, state, min_nodes),
        };
        let mut chosen = Vec::new();
        for g in groups {
            if g.extractable() && chosen.len() < max_groups {
                chosen.push(g.id.clone());
                groups_by_id.insert(g.id.clone(), g);
            }
        }
        chosen
    } else {
        vec![group_arg.to_string()]
    };

    let mut extracted = Vec::new();
    let mut notes = Vec::new();
    let mut failed = false;
    let conventions = kumosql_pipeline::conventions::Conventions::default();
    let opts = ExtractOptions {
        kind: kind_opt.map(str::to_string),
        min_nodes: Some(min_nodes),
        ..ExtractOptions::default()
    };

    if let Some(k) = kind_opt {
        if !KINDS.contains(&k) {
            return Ok(BatchOutcome {
                extracted,
                notes: vec![format!("kind must be one of {}", KINDS.join(", "))],
                failed: true,
                step_verdict: None,
            });
        }
    }
    if !all {
        if let Some(n) = name_opt {
            if !name_re().is_match(n) {
                return Ok(BatchOutcome {
                    extracted,
                    notes: vec![
                        "the model name must be letters, digits and underscores, starting with a letter or underscore"
                            .into(),
                    ],
                    failed: true,
                    step_verdict: None,
                });
            }
        }
    }

    // Collect config & JS helper files once for incremental mini-loads (skip JS model definitions).
    let base_mini: BTreeMap<String, String> = state
        .iter()
        .filter(|(p, _)| {
            let lower = p.to_lowercase();
            let file = lower.rsplit('/').next().unwrap_or("");
            CONFIG_FILES.contains(&file)
                || (lower.ends_with(".js") && !lower.starts_with("definitions/"))
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    let mut taken = model_names(&before);
    let mut paths: BTreeSet<String> = state.keys().cloned().collect();
    let mut cached_downstream = before.downstream();
    let mut cached_schema = crate::pipeline_equivalence::prover_schema(&before);
    let mut touched_models: BTreeSet<String> = BTreeSet::new();
    let mut replaced_ctes: BTreeSet<(String, String)> = BTreeSet::new();
    let mut upstream_cache: BTreeMap<String, BTreeSet<String>> = before.upstream().clone();
    let mut before_diag_codes: BTreeSet<(String, String)> = before
        .all_diagnostics()
        .iter()
        .map(|d| (d.model.clone(), d.code.clone()))
        .collect();
    let mut added_has_with = false;

    for id in ids {
        if budget_exhausted() {
            failed = true;
            notes.push(
                "the time budget (--max-seconds) ran out before every group was extracted".into(),
            );
            break;
        }
        let group_opt = if all && !added_has_with {
            if let Some(mut g) = groups_by_id.remove(&id) {
                let needs_recheck = g.sites.iter().any(|s| touched_models.contains(&s.model));
                if needs_recheck {
                    let mut kept = Vec::with_capacity(g.sites.len());
                    for site in g.sites {
                        if replaced_ctes.contains(&(site.model.clone(), site.cte.to_lowercase())) {
                            continue;
                        }
                        if !touched_models.contains(&site.model) {
                            kept.push(site);
                            continue;
                        }
                        if let Some(model) = before.models.get(&site.model) {
                            let (problem, columns) =
                                site_problem(model, state.get(&site.path), &site.cte, false);
                            kept.push(Site {
                                model: site.model,
                                path: site.path,
                                cte: site.cte,
                                columns,
                                problem,
                            });
                        }
                    }
                    g.sites = kept;
                    refresh_group_problem(&mut g);
                }
                (g.sites.len() >= 2).then_some(g)
            } else {
                None
            }
        } else {
            if added_has_with {
                before.invalidate();
            }
            repeated_in_files_filtered(&before, state, min_nodes, false, Some(&id))
                .into_iter()
                .next()
        };

        let Some(group) = group_opt else {
            if all && !extracted.is_empty() {
                notes.push(format!(
                    "group {id} no longer exists after the groups before it were extracted"
                ));
                continue;
            }
            failed = true;
            notes.push("no repeated WITH table with that id in this project".into());
            break;
        };
        if !group.extractable() {
            failed = true;
            notes.push(if group.problem.is_empty() {
                "this group cannot be extracted".into()
            } else {
                group.problem.clone()
            });
            break;
        }
        let first = &group.sites[0];
        let folder = folder_of(&first.path);
        let materialization = advise_materialization(&before, &group, None);
        let kind = kind_opt
            .map(str::to_string)
            .unwrap_or_else(|| materialization.recommended.clone());
        let proposal = propose_name(&group, &conventions, false);
        let wanted = if !all {
            if let Some(n) = name_opt {
                if taken.contains(&n.to_lowercase()) {
                    failed = true;
                    notes.push(format!("a table named {n} already exists in the project"));
                    break;
                }
                n.to_string()
            } else {
                proposal.name.clone()
            }
        } else {
            proposal.name.clone()
        };
        let name = match free_name(&wanted, &taken, &paths, &folder) {
            Ok(n) => n,
            Err(e) => {
                failed = true;
                notes.push(e.to_string());
                break;
            }
        };
        let new_file = join_path(&folder, &format!("{name}.sqlx"));
        let first_text = &state[&first.path];
        let (start, end) = cte_bodies(first_text, &first.cte)[0];
        let shared_body = dedent(&first_text[start..end]);
        let config = infer_config(&before, &group, &name, &proposal, &conventions, false);
        let new_text = format!("{}\n\n{shared_body}\n", config.block(&kind));

        let mut by_path: BTreeMap<&String, Vec<&Site>> = BTreeMap::new();
        for site in &group.sites {
            by_path.entry(&site.path).or_default().push(site);
        }
        let ref_expr = ref_expression(&name, config.schema.as_deref(), config.two_part_ref);
        let mut changed: BTreeMap<String, String> = BTreeMap::new();
        for (path, sites) in by_path {
            changed.insert(
                path.clone(),
                rewrite_cte_bodies(&state[path], &sites, &ref_expr),
            );
        }
        changed.insert(new_file.clone(), new_text);

        let edited_keys: BTreeSet<String> = group.sites.iter().map(|s| s.model.clone()).collect();
        let has_compiled = group
            .sites
            .iter()
            .any(|s| before.compiled_keys.contains(&s.model));

        // Fast incremental load of only changed files + config/JS + upstream declaration stubs.
        let mut mini = base_mini.clone();
        let mut parent_keys: BTreeSet<String> = BTreeSet::new();
        for key in &edited_keys {
            if let Some(parents) = upstream_cache.get(key) {
                for p in parents {
                    if !edited_keys.contains(p) {
                        parent_keys.insert(p.clone());
                    }
                }
            }
        }
        let mut mini_ok = true;
        for (idx, pk) in parent_keys.iter().enumerate() {
            if let Some(m) = before.models.get(pk) {
                if m.path.as_deref().is_some_and(|p| base_mini.contains_key(p)) {
                    continue;
                }
                match stub_for_model(m) {
                    Some(stub) => {
                        mini.insert(format!("definitions/__kumosql_stub_{idx}.sqlx"), stub);
                    }
                    None => {
                        mini_ok = false;
                        break;
                    }
                }
            } else if let Some(t) = before.sources.get(pk) {
                mini.insert(
                    format!("definitions/__kumosql_stub_{idx}.sqlx"),
                    declaration_stub(t),
                );
            }
        }
        for (path, text) in &changed {
            mini.insert(path.clone(), text.clone());
        }

        let mini_res = if mini_ok {
            Some(load_from_files(&mini, None))
        } else {
            None
        };
        let mut used_full_fallback = false;
        let mut after_opt: Option<Pipeline> = None;
        let mut diagnostics: Vec<String> = Vec::new();
        let mut shared_key_opt: Option<String> = None;

        if let Some(Ok(mini_after)) = mini_res {
            let sk = mini_after
                .models
                .iter()
                .find(|(_, m)| m.path.as_deref() == Some(new_file.as_str()))
                .map(|(k, _)| k.clone());
            let dup = sk
                .as_ref()
                .is_some_and(|k| before.models.contains_key(k) || before.sources.contains_key(k));
            let has_new_diag = mini_after.all_diagnostics().iter().any(|d| {
                !before.compiled_keys.contains(&d.model)
                    && !before_diag_codes.contains(&(d.model.clone(), d.code.clone()))
                    && matches!(
                        d.code.as_str(),
                        "parse_error" | "no_query" | "duplicate_model"
                    )
            });
            let all_edited_loaded = edited_keys
                .iter()
                .all(|k| mini_after.models.contains_key(k));
            if sk.is_some() && !dup && !has_new_diag && all_edited_loaded {
                shared_key_opt = sk;
                after_opt = Some(mini_after);
            }
        }

        // Fall back to full load on any unexpected diagnostic, missing model, or error.
        if after_opt.is_none() {
            used_full_fallback = true;
            let mut patched = state.clone();
            patched.extend(changed.iter().map(|(k, v)| (k.clone(), v.clone())));
            match load_from_files(&patched, None) {
                Ok(p) => {
                    let sk = p
                        .models
                        .iter()
                        .find(|(_, m)| m.path.as_deref() == Some(new_file.as_str()))
                        .map(|(k, _)| k.clone());
                    if sk.is_none() {
                        diagnostics.push(format!("{new_file} did not load as a model"));
                    }
                    for d in p.all_diagnostics() {
                        if before.compiled_keys.contains(&d.model) {
                            continue;
                        }
                        if !before_diag_codes.contains(&(d.model.clone(), d.code.clone()))
                            && matches!(
                                d.code.as_str(),
                                "parse_error" | "no_query" | "duplicate_model"
                            )
                        {
                            diagnostics.push(format!("{}: {}", d.model, d.message));
                        }
                    }
                    shared_key_opt = sk;
                    after_opt = Some(p);
                }
                Err(error) => {
                    diagnostics.push(format!("the patched project could not be loaded: {error}"));
                }
            }
        }

        if !diagnostics.is_empty() || shared_key_opt.is_none() || after_opt.is_none() {
            failed = true;
            notes.extend(diagnostics);
            break;
        }
        let shared_key = shared_key_opt.unwrap();
        let after = after_opt.unwrap();

        let checks = if has_compiled {
            let mut local_taken = taken.clone();
            for site in &group.sites {
                if let Ok(tree) = query_or_error(&before.models[&site.model].sql) {
                    local_taken.extend(cte_names(&tree));
                }
            }
            let proof_name = free_name(&name, &local_taken, &BTreeSet::new(), "");
            match proof_name
                .map_err(|e| e.0)
                .and_then(|n| patched_from_sql(&before, &group, &n))
            {
                Ok((proof_after, proof_key, _, _)) => verify_extraction_with(
                    &before,
                    &proof_after,
                    &proof_key,
                    &group,
                    &opts,
                    &cached_schema,
                    &cached_downstream,
                ),
                Err(why) => {
                    diagnostics.push(format!("cannot build the patched queries: {why}"));
                    Vec::new()
                }
            }
        } else {
            verify_extraction_with(
                &before,
                &after,
                &shared_key,
                &group,
                &opts,
                &cached_schema,
                &cached_downstream,
            )
        };

        if !diagnostics.is_empty() {
            failed = true;
            notes.extend(diagnostics);
            break;
        }

        let verdict = verdict_of(&diagnostics, &checks);
        extracted.push(json!({
            "group": id,
            "model": name,
            "file": new_file,
            "step_verdict": verdict,
        }));

        // Commit state updates for subsequent iterations in this batch.
        state.extend(changed);
        taken.insert(name.to_lowercase());
        paths.insert(new_file.clone());
        if sql_has_with(&shared_body) {
            added_has_with = true;
        }
        for site in &group.sites {
            touched_models.insert(site.model.clone());
            replaced_ctes.insert((site.model.clone(), site.cte.to_lowercase()));
        }
        if used_full_fallback {
            before = after;
            cached_downstream = before.downstream();
            upstream_cache = before.upstream().clone();
            before_diag_codes = before
                .all_diagnostics()
                .iter()
                .map(|d| (d.model.clone(), d.code.clone()))
                .collect();
            if !config.unique_key.is_empty() || !config.non_null.is_empty() {
                cached_schema = crate::pipeline_equivalence::prover_schema(&before);
            }
        } else {
            let shared_model = after.models[&shared_key].clone();
            let shared_parents = after
                .upstream()
                .get(&shared_key)
                .cloned()
                .unwrap_or_default();
            for p in &shared_parents {
                cached_downstream
                    .entry(p.clone())
                    .or_default()
                    .insert(shared_key.clone());
            }
            cached_downstream.insert(shared_key.clone(), edited_keys.clone());
            upstream_cache.insert(shared_key.clone(), shared_parents);
            before.models.insert(shared_key.clone(), shared_model);
            for key in &edited_keys {
                if let Some(m) = after.models.get(key) {
                    before.models.insert(key.clone(), m.clone());
                }
                if let Some(parents) = after.upstream().get(key) {
                    upstream_cache.insert(key.clone(), parents.clone());
                }
            }
            for d in after.all_diagnostics() {
                before_diag_codes.insert((d.model.clone(), d.code.clone()));
            }
            if !config.unique_key.is_empty() || !config.non_null.is_empty() {
                cached_schema = crate::pipeline_equivalence::prover_schema(&before);
            }
        }
    }

    let step_verdict = extracted
        .iter()
        .map(|e| e["step_verdict"].as_str().unwrap_or("unknown").to_string())
        .max_by_key(|v| match v.as_str() {
            "proven" => 0,
            "proven_with_assumptions" => 1,
            "unknown" => 2,
            _ => 3,
        });
    Ok(BatchOutcome {
        extracted,
        notes,
        failed,
        step_verdict,
    })
}

/// The repeated WITH tables of a project, extractable ones first.
pub fn repeated_payload(pipeline: &Pipeline, files: &BTreeMap<String, String>) -> Value {
    let mut groups = repeated_ctes(pipeline, files, 12);
    groups.sort_by(|a, b| {
        (!a.extractable())
            .cmp(&!b.extractable())
            .then(b.sites.len().cmp(&a.sites.len()))
            .then(b.node_count.cmp(&a.node_count))
    });
    json!({"loaded": true, "files_available": !files.is_empty(),
           "groups": groups.iter().map(RepeatedCte::to_json).collect::<Vec<_>>()})
}

impl PatchAdvice {
    fn new(
        name: crate::shared_model_advice::NameProposal,
        config: crate::shared_model_advice::InferredConfig,
        materialization: crate::shared_model_advice::Materialization,
    ) -> Self {
        PatchAdvice {
            name,
            config,
            lint: crate::shared_model_advice::LintReport::default(),
            reuse: None,
            reuse_candidates_checked: 0,
            materialization,
        }
    }
}

// ---------------------------------------------------------------------------------- near duplicates

/// The cluster kinds a shared superset can absorb.
pub const NEAR_DUPLICATE_KINDS: &[&str] = &[
    "extra_columns",
    "extra_filters",
    "extra_columns_and_filters",
    "literal_parameters",
];

/// Options of [`near_duplicate_supersets`].
#[derive(Debug, Clone)]
pub struct NearSupersetOptions {
    /// The smallest SELECT (in AST nodes) that is compared.
    pub min_nodes: usize,
    /// The least multiset Jaccard similarity of a cluster member to its representative.
    pub threshold: f64,
    /// What an automatic proof may rest on.
    pub admission: AdmissionPolicy,
    /// Admit execution assumptions (stable-per-query calls such as `CURRENT_DATE`), as
    /// [`Authority::admit_execution`] does; without it such variants are not planned.
    pub admit_execution: bool,
    /// Also ask the prover for the facts an unproved caller would hold under
    /// ([`SupersetCaller::conditions`]). It never changes a caller's status. Off by default.
    pub conditional: bool,
}

impl Default for NearSupersetOptions {
    fn default() -> Self {
        NearSupersetOptions {
            min_nodes: 12,
            threshold: 0.7,
            admission: AdmissionPolicy::default(),
            admit_execution: false,
            conditional: false,
        }
    }
}

/// One variant of a near-duplicate cluster, read through the shared superset.
#[derive(Debug, Clone, PartialEq)]
pub struct SupersetCaller {
    pub fingerprint: String,
    /// `model (location)` of every copy of this variant.
    pub occurrences: Vec<String>,
    /// `proven` (proved and admitted), `proven_with_assumptions` (proved, not admitted),
    /// `differs` or `unknown`.
    pub status: String,
    /// The thin caller, reading the shared model by its name. Only when the group is proven.
    pub sql: Option<String>,
    /// The variant's own filters as the caller writes them. Only when the group is proven.
    pub residual_filters: Vec<String>,
    /// The thin caller of a group that is not proven: **not proved to be safe**, check it with
    /// `check_sql` before using it. None when the group is proven or a caller differs.
    pub candidate_sql: Option<String>,
    /// Counts the rows that the variant and the candidate caller (over the candidate shared model)
    /// do not return equally often. 0 means they agree on the data it is run on.
    pub check_sql: Option<String>,
    pub assumptions: Vec<String>,
    pub admission: Admission,
    /// What would settle a caller that is not `proven` (all of it is needed), as
    /// [`crate::proof_tiers::unlockers_from_decisions`] reads its proof. Not serialized.
    pub unlockers: Vec<Unlocker>,
    /// The typed facts an unproved caller holds under, with
    /// [`NearSupersetOptions::conditional`]. Not serialized.
    pub conditions: Vec<kumosql_prover::smt::Condition>,
}

/// A shared superset model for one near-duplicate cluster, with its thin callers.
#[derive(Debug, Clone, PartialEq)]
pub struct NearDuplicateSuperset {
    /// `near-<digest>` of the variants' fingerprints.
    pub id: String,
    /// The cluster kind (`extra_columns`, `extra_filters`, `extra_columns_and_filters`,
    /// `literal_parameters` or `mixed`).
    pub kind: String,
    /// The name the shared model is proposed under.
    pub name: String,
    /// `proven` when every caller is proved and admitted, `proven_with_assumptions` when every
    /// caller is proved and one is not admitted, `unproven` when a caller is not proved, and
    /// `unsupported` when no superset was planned.
    pub status: String,
    /// A stable code for a group that is not proven.
    pub reason_code: Option<String>,
    /// Why the group is not proven. Names no SQL.
    pub reason: String,
    /// The shared superset model. Only when the group is proven.
    pub shared_sql: Option<String>,
    /// The shared model the callers' `candidate_sql` reads, for a group that is not proven.
    /// **Not proved to be safe.**
    pub candidate_shared_sql: Option<String>,
    /// The shared model's columns. Only when the group is proven.
    pub columns: Vec<String>,
    /// The disjunction of the variants' own filters the shared model keeps. Only when the group
    /// is proven.
    pub widened_filter: Option<String>,
    pub callers: Vec<SupersetCaller>,
}

impl NearDuplicateSuperset {
    /// Proved and admitted for every caller.
    pub fn proven(&self) -> bool {
        self.status == PROVEN
    }

    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "id": self.id,
            "kind": self.kind,
            "name": self.name,
            "status": self.status,
            "reason": self.reason,
            "shared_sql": self.shared_sql,
            "columns": self.columns,
            "callers": self.callers.iter().map(|c| json!({
                "fingerprint": c.fingerprint,
                "occurrences": c.occurrences,
                "status": c.status,
                "sql": c.sql,
                "residual_filters": c.residual_filters,
                "assumptions": c.assumptions,
                "admission": c.admission.summary(),
            })).collect::<Vec<_>>(),
        });
        if let Some(code) = &self.reason_code {
            out["reason_code"] = json!(code);
        }
        if let Some(sql) = &self.candidate_shared_sql {
            out["candidate_shared_sql"] = json!(sql);
        }
        if let Some(callers) = out["callers"].as_array_mut() {
            for (row, c) in callers.iter_mut().zip(&self.callers) {
                if let Some(sql) = &c.candidate_sql {
                    row["candidate_sql"] = json!(sql);
                }
                if let Some(sql) = &c.check_sql {
                    row["check_sql"] = json!(sql);
                }
            }
        }
        if let Some(filter) = &self.widened_filter {
            out["widened_filter"] = json!(filter);
        }
        out
    }
}

fn superset_name(
    cluster: &kumosql_analysis::duplicates::NearDuplicateCluster,
    taken: &BTreeSet<String>,
    texts: &[&str],
) -> String {
    let hint = cluster
        .variants
        .iter()
        .flat_map(|v| v.occurrences.iter())
        .find_map(|(_, location)| {
            location
                .strip_prefix("cte:")
                .or_else(|| location.strip_prefix("subquery:"))
                .map(str::to_lowercase)
        })
        .filter(|h| !h.is_empty() && h.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or_else(|| "shared".to_string());
    let lower: Vec<String> = texts.iter().map(|t| t.to_lowercase()).collect();
    let base = format!("{hint}_superset");
    let mut name = base.clone();
    let mut n = 1;
    while taken.contains(&name) || lower.iter().any(|t| t.contains(&name)) {
        n += 1;
        name = format!("{base}_{n}");
    }
    name
}

/// The thin caller with the shared model inlined in place of its read of `name`.
pub(crate) fn inline_superset(caller: &Query, shared: &Query, name: &str) -> Query {
    let mut out = caller.clone();
    if let SetExpr::Select(select) = &mut out.body {
        for twj in &mut select.from {
            if let TableFactor::Table { name: read, .. } = &twj.relation {
                if read
                    .parts()
                    .last()
                    .is_some_and(|p| p.eq_ignore_ascii_case(name))
                {
                    twj.relation = TableFactor::Derived {
                        subquery: Box::new(shared.clone()),
                        alias: Some(Ident::new(name)),
                        sample: None,
                    };
                }
            }
        }
    }
    out
}

/// Shared superset models for the near-duplicate SELECTs of `pipeline`, each caller proved.
///
/// Every absorbable cluster gets a superset planned from its variants' own SQL ([`SupersetPlan`];
/// the cluster's suggested `shared_sql` is never used); each variant's thin caller, with the
/// superset inlined, is proved equal to the variant under `options.admission`. A group carries
/// `shared_sql` only when every caller is proved and admitted; other groups keep their status and
/// a reason that names no SQL, and, unless a caller differs, offer the SQL as a candidate with a
/// check query. Volatile variants (per-row random or run-dependent calls, and
/// stable-per-query calls unless `admit_execution`) are never planned.
pub fn near_duplicate_supersets(
    pipeline: &Pipeline,
    options: &NearSupersetOptions,
) -> Vec<NearDuplicateSuperset> {
    let clusters = kumosql_analysis::duplicates::find_near_duplicates(
        pipeline.parsed_queries(),
        &kumosql_analysis::duplicates::NearOptions {
            min_nodes: options.min_nodes,
            threshold: options.threshold,
            ..Default::default()
        },
    );
    near_duplicate_supersets_from_clusters(pipeline, &clusters, options, None).0
}

/// [`near_duplicate_supersets`] over precomputed near-duplicate `clusters`, honoring an optional
/// wall-clock `deadline` (falling back to any deadline already installed on this thread). Returns
/// the supersets and how many clusters were skipped because the deadline passed.
pub(crate) fn near_duplicate_supersets_from_clusters(
    pipeline: &Pipeline,
    clusters: &[kumosql_analysis::duplicates::NearDuplicateCluster],
    options: &NearSupersetOptions,
    deadline: Option<std::time::Instant>,
) -> (Vec<NearDuplicateSuperset>, usize) {
    let effective_deadline = deadline.or_else(|| {
        kumosql_prover::deadline::remaining().and_then(|r| std::time::Instant::now().checked_add(r))
    });
    let taken: BTreeSet<String> = model_names(pipeline);
    let schema = crate::pipeline_equivalence::prover_schema(pipeline);
    let prove_options =
        crate::pipeline_equivalence::pair_options(&schema, options.conditional, None);
    let authority = Authority {
        admit_execution: options.admit_execution,
        ..Authority::from(options.admission)
    };
    let run_cluster =
        |cluster: &kumosql_analysis::duplicates::NearDuplicateCluster| -> Option<NearDuplicateSuperset> {
            let remaining =
                effective_deadline.map(|d| d.saturating_duration_since(std::time::Instant::now()));
            if remaining.is_some_and(|r| r.is_zero()) {
                return None;
            }
            let _d = kumosql_prover::deadline::scope(remaining);
            superset_for(cluster, &taken, &schema, &prove_options, authority)
        };
    let results: Vec<Option<NearDuplicateSuperset>> = if kumosql_prover::work::remaining().is_none()
    {
        kumosql_core::parallel::par_map_balanced(clusters, 1, run_cluster)
    } else {
        clusters.iter().map(run_cluster).collect()
    };
    let mut skipped_deadline = 0usize;
    let mut out = Vec::with_capacity(results.len());
    for item in results {
        match item {
            Some(superset) => out.push(superset),
            None => skipped_deadline += 1,
        }
    }
    out.sort_by(|a, b| (!a.proven()).cmp(&!b.proven()).then(a.id.cmp(&b.id)));
    (out, skipped_deadline)
}

fn occurrence_labels(variant: &kumosql_analysis::duplicates::NearDuplicateVariant) -> Vec<String> {
    variant
        .occurrences
        .iter()
        .map(|(m, l)| format!("{m} ({l})"))
        .collect()
}

fn superset_for(
    cluster: &kumosql_analysis::duplicates::NearDuplicateCluster,
    taken: &BTreeSet<String>,
    schema: &kumosql_prover::ProverSchema,
    prove_options: &ProveOptions,
    authority: Authority,
) -> Option<NearDuplicateSuperset> {
    if kumosql_prover::deadline::expired() {
        return None;
    }
    let mut fingerprints: Vec<&str> = cluster
        .variants
        .iter()
        .map(|v| v.fingerprint.as_str())
        .collect();
    fingerprints.sort();
    let id = format!(
        "near-{}",
        crate::util::short_digest(&fingerprints.join("|"), 12)
    );
    let texts: Vec<&str> = cluster.variants.iter().map(|v| v.sql.as_str()).collect();
    let name = superset_name(cluster, taken, &texts);
    let unsupported = |code: &str, reason: &str| NearDuplicateSuperset {
        id: id.clone(),
        kind: cluster.kind.clone(),
        name: name.clone(),
        status: "unsupported".into(),
        reason_code: Some(code.into()),
        reason: reason.into(),
        shared_sql: None,
        candidate_shared_sql: None,
        columns: Vec::new(),
        widened_filter: None,
        callers: cluster
            .variants
            .iter()
            .map(|v| SupersetCaller {
                fingerprint: v.fingerprint.clone(),
                occurrences: occurrence_labels(v),
                status: UNKNOWN.into(),
                sql: None,
                residual_filters: Vec::new(),
                candidate_sql: None,
                check_sql: None,
                assumptions: Vec::new(),
                admission: Admission::refuse(AdmissionReason::new(AdmissionCode::Refused, reason)),
                unlockers: Vec::new(),
                conditions: Vec::new(),
            })
            .collect(),
    };
    // Clusters that differ in other clauses have nothing to share; every other kind is the
    // planner's to accept or refuse, with its own reason.
    if cluster.kind == "mixed" {
        return Some(unsupported("mixed", &cluster.reason));
    }
    if texts.iter().any(|t| t.contains("__sqlx_token_")) {
        return Some(unsupported(
            "dataform_expression",
            "a variant uses Dataform expressions the prover cannot read",
        ));
    }
    if texts
        .iter()
        .any(|t| crate::sqltools::volatile_under(t, authority.admit_execution))
    {
        return Some(unsupported(
            "volatile",
            "a variant calls a nondeterministic function, so its rows may differ between runs",
        ));
    }
    let variants: Option<Vec<Query>> = texts.iter().map(|t| single_query(t)).collect();
    let Some(variants) = variants else {
        return Some(unsupported("not_readable", "a variant could not be read"));
    };
    let target = ObjectName::new([name.as_str()]);
    let plans = match near_dup::plans_for_report(&variants, &target) {
        Ok(plans) => plans,
        Err(refusal) => return Some(unsupported(refusal.code(), refusal.reason())),
    };
    // the most narrowed plan whose callers are all proved; else the one proving the most, then
    // the one proving the most under premises
    let mut best: Option<((usize, usize), SupersetPlan, Vec<SupersetCaller>)> = None;
    let mut proof_cache: BTreeMap<(usize, String), SupersetCaller> = BTreeMap::new();
    for plan in plans {
        if kumosql_prover::deadline::expired() {
            return None;
        }
        let callers = prove_callers(
            cluster,
            &plan,
            &name,
            schema,
            prove_options,
            authority,
            &mut proof_cache,
        )?;
        let proved = callers.iter().filter(|c| c.status == PROVEN).count();
        let done = proved == callers.len();
        let under_premises = callers
            .iter()
            .filter(|c| c.status == PROVEN_WITH_ASSUMPTIONS)
            .count();
        let score = (proved, under_premises);
        if best.as_ref().is_none_or(|(p, _, _)| score > *p) {
            best = Some((score, plan, callers));
        }
        if done {
            break;
        }
    }
    let Some((_, plan, mut callers)) = best else {
        return Some(unsupported("not_planned", "no superset was planned"));
    };
    let (status, code, reason) = if callers.iter().all(|c| c.status == PROVEN) {
        (PROVEN, None, "")
    } else if callers
        .iter()
        .all(|c| c.status == PROVEN || c.status == PROVEN_WITH_ASSUMPTIONS)
    {
        (
            PROVEN_WITH_ASSUMPTIONS,
            Some("not_admitted"),
            "every caller is proved, but a proof rests on premises automatic use does not admit",
        )
    } else if callers.iter().any(|c| c.status == DIFFERS) {
        (
            "unproven",
            Some("differs"),
            "a caller over the superset returns different rows than its variant",
        )
    } else {
        (
            "unproven",
            Some("not_proved"),
            "a caller over the superset was not proved equal to its variant",
        )
    };
    let proven = status == PROVEN;
    // a disproved caller is never offered, not even as a candidate
    let candidate = !proven && callers.iter().all(|c| c.status != DIFFERS);
    if !proven {
        for (c, variant) in callers.iter_mut().zip(&cluster.variants) {
            let caller = c.sql.take();
            c.residual_filters.clear();
            if let (true, Some(sql)) = (candidate, caller) {
                c.check_sql = single_query(&sql).map(|q| {
                    bag_check_sql(
                        &variant.sql,
                        &print(&inline_superset(&q, &plan.shared, &name)),
                    )
                });
                c.candidate_sql = Some(sql);
            }
        }
    }
    Some(NearDuplicateSuperset {
        id,
        kind: cluster.kind.clone(),
        name,
        status: status.into(),
        reason_code: code.map(str::to_string),
        reason: reason.into(),
        shared_sql: proven.then(|| print(&plan.shared)),
        candidate_shared_sql: candidate.then(|| print(&plan.shared)),
        columns: if proven { plan.columns } else { Vec::new() },
        widened_filter: if proven { plan.widened } else { None },
        callers,
    })
}

fn prove_callers(
    cluster: &kumosql_analysis::duplicates::NearDuplicateCluster,
    plan: &SupersetPlan,
    name: &str,
    schema: &kumosql_prover::ProverSchema,
    prove_options: &ProveOptions,
    authority: Authority,
    proof_cache: &mut BTreeMap<(usize, String), SupersetCaller>,
) -> Option<Vec<SupersetCaller>> {
    let mut callers = Vec::with_capacity(cluster.variants.len());
    for (index, variant) in cluster.variants.iter().enumerate() {
        let inlined = print(&inline_superset(&plan.callers[index], &plan.shared, name));
        if let Some(cached) = proof_cache.get(&(index, inlined.clone())) {
            callers.push(cached.clone());
            continue;
        }
        if kumosql_prover::deadline::expired() {
            return None;
        }
        let result = kumosql_prover::work::prove_equivalent(&variant.sql, &inlined, prove_options);
        if kumosql_prover::deadline::expired()
            && result.status == EquivalenceStatus::Unknown
            && kumosql_prover::deadline::is_timeout_reason(&result.reason)
        {
            return None;
        }
        let decision = decide_proof(
            &variant.fingerprint,
            &variant.sql,
            &inlined,
            &result,
            prove_options,
            authority,
            false,
        );
        let status = match result.status {
            EquivalenceStatus::Proven if decision.admission.permitted => PROVEN,
            EquivalenceStatus::Proven => PROVEN_WITH_ASSUMPTIONS,
            EquivalenceStatus::NotEquivalent => DIFFERS,
            EquivalenceStatus::Unknown => UNKNOWN,
        };
        let mut assumptions = Vec::new();
        if result.status == EquivalenceStatus::Proven {
            assumptions = schema.notes();
            assumptions.extend(result.assumptions.iter().cloned());
            if status == PROVEN_WITH_ASSUMPTIONS {
                // the premises the proof rests on that automatic use does not admit
                assumptions.extend(decision.admission.reasons.iter().map(|r| r.detail.clone()));
            }
            assumptions = crate::util::dedup_keep_order(assumptions);
        }
        if status != PROVEN {
            assumptions.extend(plan.notes[index].iter().cloned());
        }
        let unlockers = if status == PROVEN || status == DIFFERS {
            Vec::new()
        } else {
            normalize_unlockers(proof_tiers::unlockers_from_decisions(std::slice::from_ref(
                &decision,
            )))
        };
        let caller = SupersetCaller {
            fingerprint: variant.fingerprint.clone(),
            occurrences: occurrence_labels(variant),
            status: status.into(),
            sql: Some(print(&plan.callers[index])),
            residual_filters: plan.residuals[index].clone(),
            candidate_sql: None,
            check_sql: None,
            assumptions,
            conditions: decision.missing.clone(),
            admission: decision.admission,
            unlockers,
        };
        proof_cache.insert((index, inlined), caller.clone());
        callers.push(caller);
    }
    Some(callers)
}

/// One row: how many distinct rows `original` and `rewritten` do not return equally often.
fn bag_check_sql(original: &str, rewritten: &str) -> String {
    format!(
        "SELECT COUNT(*) AS violations\nFROM (\n  SELECT row_value\n  FROM (\n    \
         SELECT TO_JSON_STRING(kumosql_original) AS row_value, 1 AS weight\n    \
         FROM (\n{original}\n    ) AS kumosql_original\n    UNION ALL\n    \
         SELECT TO_JSON_STRING(kumosql_rewritten), -1\n    \
         FROM (\n{rewritten}\n    ) AS kumosql_rewritten\n  ) AS both_sides\n  \
         GROUP BY row_value\n  HAVING SUM(weight) != 0\n) AS differences"
    )
}

/// [`near_duplicate_supersets`] over `(name, sql)` pairs without a project.
pub fn near_duplicate_supersets_sql(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    options: &NearSupersetOptions,
) -> Vec<NearDuplicateSuperset> {
    let pipeline = Pipeline::from_queries(models, None);
    near_duplicate_supersets(&pipeline, options)
}
