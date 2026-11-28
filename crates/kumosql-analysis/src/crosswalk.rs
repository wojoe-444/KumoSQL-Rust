//! Suggest crosswalk entries between two sets of tables from what their columns mean, and look
//! saved entries up.
//!
//! [`suggest_equivalences`] (also [`suggest_crosswalk`]) compares every table of one set with
//! every table of the other through their table profiles ([`crate::table_profile`]): each output
//! column's meaning says which source column it passes on (`col:`), which aggregate it computes
//! (`agg:`) or which expression it is (`expr:`), whatever the column is called. Column pairs are
//! matched one to one, strongest first:
//!
//! 1. the same meaning: the same source column (`same_source_column`), the same aggregate
//!    (`same_aggregate`) or the same normalized expression (`same_expression`);
//! 2. the same aggregate function over the same source columns, through a different expression;
//! 3. the same source columns through a different transformation, such as `ts` and `DATE(ts)`
//!    (never an aggregate with a column that is not one);
//! 4. the same expression over different source columns.
//!
//! A shared column name adds a little to a pair that matched on meaning, and pairs two otherwise
//! unmatched columns only as `same_name` (worth nothing to the table's score): a name alone never
//! makes a suggestion. Saved `equal` declarations are applied to the meanings first. An aggregate
//! matches fully only at the same grain.
//!
//! Nothing is saved. Each suggestion carries the `kumosql equivalence add` command that would
//! record it, for a person to check and run. The same meaning row by row is not the same rows,
//! so it proposes `equal` only for pairs with the same meaning in tables whose grains and row
//! filters are both known to agree, and otherwise `--status differs`, a record that never enters
//! a proof.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::OnceLock;

use kumosql_pipeline::{Model, ModelKind, Pipeline};
use regex::Regex;
use serde_json::{json, Value as Json};

use crate::equivalences::{self, names_table, Equivalence, EquivalenceError};
use crate::table_profile::{
    column_meaning_pattern, profile_pipeline, DeclaredGrains, TableProfile, SOURCE_COLUMN,
};

pub const DEFAULT_TOP: usize = 20;
pub const DEFAULT_MIN_SCORE: f64 = 0.3;
/// The command a hint runs.
pub const COMMAND: &str = "kumosql equivalence add";

const TIERS: [&str; 5] = ["exact", "aggregate", "sources", "shape", "name"];
const EXACT_SCORE: f64 = 0.9;
const AGGREGATE_SCORE: f64 = 0.7;
const SOURCES_SCORE: f64 = 0.5;
const SHAPE_SCORE: f64 = 0.35;
const NAME_SCORE: f64 = 0.15;
const NAME_BONUS: f64 = 0.1;

fn source_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(SOURCE_COLUMN).expect("regex"))
}

fn any_column_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(&column_meaning_pattern()).expect("regex"))
}

fn function_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^agg:([A-Za-z_][A-Za-z0-9_]*)\(").expect("regex"))
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

// ----------------------------------------------------------------- selection

fn selectable(model: &Model) -> bool {
    model.kind != ModelKind::Assertion
        && model.kind != ModelKind::Declaration
        && (model.kind != ModelKind::Operations || model.has_output)
}

/// A shell glob (`*`, `?`, `[...]`, `[!...]`) as an anchored regex.
fn glob_regex(pattern: &str) -> Option<Regex> {
    let mut out = String::from("^");
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => out.push_str(".*"),
            '?' => out.push('.'),
            '[' => match chars[i + 1..].iter().position(|c| *c == ']') {
                Some(end) if end > 0 => {
                    let mut class: String = chars[i + 1..i + 1 + end].iter().collect();
                    if let Some(rest) = class.strip_prefix('!') {
                        class = format!("^{rest}");
                    }
                    out.push('[');
                    out.push_str(&class.replace('\\', "\\\\"));
                    out.push(']');
                    i += end + 1;
                }
                _ => out.push_str("\\["),
            },
            c => out.push_str(&regex::escape(&c.to_string())),
        }
        i += 1;
    }
    out.push('$');
    Regex::new(&out).ok()
}

fn model_path(model: &Model) -> String {
    model
        .path
        .clone()
        .unwrap_or_default()
        .to_lowercase()
        .replace('\\', "/")
}

fn select_one(pipeline: &Pipeline, token: &str) -> (Vec<String>, &'static str) {
    let text = token
        .trim()
        .trim_matches('`')
        .to_lowercase()
        .replace('\\', "/");
    let models: Vec<(&String, &Model)> = pipeline
        .models
        .iter()
        .filter(|(_, m)| selectable(m))
        .collect();
    if text.contains(['*', '?', '[']) {
        let Some(re) = glob_regex(&text) else {
            return (Vec::new(), "glob");
        };
        return (
            models
                .iter()
                .filter(|(key, m)| {
                    [
                        key.to_lowercase(),
                        m.target.name.to_lowercase(),
                        model_path(m),
                    ]
                    .iter()
                    .any(|v| !v.is_empty() && re.is_match(v))
                })
                .map(|(k, _)| (*k).clone())
                .collect(),
            "glob",
        );
    }
    let tables: Vec<String> = models
        .iter()
        .filter(|(key, _)| {
            names_table(&text, Some(key)) && text.split('.').count() <= key.split('.').count()
        })
        .map(|(k, _)| (*k).clone())
        .collect();
    if !tables.is_empty() {
        return (tables, "table");
    }
    let datasets: Vec<String> = models
        .iter()
        .filter(|(_, m)| {
            text == m.target.schema.to_lowercase()
                || text == format!("{}.{}", m.target.database, m.target.schema).to_lowercase()
        })
        .map(|(k, _)| (*k).clone())
        .collect();
    if !datasets.is_empty() {
        return (datasets, "dataset");
    }
    let folder = text.trim_matches('/');
    let folders: Vec<String> = models
        .iter()
        .filter(|(_, m)| {
            let path = model_path(m);
            !folder.is_empty()
                && (path.starts_with(&format!("{folder}/"))
                    || format!("/{path}").contains(&format!("/{folder}/")))
        })
        .map(|(k, _)| (*k).clone())
        .collect();
    if !folders.is_empty() {
        return (folders, "folder");
    }
    (
        models
            .iter()
            .filter(|(key, m)| {
                m.target.name.to_lowercase().starts_with(&text)
                    || key.to_lowercase().starts_with(&text)
            })
            .map(|(k, _)| (*k).clone())
            .collect(),
        "prefix",
    )
}

/// The model keys a list of specs names, and how each spec matched.
///
/// Each spec (comma-separated specs are split) is tried as, in order: a glob (`*`, `?` or `[`)
/// over the key, the table name and the file path; a table (its key, or its last dotted parts); a
/// dataset (`mart` or `proj.mart`); a folder of the project (`definitions/old`); a prefix of the
/// table name or key (`stg_`). The first that matches a model wins. A spec that matches nothing
/// is an error. Assertions, declarations and operations without an output are never selected.
pub fn select_tables(
    pipeline: &Pipeline,
    specs: &[String],
) -> Result<(Vec<String>, Vec<Json>), String> {
    let tokens: Vec<&str> = specs
        .iter()
        .flat_map(|s| s.split(','))
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.is_empty() {
        return Err("name at least one table, dataset, folder, prefix or glob".into());
    }
    let mut chosen: Vec<String> = Vec::new();
    let mut how = Vec::new();
    for token in tokens {
        let (keys, rule) = select_one(pipeline, token);
        if keys.is_empty() {
            return Err(format!("{token} matches no table of the project (give a table, a dataset, a folder, a prefix or a glob)"));
        }
        how.push(json!({"spec": token, "matched_by": rule, "tables": keys.len()}));
        for key in keys {
            if !chosen.contains(&key) {
                chosen.push(key);
            }
        }
    }
    Ok((chosen, how))
}

// ------------------------------------------------------------------ features

#[derive(Debug, Clone)]
struct Column {
    name: String,
    /// As profiled.
    meaning: Option<String>,
    /// With saved equal declarations applied.
    canonical: Option<String>,
    /// `column`, `aggregate`, `expression`, `constant` or `unknown`.
    family: &'static str,
    sources: BTreeSet<String>,
    function: Option<String>,
    /// The canonical meaning with every column replaced, for expressions and aggregates.
    shape: Option<String>,
    declared: bool,
    reason: Option<String>,
}

/// Rewrites source columns through the saved `equal` declarations: `right.y` reads as `left.x`.
struct Canon {
    items: Vec<Equivalence>,
    tables: BTreeSet<String>,
}

impl Canon {
    fn full(&self, name: &str) -> String {
        let hits: Vec<&String> = self
            .tables
            .iter()
            .filter(|t| names_table(name, Some(t)))
            .collect();
        if hits.len() == 1 {
            hits[0].clone()
        } else {
            name.to_string()
        }
    }

    /// `(table, column, field path)`: a nested field's source is `table.column.a.b`.
    fn split(&self, text: &str) -> (String, String, Vec<String>) {
        let parts: Vec<&str> = text.split('.').collect();
        let at = (1..parts.len())
            .rev()
            .find(|&i| self.tables.contains(&parts[..i].join(".")))
            .unwrap_or(parts.len().saturating_sub(1));
        (
            parts[..at].join("."),
            parts.get(at).map(|s| s.to_string()).unwrap_or_default(),
            parts[(at + 1).min(parts.len())..]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        )
    }

    /// `table.column` (or `table.column.field`) after following the declarations, one hop per
    /// declaration.
    fn source(&self, text: &str) -> String {
        let mut text = text.to_string();
        for _ in 0..self.items.len() {
            let (table, mut column, path) = self.split(&text);
            let hits: Vec<&Equivalence> = self
                .items
                .iter()
                .filter(|i| !table.is_empty() && names_table(&table, i.right.as_deref()))
                .collect();
            if hits.len() != 1 {
                return text;
            }
            let item = hits[0];
            let mapped: BTreeMap<&str, &str> = item
                .columns
                .iter()
                .filter_map(|(a, b)| Some((b.as_deref()?, a.as_deref()?)))
                .collect();
            let listed: BTreeSet<&str> = item
                .columns
                .iter()
                .filter_map(|(a, _)| a.as_deref())
                .collect();
            if let Some(a) = mapped.get(column.as_str()) {
                column = a.to_string();
            } else if !item.whole || listed.contains(column.as_str()) {
                return text;
            }
            let mut parts = vec![self.full(item.left.as_deref().unwrap_or("")), column];
            parts.extend(path);
            let moved = parts.join(".");
            if moved == text {
                return text;
            }
            text = moved;
        }
        text
    }

    fn meaning(&self, text: &str) -> String {
        if self.items.is_empty() {
            return text.to_string();
        }
        source_re()
            .replace_all(text, |c: &regex::Captures| {
                format!("col:{}", self.source(&c[0][4..]))
            })
            .into_owned()
    }
}

fn family(meaning: Option<&str>) -> &'static str {
    match meaning {
        None => "unknown",
        Some(m) if m.starts_with("col:") || m.starts_with("field(") => "column",
        Some(m) if m.starts_with("agg:") => "aggregate",
        Some(m) if m.starts_with("const:") => "constant",
        Some(_) => "expression",
    }
}

fn columns_of(profile: &TableProfile, canon: &Canon) -> Vec<Column> {
    profile
        .attributes
        .iter()
        .map(|attr| {
            let meaning = if attr.status == "known" {
                attr.meaning.clone()
            } else {
                None
            };
            let canonical = meaning.as_deref().map(|m| canon.meaning(m));
            let family = family(meaning.as_deref());
            let shape = match (&canonical, family) {
                (Some(c), "aggregate" | "expression") => {
                    let s = any_column_re().replace_all(c, "col:?").into_owned();
                    s.contains("col:?").then_some(s)
                }
                _ => None,
            };
            let function = match (&canonical, family) {
                (Some(c), "aggregate") => {
                    function_re().captures(c).map(|m| m[1].to_ascii_uppercase())
                }
                _ => None,
            };
            Column {
                name: attr.column.clone(),
                declared: canonical != meaning,
                reason: if meaning.is_some() {
                    None
                } else {
                    Some(attr.reason.clone().unwrap_or_else(|| "unknown".into()))
                },
                meaning,
                canonical,
                family,
                sources: attr.sources.iter().map(|s| canon.source(s)).collect(),
                function,
                shape,
            }
        })
        .collect()
}

fn grain_of(profile: &TableProfile, columns: &[Column]) -> Option<BTreeSet<String>> {
    if !profile.grain.known() {
        return None;
    }
    let by_name: BTreeMap<String, &Column> =
        columns.iter().map(|c| (c.name.to_lowercase(), c)).collect();
    profile
        .grain
        .keys
        .iter()
        .map(|k| {
            by_name
                .get(&k.to_lowercase())
                .and_then(|c| c.canonical.clone())
        })
        .collect()
}

fn check<T: PartialEq>(left: &Option<T>, right: &Option<T>) -> &'static str {
    match (left, right) {
        (Some(l), Some(r)) if l == r => "matched",
        (Some(_), Some(_)) => "differs",
        _ => "unknown",
    }
}

fn scope_of(profile: &TableProfile, canon: &Canon) -> Option<BTreeSet<String>> {
    profile.row_scope.comparable.then(|| {
        profile
            .row_scope
            .filters
            .iter()
            .map(|f| canon.meaning(f))
            .collect()
    })
}

// ------------------------------------------------------------------- scoring

struct Found {
    score: f64,
    tier: &'static str,
    kind: &'static str,
    reasons: Vec<String>,
}

/// How strongly two columns pair, or `None` when nothing links them.
fn pair(left: &Column, right: &Column, grain: &str) -> Option<Found> {
    let same_name = left.name.to_lowercase() == right.name.to_lowercase();
    let name_only = |why: &str| Found {
        score: NAME_SCORE,
        tier: "name",
        kind: "same_name",
        reasons: vec![why.to_string()],
    };
    let comparable = ![left.family, right.family]
        .iter()
        .any(|f| *f == "unknown" || *f == "constant");
    let (Some(lc), Some(rc)) = (&left.canonical, &right.canonical) else {
        return same_name.then(|| name_only("same name; the meaning of one of them is unknown"));
    };
    if !comparable {
        if !same_name {
            return None;
        }
        if left.family == "unknown" || right.family == "unknown" {
            return Some(name_only(
                "same name; the meaning of one of them is unknown",
            ));
        }
        return Some(name_only("same name; a constant is matched by name only"));
    }
    let shared = left.sources.intersection(&right.sources).count();
    let union = left.sources.union(&right.sources).count();
    let (mut score, tier, kind, mut reasons) = if lc == rc {
        let kind = match left.family {
            "column" => "same_source_column",
            "aggregate" => "same_aggregate",
            _ => "same_expression",
        };
        (EXACT_SCORE, "exact", kind, vec!["same meaning".to_string()])
    } else if left.family == "aggregate"
        && right.family == "aggregate"
        && left.function.is_some()
        && left.function == right.function
        && !left.sources.is_empty()
        && left.sources == right.sources
    {
        (
            AGGREGATE_SCORE,
            "aggregate",
            "same_aggregate",
            vec![format!(
                "{} over the same source columns, through a different expression",
                left.function.as_deref().unwrap_or("")
            )],
        )
    } else if !left.sources.is_empty()
        && !right.sources.is_empty()
        && (left.family == "aggregate") == (right.family == "aggregate")
        // two fields of one record column are two values
        && !(left.family == "column" && right.family == "column")
        && shared * 2 >= union
    {
        (
            SOURCES_SCORE * shared as f64 / union as f64,
            "sources",
            "same_source_column",
            vec![format!(
                "shares {shared} of {union} source columns, through a different transformation"
            )],
        )
    } else if left.shape.is_some() && left.shape == right.shape {
        (
            SHAPE_SCORE,
            "shape",
            "same_expression",
            vec!["same expression over different source columns".to_string()],
        )
    } else if same_name {
        return Some(name_only(
            "same name, different meaning: the values may differ",
        ));
    } else {
        return None;
    };
    if same_name {
        score += NAME_BONUS;
        reasons.push("same name".into());
    }
    if left.declared || right.declared {
        reasons.push("matched through a saved equal declaration".into());
    }
    if (left.family == "aggregate" || right.family == "aggregate") && grain != "matched" {
        if grain == "differs" {
            score *= 0.6;
            reasons.push(
                "the tables have different grains, so the aggregates cover different groups".into(),
            );
        } else {
            score *= 0.85;
            reasons.push(
                "the grain of one table is unknown, so the aggregates may cover different groups"
                    .into(),
            );
        }
    }
    Some(Found {
        score: round3(score),
        tier,
        kind,
        reasons,
    })
}

/// The column pairs, one to one, strongest first.
fn assign(lefts: &[Column], rights: &[Column], grain: &str) -> Vec<Json> {
    let mut candidates: Vec<(usize, usize, Found)> = Vec::new();
    for (i, left) in lefts.iter().enumerate() {
        for (j, right) in rights.iter().enumerate() {
            if let Some(found) = pair(left, right, grain) {
                candidates.push((i, j, found));
            }
        }
    }
    let tier = |t: &str| TIERS.iter().position(|x| *x == t).unwrap_or(TIERS.len());
    candidates.sort_by(|a, b| {
        b.2.score
            .partial_cmp(&a.2.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| tier(a.2.tier).cmp(&tier(b.2.tier)))
            .then_with(|| {
                lefts[a.0]
                    .name
                    .to_lowercase()
                    .cmp(&lefts[b.0].name.to_lowercase())
            })
            .then_with(|| {
                rights[a.1]
                    .name
                    .to_lowercase()
                    .cmp(&rights[b.1].name.to_lowercase())
            })
    });
    let (mut used_left, mut used_right) = (BTreeSet::new(), BTreeSet::new());
    let mut pairs = Vec::new();
    for (i, j, found) in candidates {
        if used_left.contains(&i) || used_right.contains(&j) {
            continue;
        }
        used_left.insert(i);
        used_right.insert(j);
        pairs.push(json!({
            "left_column": lefts[i].name, "right_column": rights[j].name, "score": found.score,
            "match_kind": found.kind, "exact": found.tier == "exact",
            "left_meaning": lefts[i].meaning, "right_meaning": rights[j].meaning,
            "reasons": found.reasons,
        }));
    }
    pairs
}

fn features(columns: &[Column]) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for c in columns {
        if c.family == "unknown" || c.family == "constant" {
            continue;
        }
        if let Some(canonical) = &c.canonical {
            found.insert(format!("m:{canonical}"));
        }
        found.extend(c.sources.iter().map(|s| format!("s:{s}")));
        if let Some(shape) = &c.shape {
            found.insert(format!("p:{shape}"));
        }
    }
    found
}

/// A word quoted for a POSIX shell when it needs it (as Python's `shlex.quote`).
pub fn shell_quote(word: &str) -> String {
    if word.is_empty() {
        return "''".into();
    }
    if word
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c))
    {
        return word.to_string();
    }
    format!("'{}'", word.replace('\'', "'\"'\"'"))
}

fn hint(left: &str, right: &str, pairs: &[&Json], status: &str) -> String {
    let mut words: Vec<String> = vec![left.into(), right.into()];
    words.extend(pairs.iter().map(|p| {
        format!(
            "{}={}",
            p["left_column"].as_str().unwrap_or(""),
            p["right_column"].as_str().unwrap_or("")
        )
    }));
    if status != "equal" {
        words.push("--status".into());
        words.push(status.into());
    }
    std::iter::once(COMMAND.to_string())
        .chain(words.iter().map(|w| shell_quote(w)))
        .collect::<Vec<_>>()
        .join(" ")
}

fn declared(items: &[Equivalence], left: &str, right: &str) -> Vec<String> {
    items
        .iter()
        .filter(|item| {
            (names_table(left, item.left.as_deref()) && names_table(right, item.right.as_deref()))
                || (names_table(right, item.left.as_deref())
                    && names_table(left, item.right.as_deref()))
        })
        .map(Equivalence::label)
        .collect()
}

// ---------------------------------------------------------------- public API

/// Options of [`suggest_equivalences`].
#[derive(Debug, Clone)]
pub struct SuggestOptions {
    /// The saved entries; their `equal` declarations are applied to the meanings and any entry
    /// naming a pair marks it `already_declared`.
    pub items: Vec<Equivalence>,
    /// Profiles to use (default: [`profile_pipeline`] of the pipeline).
    pub profiles: Option<BTreeMap<String, TableProfile>>,
    /// The most suggestions listed (`None`: all).
    pub top: Option<usize>,
    /// Pairs scoring under this are counted, not listed.
    pub min_score: f64,
}

impl Default for SuggestOptions {
    fn default() -> Self {
        SuggestOptions {
            items: Vec::new(),
            profiles: None,
            top: Some(DEFAULT_TOP),
            min_score: DEFAULT_MIN_SCORE,
        }
    }
}

impl SuggestOptions {
    /// The options with every entry saved in the data folder `dir`.
    pub fn saved(dir: &Path) -> Self {
        SuggestOptions {
            items: equivalences::load_all(dir),
            ..SuggestOptions::default()
        }
    }
}

type Prepared = (
    Vec<Column>,
    Option<BTreeSet<String>>,
    Option<BTreeSet<String>>,
    BTreeSet<String>,
);

/// Ranked candidate pairs between two sets of models of `pipeline`; reads only, never saves.
///
/// `left_tables` and `right_tables` are model keys (see [`select_tables`]). Returns `{suggestions,
/// shown, total, compared, skipped, left_tables, right_tables, note}`; each suggestion has
/// `left_table`, `right_table`, `score`, `checks` (`grain` and `row_scope`: `matched`, `differs`
/// or `unknown`), `matched_columns`, `left_only_columns`, `right_only_columns`, `unknown_meaning`,
/// `already_declared`, `declared`, `command_hint`, `differs_hint` and `review`.
pub fn suggest_equivalences(
    pipeline: &Pipeline,
    left_tables: &[String],
    right_tables: &[String],
    options: &SuggestOptions,
) -> Result<Json, String> {
    let dedup = |v: &[String]| -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for k in v {
            if !out.contains(k) {
                out.push(k.clone());
            }
        }
        out
    };
    let (lefts, rights) = (dedup(left_tables), dedup(right_tables));
    for key in lefts.iter().chain(&rights) {
        if !pipeline.models.contains_key(key) {
            return Err(format!("{key} is not a model of the loaded project"));
        }
    }
    let owned;
    let profiles = match &options.profiles {
        Some(p) => p,
        None => {
            owned = profile_pipeline(pipeline, &DeclaredGrains::new());
            &owned
        }
    };
    // The source tables, from the meanings: `col:<table>.<column>` never carries a field path.
    let tables: BTreeSet<String> = profiles
        .values()
        .flat_map(|p| p.attributes.iter())
        .filter_map(|a| a.meaning.as_deref())
        .flat_map(|m| {
            source_re()
                .find_iter(m)
                .map(|found| {
                    let text = &found.as_str()[4..];
                    text.rsplit_once('.')
                        .map(|(t, _)| t.to_string())
                        .unwrap_or_default()
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let canon = Canon {
        items: options
            .items
            .iter()
            .filter(|i| i.is_equal())
            .cloned()
            .collect(),
        tables,
    };
    let mut prepared: BTreeMap<String, Prepared> = BTreeMap::new();
    for key in lefts.iter().chain(&rights) {
        if prepared.contains_key(key) {
            continue;
        }
        let Some(profile) = profiles.get(key).filter(|p| !p.attributes.is_empty()) else {
            continue;
        };
        let columns = columns_of(profile, &canon);
        let grain = grain_of(profile, &columns);
        let scope = scope_of(profile, &canon);
        let feats = features(&columns);
        prepared.insert(key.clone(), (columns, grain, scope, feats));
    }
    let mut suggestions: Vec<Json> = Vec::new();
    let mut skipped: BTreeMap<String, u64> = BTreeMap::new();
    let (mut compared, mut below) = (0u64, 0u64);
    let order: BTreeMap<&String, usize> = lefts.iter().enumerate().map(|(i, k)| (k, i)).collect();
    let both: BTreeSet<&String> = lefts.iter().filter(|k| rights.contains(k)).collect();
    for left in &lefts {
        for right in &rights {
            if left == right
                || (both.contains(left) && both.contains(right) && order[right] < order[left])
            {
                continue;
            }
            let (Some(l), Some(r)) = (prepared.get(left), prepared.get(right)) else {
                *skipped.entry("no_columns_known".into()).or_default() += 1;
                continue;
            };
            if l.3.is_disjoint(&r.3) {
                *skipped.entry("nothing_in_common".into()).or_default() += 1;
                continue;
            }
            compared += 1;
            let grain = check(&l.1, &r.1);
            let scope = check(&l.2, &r.2);
            let pairs = assign(&l.0, &r.0, grain);
            let cover: f64 = pairs
                .iter()
                .filter(|p| p["match_kind"] != "same_name")
                .map(|p| p["score"].as_f64().unwrap_or(0.0))
                .sum();
            let mut score = 0.9 * 2.0 * cover / (l.0.len() + r.0.len()) as f64;
            if grain == "matched" {
                score += 0.05;
            }
            if scope == "matched" {
                score += 0.05;
            }
            let score = round3(score.min(1.0));
            if score < options.min_score {
                below += 1;
                continue;
            }
            suggestions.push(suggestion(
                left,
                right,
                score,
                grain,
                scope,
                pairs,
                &l.0,
                &r.0,
                &options.items,
            ));
        }
    }
    suggestions.sort_by(|a, b| {
        b["score"]
            .as_f64()
            .partial_cmp(&a["score"].as_f64())
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a["left_table"].as_str().cmp(&b["left_table"].as_str()))
            .then_with(|| a["right_table"].as_str().cmp(&b["right_table"].as_str()))
    });
    let total = suggestions.len();
    if let Some(top) = options.top {
        suggestions.truncate(top);
    }
    if below > 0 {
        skipped.insert("below_min_score".into(), below);
    }
    Ok(json!({
        "suggestions": suggestions, "shown": suggestions.len(), "total": total, "compared": compared,
        "skipped": skipped, "left_tables": lefts, "right_tables": rights,
        "note": "nothing was saved. An equal declaration becomes an assumption of every proof that reads the right table: check a suggestion before running its command_hint",
    }))
}

/// The crosswalk name for [`suggest_equivalences`] (`kumosql equivalence suggest`).
pub fn suggest_crosswalk(
    pipeline: &Pipeline,
    left_tables: &[String],
    right_tables: &[String],
    options: &SuggestOptions,
) -> Result<Json, String> {
    suggest_equivalences(pipeline, left_tables, right_tables, options)
}

#[allow(clippy::too_many_arguments)]
fn suggestion(
    left: &str,
    right: &str,
    score: f64,
    grain: &str,
    scope: &str,
    pairs: Vec<Json>,
    l_columns: &[Column],
    r_columns: &[Column],
    items: &[Equivalence],
) -> Json {
    let paired = |side: &str| -> BTreeSet<String> {
        pairs
            .iter()
            .filter(|p| p["match_kind"] != "same_name")
            .filter_map(|p| p[side].as_str().map(str::to_string))
            .collect()
    };
    let (paired_left, paired_right) = (paired("left_column"), paired("right_column"));
    let unknown = |columns: &[Column]| -> serde_json::Map<String, Json> {
        columns
            .iter()
            .filter(|c| c.family == "unknown")
            .map(|c| (c.name.clone(), json!(c.reason)))
            .collect()
    };
    let (unknown_left, unknown_right) = (unknown(l_columns), unknown(r_columns));
    let exact: Vec<&Json> = pairs.iter().filter(|p| p["exact"] == true).collect();
    let partial: Vec<&Json> = pairs
        .iter()
        .filter(|p| p["exact"] != true && p["match_kind"] != "same_name")
        .collect();
    let mut review: Vec<String> = Vec::new();
    let mut status = "equal";
    if !exact.is_empty() && (scope != "matched" || grain != "matched") {
        // The same meaning per row is not the same rows: equal needs the same grain and filters.
        status = "differs";
        let mut why = Vec::new();
        if grain != "matched" {
            why.push(if grain == "differs" {
                "the tables have different grains"
            } else {
                "the grain of a table is unknown"
            });
        }
        if scope != "matched" {
            why.push(if scope == "differs" {
                "their row filters differ"
            } else {
                "their row filters cannot be compared"
            });
        }
        review.push(format!("{}, so the hint records a difference: if you check that the rows match, drop --status differs to declare them equal", why.join(" and ")));
    }
    // The columns that read their sources differently stay in a hint of their own, so dropping
    // --status differs from the first hint never declares a transformed column equal.
    let mut command = (!exact.is_empty()).then(|| hint(left, right, &exact, status));
    let mut differs = (!partial.is_empty()).then(|| hint(left, right, &partial, "differs"));
    if command.is_none() {
        command = differs.take();
    }
    if !partial.is_empty() {
        review.push("columns matched on less than the same meaning are proposed as differs: check how their values differ".into());
    }
    let only = |columns: &[Column], paired: &BTreeSet<String>| -> Vec<String> {
        columns
            .iter()
            .filter(|c| !paired.contains(&c.name) && c.family != "unknown")
            .map(|c| c.name.clone())
            .collect()
    };
    let (left_only, right_only) = (
        only(l_columns, &paired_left),
        only(r_columns, &paired_right),
    );
    if !left_only.is_empty() || !right_only.is_empty() {
        review.push("an unmatched column may have no counterpart: record it with --status missing after checking".into());
    }
    if !unknown_left.is_empty() || !unknown_right.is_empty() {
        review.push("columns with an unknown meaning could not be matched, so nothing is concluded about them".into());
    }
    let declared = declared(items, left, right);
    json!({
        "left_table": left, "right_table": right, "score": score,
        "checks": {"grain": grain, "row_scope": scope},
        "matched_columns": pairs,
        "left_only_columns": left_only, "right_only_columns": right_only,
        "unknown_meaning": {"left": unknown_left, "right": unknown_right},
        "already_declared": !declared.is_empty(), "declared": declared,
        "command_hint": command, "differs_hint": differs, "review": review,
    })
}

// ---------------------------------------------------------------- lookups

/// The saved entries (in the data folder `dir`) that name `table` and `column`, as
/// [`equivalences::lookup`] lists them: what an agent's `crosswalk_lookup` answers.
pub fn crosswalk_lookup(
    dir: &Path,
    table: Option<&str>,
    column: Option<&str>,
    status: Option<&str>,
) -> Result<Vec<Json>, EquivalenceError> {
    equivalences::lookup_saved(dir, table, column, status)
}

/// The crosswalk counterpart of one column: the saved entries pairing `table.column` with a
/// column of another table, as `{table, column, counterpart_table, counterpart_column, status,
/// explanation, implied}` rows. A `missing` entry gives a `null` counterpart column.
pub fn counterparts(dir: &Path, table: &str, column: &str) -> Result<Vec<Json>, EquivalenceError> {
    let mut out = Vec::new();
    for entry in crosswalk_lookup(dir, Some(table), Some(column), None)? {
        let side = entry["matched_on"].as_str().unwrap_or("left");
        for m in entry["column_matches"]
            .as_array()
            .cloned()
            .unwrap_or_default()
        {
            let (mine, theirs) = if side == "right" {
                ("right_column", "left_column")
            } else {
                ("left_column", "right_column")
            };
            out.push(json!({
                "table": table, "column": m[mine], "counterpart_table": entry["counterpart"],
                "counterpart_column": m[theirs], "status": entry["status"],
                "explanation": entry["explanation"], "implied": m["implied"], "label": entry["label"],
            }));
        }
    }
    Ok(out)
}
