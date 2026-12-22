//! What becomes of the inline `assertions` (`uniqueKey`, `nonNull`, `rowConditions`) of an
//! intermediate table the reduction folds or merges away.
//!
//! Such a table used to be pinned: its config assertions run only while the table exists, so it
//! could never go. In the default `guarding` mode it is now a **candidate**: the search may fold it
//! like any other intermediate (while it exists it must stay proved equal, as every table with
//! assertions). When the search does remove it, each of its checks is settled here, and only one
//! of three ways counts:
//!
//! * **subsumed**: a table that stays is proved to return the same rows on every column the check
//!   reads (a bag proof of `SELECT cols FROM <removed>` against `SELECT cols FROM <survivor>`), and
//!   its own config assertions already state the check or a stronger one (a unique key on a subset
//!   of the columns, the same NOT NULL column, the same row condition);
//! * **migrated to config** (`migrate_assertions`): the same proof holds, and the checks the
//!   survivor lacks are added to its `config { assertions: {...} }`;
//! * **migrated to a standalone assertion** (`migrate_assertions`): no survivor is proved to carry
//!   the rows, so the checks are written as new `type: "assertion"` files whose query is the
//!   removed table's own query, with every table it read that the patch removes or rewrites
//!   inlined as written. A proof that this query still returns the removed table's rows is part
//!   of the reduction's verification.
//!
//! A candidate whose checks cannot all be settled is **pinned again** and the search runs once
//! more without it, so no check is ever lost. Facts: a table's own config assertions never supply
//! a fact the search may prove with (facts come only from declared sources, see
//! [`super::assertions`]), and a table whose name a declared fact's supplier list holds is never a
//! candidate, so no proof can rest on the guard it removes.
//!
//! Nothing here reads or writes a file.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;
use std::time::Duration;

use kumosql_pipeline::sqlx_config::{find_config, js_string};
use kumosql_pipeline::Model;
use kumosql_sql::{quote_backtick_ident_escaped, quote_string_literal};
use regex::Regex;
use serde_json::{json, Value};

use super::{columns_of, global_token, Plan, Project};
use crate::sqltools::{inline_into, physical_reads, query_or_error, select_names};
use crate::table_minimizer::{verify_tables, MinimizeOptions, ProtectedProof};

/// The name of the WITH table that holds the migrated rows in a standalone assertion.
pub(crate) const ROWS: &str = "kumosql_migrated_rows";

/// One check of a table's inline `assertions`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Check {
    /// `uniqueKey` or one entry of `uniqueKeys`, as written.
    UniqueKey(Vec<String>),
    /// One `nonNull` column.
    NonNull(String),
    /// One `rowConditions` entry, as written.
    RowCondition(String),
}

fn words(text: &str) -> BTreeSet<String> {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"[A-Za-z_][A-Za-z0-9_]*").expect("regex"))
        .find_iter(text)
        .map(|m| m.as_str().to_lowercase())
        .collect()
}

fn squash(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn lower(columns: &[String]) -> BTreeSet<String> {
    columns.iter().map(|c| c.to_lowercase()).collect()
}

impl Check {
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Check::UniqueKey(_) => "uniqueKey",
            Check::NonNull(_) => "nonNull",
            Check::RowCondition(_) => "rowConditions",
        }
    }

    pub(crate) fn to_json(&self) -> Value {
        match self {
            Check::UniqueKey(columns) => json!({"kind": self.kind(), "columns": columns}),
            Check::NonNull(column) => json!({"kind": self.kind(), "column": column}),
            Check::RowCondition(condition) => {
                json!({"kind": self.kind(), "condition": condition})
            }
        }
    }

    /// Whether one of `others` fails whenever this check fails on the same rows: a unique key on
    /// a subset of the columns, the same NOT NULL column, the same row condition (spacing
    /// ignored).
    pub(crate) fn covered_by(&self, others: &[Check]) -> bool {
        others.iter().any(|other| match (self, other) {
            (Check::UniqueKey(mine), Check::UniqueKey(theirs)) => {
                !theirs.is_empty() && lower(theirs).is_subset(&lower(mine))
            }
            (Check::NonNull(mine), Check::NonNull(theirs)) => mine.eq_ignore_ascii_case(theirs),
            (Check::RowCondition(mine), Check::RowCondition(theirs)) => {
                squash(mine) == squash(theirs)
            }
            _ => false,
        })
    }

    /// The columns (lower-case) the check reads, given every column name it could mean.
    pub(crate) fn reads(&self, columns: &BTreeSet<String>) -> BTreeSet<String> {
        match self {
            Check::UniqueKey(key) => lower(key),
            Check::NonNull(column) => BTreeSet::from([column.to_lowercase()]),
            Check::RowCondition(condition) => words(condition)
                .into_iter()
                .filter(|w| columns.contains(w))
                .collect(),
        }
    }
}

/// The checks of a model's inline `assertions`, or `None` when they are not all known (a computed
/// part, an unreadable config) or the model is switched off.
pub(crate) fn checks_of(model: &Model) -> Option<Vec<Check>> {
    if model.disabled || !model.assertion_scope.is_complete() {
        return None;
    }
    let mut out: Vec<Check> = Vec::new();
    for key in &model.assertion_unique_keys {
        if key.is_empty() {
            return None;
        }
        out.push(Check::UniqueKey(key.clone()));
    }
    out.extend(model.non_null.iter().cloned().map(Check::NonNull));
    out.extend(
        model
            .row_conditions
            .iter()
            .cloned()
            .map(Check::RowCondition),
    );
    let mut seen = Vec::new();
    out.retain(|c| {
        let new = !seen.contains(c);
        seen.push(c.clone());
        new
    });
    Some(out)
}

// ---------------------------------------------------------------------------------- settling

/// A proof that the rows a check reads are the same before and after: `original` and
/// `candidate` are both queried as the table `name`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Probe {
    pub name: String,
    pub original: String,
    pub candidate: String,
}

/// Where the checks of a removed table went.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Destination {
    /// A table that stays; `add` lists the checks written into its config (empty when it already
    /// states every one).
    Table { model: String, add: Vec<Check> },
    /// New standalone assertion files: `(file stem, query with table keys)`.
    Standalone { files: Vec<(String, String)> },
}

/// What became of one removed table's checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Decision {
    pub source: String,
    /// Every check, and whether the destination already stated it.
    pub checks: Vec<(Check, bool)>,
    pub destination: Destination,
    pub probe: Probe,
}

/// The decisions for every candidate the search removed, and the candidates whose checks could
/// not be settled (to be pinned again).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Settlement {
    pub decisions: Vec<Decision>,
    pub refused: Vec<String>,
}

impl Settlement {
    pub(crate) fn decision(&self, source: &str) -> Option<&Decision> {
        self.decisions.iter().find(|d| d.source == source)
    }
}

pub(crate) fn table_sql(key: &str) -> String {
    key.split('.')
        .map(quote_backtick_ident_escaped)
        .collect::<Vec<_>>()
        .join(".")
}

pub(crate) fn projection(columns: &BTreeSet<String>) -> String {
    if columns.is_empty() {
        // a check that reads no column still depends on how many rows there are
        "1 AS kumosql_row".to_string()
    } else {
        columns
            .iter()
            .map(|c| quote_backtick_ident_escaped(c))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

pub(crate) fn probe_name(source: &str) -> String {
    format!("{source}__kumosql_assertion_rows")
}

/// The proof options of the final check, for one probe.
fn probe_options(
    plan: &Plan,
    after_keys: &BTreeSet<String>,
    timeout: Option<Duration>,
) -> MinimizeOptions {
    MinimizeOptions {
        sources: plan.sources.clone(),
        fixed: plan
            .fixed
            .iter()
            .filter(|(k, _)| after_keys.contains(*k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        timeout,
        admission: plan.admission,
        same_tie_breaking: plan.same_tie_breaking,
        congruence: plan.congruence,
        proof_cache: plan.cache.clone(),
        max_sql_bytes: Some(plan.max_sql_bytes),
        ..MinimizeOptions::default()
    }
}

/// Prove every probe against the patched tables `after` in one call: the probe's original reads
/// the original tables, its candidate the patched ones.
pub(super) fn prove(
    plan: &Plan,
    after: &[(String, String)],
    probes: &[&Probe],
    timeout: Option<Duration>,
) -> BTreeMap<String, ProtectedProof> {
    if probes.is_empty() {
        return BTreeMap::new();
    }
    let mut original = plan.tables.clone();
    let mut candidate = after.to_vec();
    for probe in probes {
        original.push((probe.name.clone(), probe.original.clone()));
        candidate.push((probe.name.clone(), probe.candidate.clone()));
    }
    let after_keys: BTreeSet<String> = after.iter().map(|(k, _)| k.clone()).collect();
    let names: Vec<String> = probes.iter().map(|p| p.name.clone()).collect();
    match verify_tables(
        &original,
        &candidate,
        &names,
        &probe_options(plan, &after_keys, timeout),
    ) {
        Ok(verdicts) => verdicts
            .into_iter()
            .filter(|(k, _)| names.contains(k))
            .collect(),
        Err(_) => BTreeMap::new(),
    }
}

/// The candidates' checks that the search's result leaves to settle, and how each settles.
/// `after` is every table of the result (added ones included), `moves` the moves taken.
pub(super) fn settle(
    project: &Project,
    plan: &Plan,
    after: &[(String, String)],
    moves: &[String],
    timeout: Option<Duration>,
) -> Settlement {
    let mut out = Settlement::default();
    let final_sql: BTreeMap<String, String> = after.iter().cloned().collect();
    for (source, checks) in &plan.config_candidates {
        if final_sql.contains_key(source) {
            continue;
        }
        match settle_one(
            project, plan, source, checks, &final_sql, after, moves, timeout,
        ) {
            Some(decision) => out.decisions.push(decision),
            None => out.refused.push(source.clone()),
        }
    }
    out
}

/// The tables that stay and may carry `source`'s rows, most likely first: the table it was
/// merged into, the tables that read it, and (to find a subsuming table) every table whose config
/// already states the checks.
fn targets(
    project: &Project,
    plan: &Plan,
    source: &str,
    final_sql: &BTreeMap<String, String>,
    moves: &[String],
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let merge = format!("merge {source} into ");
    for m in moves {
        if let Some(into) = m.strip_prefix(&merge) {
            out.push(into.trim().to_string());
        }
    }
    for (key, reads) in &project.reads {
        if reads.contains(source) {
            out.push(key.clone());
        }
    }
    out.extend(plan.subsuming.get(source).cloned().unwrap_or_default());
    let mut seen = BTreeSet::new();
    out.retain(|k| {
        k != source
            && final_sql.contains_key(k)
            && project.pipeline.models.contains_key(k)
            && seen.insert(k.clone())
    });
    out
}

#[allow(clippy::too_many_arguments)]
fn settle_one(
    project: &Project,
    plan: &Plan,
    source: &str,
    checks: &[Check],
    final_sql: &BTreeMap<String, String>,
    after: &[(String, String)],
    moves: &[String],
    timeout: Option<Duration>,
) -> Option<Decision> {
    let source_columns: Option<BTreeSet<String>> = columns_of(project, source)
        .or_else(|| select_names(&project.sql[source]))
        .map(|c| lower(&c));
    let has_conditions = checks.iter().any(|c| matches!(c, Check::RowCondition(_)));
    for target in targets(project, plan, source, final_sql, moves) {
        let Some(target_columns) = select_names(&final_sql[&target])
            .or_else(|| columns_of(project, &target))
            .map(|c| lower(&c))
        else {
            continue;
        };
        let mut known = target_columns.clone();
        if let Some(columns) = &source_columns {
            known.extend(columns.iter().cloned());
        } else if has_conditions {
            // a row condition's columns are not known without the source's columns
            continue;
        }
        let read: BTreeSet<String> = checks.iter().flat_map(|c| c.reads(&known)).collect();
        // every column a check reads must be one the source has and the target returns
        if !read.is_subset(&target_columns)
            || source_columns
                .as_ref()
                .is_some_and(|columns| !read.is_subset(columns))
        {
            continue;
        }
        let model = &project.pipeline.models[&target];
        let existing = checks_of(model).unwrap_or_default();
        let marked: Vec<(Check, bool)> = checks
            .iter()
            .map(|c| (c.clone(), c.covered_by(&existing)))
            .collect();
        let add: Vec<Check> = marked
            .iter()
            .filter(|(_, covered)| !covered)
            .map(|(c, _)| c.clone())
            .collect();
        if !add.is_empty() {
            let editable = plan.migrate_assertions
                && !plan.fixed_why.contains_key(&target)
                && model.path.is_some()
                && checks_of(model).is_some()
                && project
                    .texts
                    .get(&target)
                    .and_then(|text| add_config_assertions(text, &existing, &add))
                    .is_some();
            if !editable {
                continue;
            }
        }
        let cols = projection(&read);
        let probe = Probe {
            name: probe_name(source),
            original: format!("SELECT {cols} FROM {}", table_sql(source)),
            candidate: format!("SELECT {cols} FROM {}", table_sql(&target)),
        };
        let verdicts = prove(plan, after, &[&probe], timeout);
        if verdicts.get(&probe.name).is_some_and(ProtectedProof::holds) {
            return Some(Decision {
                source: source.to_string(),
                checks: marked,
                destination: Destination::Table { model: target, add },
                probe,
            });
        }
    }
    if !plan.migrate_assertions {
        return None;
    }
    // a standalone assertion over the source's own query
    let expanded = expand(project, source, final_sql).ok()?;
    let read: BTreeSet<String> = match &source_columns {
        Some(columns) => checks.iter().flat_map(|c| c.reads(columns)).collect(),
        None if !has_conditions => checks
            .iter()
            .flat_map(|c| c.reads(&BTreeSet::new()))
            .collect(),
        None => return None,
    };
    let files = standalone_queries(
        &project.pipeline.models[source].target.name,
        checks,
        &expanded,
    )?;
    let cols = projection(&read);
    let probe = Probe {
        name: probe_name(source),
        original: format!("SELECT {cols} FROM {}", table_sql(source)),
        candidate: format!("SELECT {cols} FROM ({expanded}) AS {ROWS}"),
    };
    let verdicts = prove(plan, after, &[&probe], timeout);
    if !verdicts.get(&probe.name).is_some_and(ProtectedProof::holds) {
        return None;
    }
    Some(Decision {
        source: source.to_string(),
        checks: checks.iter().map(|c| (c.clone(), false)).collect(),
        destination: Destination::Standalone { files },
        probe,
    })
}

/// `source`'s original query, with every model it reads (directly or through what it inlines)
/// that the result removes or rewrites inlined as originally written, so it reads only tables the
/// result keeps as they were. Refused when the query holds an expression only its own file can
/// evaluate.
pub(super) fn expand(
    project: &Project,
    source: &str,
    final_sql: &BTreeMap<String, String>,
) -> Result<String, String> {
    let known: BTreeMap<String, String> = project
        .sql
        .keys()
        .map(|k| (k.to_lowercase(), k.clone()))
        .collect();
    let resolve = |name: &str| -> Option<String> {
        known
            .get(&name.to_lowercase())
            .cloned()
            .or_else(|| project.pipeline.resolve(name))
    };
    let mut sql = project.sql[source].clone();
    for _ in 0..256 {
        if global_token().is_match(&sql) {
            return Err("the query holds an expression of its own file".into());
        }
        let query = query_or_error(&sql)?;
        let next = physical_reads(&query).into_iter().find_map(|name| {
            let key = resolve(&name)?;
            let original = project.sql.get(&key)?;
            (final_sql.get(&key) != Some(original)).then(|| (key, original.clone()))
        });
        let Some((key, body)) = next else {
            return Ok(sql);
        };
        sql = inline_into(&sql, &key, &body, &resolve).map_err(|e| format!("{e:?}"))?;
    }
    Err("too many tables to inline".into())
}

/// The standalone assertion queries (table keys, not yet `ref()`s) for `checks` over `expanded`:
/// one per unique key and one for the NOT NULL columns and row conditions together, as Dataform
/// generates them for a table's inline assertions.
pub(crate) fn standalone_queries(
    name: &str,
    checks: &[Check],
    expanded: &str,
) -> Option<Vec<(String, String)>> {
    let with = format!("WITH {ROWS} AS ({expanded})");
    let mut out = Vec::new();
    // (what the failing row names, the predicate)
    let mut conditions: Vec<(String, String)> = Vec::new();
    let mut keys = 0usize;
    for check in checks {
        match check {
            Check::UniqueKey(columns) => {
                let list = columns
                    .iter()
                    .map(|c| quote_backtick_ident_escaped(c))
                    .collect::<Vec<_>>()
                    .join(", ");
                out.push((
                    format!("{name}_assertions_uniqueKey_{keys}"),
                    format!(
                        "{with} SELECT * FROM (SELECT {list}, COUNT(1) AS index_row_count FROM {ROWS} GROUP BY {list}) AS data WHERE index_row_count > 1"
                    ),
                ));
                keys += 1;
            }
            Check::NonNull(column) => conditions.push((
                format!("{column} IS NOT NULL"),
                format!("{} IS NOT NULL", quote_backtick_ident_escaped(column)),
            )),
            Check::RowCondition(condition) => {
                conditions.push((condition.clone(), condition.clone()))
            }
        }
    }
    if !conditions.is_empty() {
        let parts: Vec<String> = conditions
            .iter()
            .map(|(label, predicate)| {
                format!(
                    "SELECT {} AS failing_row_condition, * FROM {ROWS} WHERE NOT ({predicate})",
                    quote_string_literal(label)
                )
            })
            .collect();
        out.push((
            format!("{name}_assertions_rowConditions"),
            format!("{with} {}", parts.join(" UNION ALL ")),
        ));
    }
    // every query must read as one statement
    out.iter()
        .all(|(_, sql)| query_or_error(sql).is_ok())
        .then_some(out)
}

// ---------------------------------------------------------------------------------- checking a head

/// Whether the project `head` (loaded, with its tables `after`) still runs every check of the
/// removed table `source` of `project`: either a table of the head whose config states them all
/// is proved to return `source`'s rows on the columns they read, or the head has a standalone
/// assertion for each (named as the reduction names them) that is proved to return the rows the
/// check would have failed on. Returns how, or why not.
pub(super) fn head_carries(
    project: &Project,
    plan: &Plan,
    source: &str,
    checks: &[Check],
    head: &Project,
    after: &[(String, String)],
    timeout: Option<Duration>,
) -> Result<String, String> {
    let source_columns: Option<BTreeSet<String>> = columns_of(project, source)
        .or_else(|| select_names(&project.sql[source]))
        .map(|c| lower(&c));
    let after_map: BTreeMap<&String, &String> = after.iter().map(|(k, v)| (k, v)).collect();
    // a table that states every check, on proved-equal rows
    for (key, model) in &head.pipeline.models {
        let Some(states) = checks_of(model) else {
            continue;
        };
        if key == source || !checks.iter().all(|c| c.covered_by(&states)) {
            continue;
        }
        let Some(sql) = after_map.get(key) else {
            continue;
        };
        let Some(columns) = select_names(sql)
            .or_else(|| columns_of(head, key))
            .map(|c| lower(&c))
        else {
            continue;
        };
        let mut known = columns.clone();
        known.extend(source_columns.iter().flatten().cloned());
        let read: BTreeSet<String> = checks.iter().flat_map(|c| c.reads(&known)).collect();
        if !read.is_subset(&columns) {
            continue;
        }
        let cols = projection(&read);
        let probe = Probe {
            name: probe_name(source),
            original: format!("SELECT {cols} FROM {}", table_sql(source)),
            candidate: format!("SELECT {cols} FROM {}", table_sql(key)),
        };
        if prove(plan, after, &[&probe], timeout)
            .get(&probe.name)
            .is_some_and(ProtectedProof::holds)
        {
            return Ok(format!("{key} states its checks on the same rows"));
        }
    }
    // standalone assertions, one per query the reduction writes
    let expected = standalone_queries(
        &project.pipeline.models[source].target.name,
        checks,
        &format!("SELECT * FROM {}", table_sql(source)),
    )
    .ok_or_else(|| "its checks cannot be written as standalone assertions".to_string())?;
    let mut probes = Vec::new();
    for (i, (stem, query)) in expected.iter().enumerate() {
        let stem_lower = stem.to_lowercase();
        let found = head.pipeline.models.iter().find(|(key, m)| {
            let name = m.target.name.to_lowercase();
            m.kind == kumosql_pipeline::ModelKind::Assertion
                && !project.pipeline.models.contains_key(*key)
                && (name == stem_lower
                    || name
                        .strip_prefix(&format!("{stem_lower}_"))
                        .is_some_and(|n| n.chars().all(|c| c.is_ascii_digit())))
        });
        let Some((key, _)) = found else {
            return Err(format!(
                "no table of the head states its checks and no standalone assertion {stem} runs them"
            ));
        };
        let Some(sql) = after_map.get(key) else {
            return Err(format!("{key} is not a single query"));
        };
        probes.push(Probe {
            name: format!("{}_{i}", probe_name(source)),
            original: query.clone(),
            candidate: (*sql).clone(),
        });
    }
    let refs: Vec<&Probe> = probes.iter().collect();
    let verdicts = prove(plan, after, &refs, timeout);
    match probes
        .iter()
        .find(|p| !verdicts.get(&p.name).is_some_and(ProtectedProof::holds))
    {
        None => Ok("standalone assertions run its checks".to_string()),
        Some(p) => Err(format!(
            "a standalone assertion for its checks did not prove equal ({})",
            verdicts
                .get(&p.name)
                .map(|v| v.reason.clone())
                .unwrap_or_else(|| "not checked".into())
        )),
    }
}

// ---------------------------------------------------------------------------------- writing

fn string_list(items: &[String]) -> String {
    format!(
        "[{}]",
        items
            .iter()
            .map(|s| js_string(s, "\""))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// `{ uniqueKey: [...], nonNull: [...], rowConditions: [...] }` for `checks`.
fn render(checks: &[Check]) -> String {
    let keys: Vec<&Vec<String>> = checks
        .iter()
        .filter_map(|c| match c {
            Check::UniqueKey(k) => Some(k),
            _ => None,
        })
        .collect();
    let non_null: Vec<String> = checks
        .iter()
        .filter_map(|c| match c {
            Check::NonNull(k) => Some(k.clone()),
            _ => None,
        })
        .collect();
    let conditions: Vec<String> = checks
        .iter()
        .filter_map(|c| match c {
            Check::RowCondition(k) => Some(k.clone()),
            _ => None,
        })
        .collect();
    let mut members = Vec::new();
    match keys.as_slice() {
        [] => {}
        [one] => members.push(format!("uniqueKey: {}", string_list(one))),
        many => members.push(format!(
            "uniqueKeys: [{}]",
            many.iter()
                .map(|k| string_list(k))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
    if !non_null.is_empty() {
        members.push(format!("nonNull: {}", string_list(&non_null)));
    }
    if !conditions.is_empty() {
        members.push(format!("rowConditions: {}", string_list(&conditions)));
    }
    format!("{{ {} }}", members.join(", "))
}

/// `text` with `add` written into its config's `assertions` beside the `existing` checks, or
/// `None` when the config block cannot be read or rewritten safely.
pub(crate) fn add_config_assertions(
    text: &str,
    existing: &[Check],
    add: &[Check],
) -> Option<String> {
    let block = find_config(text).ok()??;
    let mut all: Vec<Check> = existing.to_vec();
    for check in add {
        if !all.contains(check) {
            all.push(check.clone());
        }
    }
    let rendered = render(&all);
    if let Some(entry) = block.member("assertions") {
        if block.member("uniqueKey").is_some() {
            // a merge key beside the block: leave such a config to its author
            return None;
        }
        let (start, end) = (entry.value.start(), entry.value.end());
        return Some(format!("{}{rendered}{}", &text[..start], &text[end..]));
    }
    let open = block.start();
    Some(format!(
        "{}\n  assertions: {rendered},{}",
        &text[..=open],
        &text[open + 1..]
    ))
}

/// The text of a standalone assertion file with `body` (its query with `ref()`s).
pub(crate) fn standalone_file(source_name: &str, tags: &[String], body: &str) -> String {
    standalone_file_for(source_name, tags, body, "the reduction")
}

/// [`standalone_file`] naming `by` (`the reduction`, `the consolidation`) as what folded the
/// table away.
pub(crate) fn standalone_file_for(
    source_name: &str,
    tags: &[String],
    body: &str,
    by: &str,
) -> String {
    let mut lines = vec!["  type: \"assertion\"".to_string()];
    if !tags.is_empty() {
        lines.push(format!("  tags: {}", string_list(tags)));
    }
    lines.push(format!(
        "  description: {}",
        js_string(
            &format!("The inline assertions of {source_name}, moved here when {by} folded it away"),
            "\""
        )
    ));
    format!(
        "config {{\n{}\n}}\n\n{}\n",
        lines.join(",\n"),
        body.trim_end()
    )
}

/// The report entries for one decision: one per check.
pub(crate) fn entries(
    decision: &Decision,
    source_path: Option<&str>,
    target_path: Option<&str>,
    files: &[(String, String)],
) -> Vec<Value> {
    decision
        .checks
        .iter()
        .map(|(check, covered)| {
            let (status, target, why) = match &decision.destination {
                Destination::Table { model, .. } if *covered => (
                    "subsumed",
                    json!({"kind": "config", "model": model, "path": target_path}),
                    format!(
                        "{model} is proved to return the same rows on the columns the check reads, and its config assertions already state it"
                    ),
                ),
                Destination::Table { model, .. } => (
                    "migrated",
                    json!({"kind": "config", "model": model, "path": target_path}),
                    format!(
                        "{model} is proved to return the same rows on the columns the check reads; the check was added to its config assertions"
                    ),
                ),
                Destination::Standalone { files: planned } => {
                    // `files` is written in the order of `planned`: one per unique key, in
                    // order, then one for the NOT NULL columns and row conditions
                    let keys = decision
                        .checks
                        .iter()
                        .filter(|(c, _)| matches!(c, Check::UniqueKey(_)));
                    let index = match check {
                        Check::UniqueKey(_) => keys.clone().position(|(c, _)| c == check),
                        _ => Some(keys.count()).filter(|i| *i < planned.len()),
                    };
                    let (name, path) = index
                        .and_then(|i| files.get(i))
                        .cloned()
                        .unwrap_or_default();
                    (
                        "migrated",
                        json!({"kind": "standalone", "model": name, "path": path}),
                        "no table that stays is proved to return its rows: the check runs as a standalone assertion over the folded table's own query".to_string(),
                    )
                }
            };
            json!({
                "model": decision.source, "path": source_path, "check": check.to_json(),
                "status": status, "target": target, "why": why,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coverage_follows_what_fails_on_the_same_rows() {
        let key = Check::UniqueKey(vec!["id".into(), "day".into()]);
        assert!(key.covered_by(&[Check::UniqueKey(vec!["ID".into()])]));
        assert!(!Check::UniqueKey(vec!["id".into()])
            .covered_by(&[Check::UniqueKey(vec!["id".into(), "day".into()])]));
        assert!(Check::NonNull("id".into()).covered_by(&[Check::NonNull("ID".into())]));
        assert!(!Check::NonNull("id".into()).covered_by(&[Check::UniqueKey(vec!["id".into()])]));
        assert!(Check::RowCondition("amount  >= 0".into())
            .covered_by(&[Check::RowCondition("amount >= 0".into())]));
        assert!(!Check::RowCondition("amount > 0".into())
            .covered_by(&[Check::RowCondition("amount >= 0".into())]));
    }

    #[test]
    fn config_assertions_are_added_or_merged() {
        let add = [
            Check::UniqueKey(vec!["id".into()]),
            Check::RowCondition("amount >= 0".into()),
        ];
        let plain = "config { type: \"table\" }\nSELECT 1 AS id\n";
        let out = add_config_assertions(plain, &[], &add).unwrap();
        assert!(
            out.starts_with("config {\n  assertions: { uniqueKey: [\"id\"], rowConditions: [\"amount >= 0\"] }, type: \"table\" }"),
            "{out}"
        );
        let with = "config {\n  type: \"table\",\n  assertions: { nonNull: [\"id\"] }\n}\nSELECT 1 AS id\n";
        let existing = [Check::NonNull("id".into())];
        let out = add_config_assertions(with, &existing, &add).unwrap();
        assert!(out.contains(
            "assertions: { uniqueKey: [\"id\"], nonNull: [\"id\"], rowConditions: [\"amount >= 0\"] }\n}"
        ), "{out}");
        let two = [
            Check::UniqueKey(vec!["id".into()]),
            Check::UniqueKey(vec!["a".into(), "b".into()]),
        ];
        assert_eq!(render(&two), "{ uniqueKeys: [[\"id\"], [\"a\", \"b\"]] }");
    }

    #[test]
    fn a_standalone_file_is_an_assertion() {
        let text = standalone_file("orders", &["daily".into()], "SELECT 1");
        assert!(text.starts_with("config {\n  type: \"assertion\",\n  tags: [\"daily\"],"));
        assert!(text.ends_with("SELECT 1\n"));
    }
}
